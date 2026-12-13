use std::collections::{HashMap, HashSet};
use std::future::{Future, poll_fn};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use protocol::battle_internal::BattleResultReq;
use protocol::gateway_internal::{KickSessionReq, UnbindServiceReq};
use protocol::message_map::MessageType;
use sqlx::PgPool;
use tokio::sync::Semaphore;
use tracing::{debug, info, warn};

use backend_framework::connection_identity::ConnectionIdentity;
use backend_framework::delegate::BackendDelegate;
use backend_framework::rpc::RpcError;
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::{SERVICE_ID_BATTLE, SERVICE_ID_TOWN};
use backend_framework::session::BackendSession;
use backend_framework::session_delegate::SessionDelegate;

use crate::player::{AccountGate, PlayerSessionDelegate, argon2_semaphore, generate_dummy_password_hash};
use crate::tables::GameTables;

// 数据访问和业务辅助函数（battle id 序列、DB 查询、max_character_count 等）
mod data;
pub(crate) use data::{CharacterProgress, backfill_character_professions};
mod party;
mod party_entry;
mod party_return;
#[cfg(test)]
mod party_regressions;
mod duel_rejoin;
pub(crate) use duel_rejoin::DuelRejoinDecision;
pub(crate) use party::{
    PARTY_MEMBER_LIMIT, PartyDungeonMemberReturn, PartyDungeonMemberStatus, PartyDungeonRecord,
    PartyError, PartyMember, PartyPresence, PartyRemoval, PartySnapshot, PendingPartyInvite,
    PendingPartyJoin, validate_name,
};

#[derive(Clone, Copy)]
pub(crate) struct BattleSessionState {
    pub battle_id: u32,
    pub battle_instance_id: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TownSessionState {
    instance_id: u32,
    generation: u64,
}

/// 玩家（账号）当前所在的进行中联网战斗。以 player_id 为键、独立于 session：
/// 客户端断线 / 关闭后 session 被清理，但战斗仍在 battle 服继续，该记录保留，
/// 玩家重新登录选角时据此重连而不是进城镇。战斗结束（BattleResultReq）或 battle 实例下线时清除。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ActivePlayerBattle {
    pub battle_id: u32,
    pub battle_instance_id: u32,
    pub room_id: i32,
    /// 参战时使用的角色，重连时强制选回该角色。
    pub character_id: i64,
    /// 全部参战者职业 id（按槽位升序），重连时回填给客户端预加载特效。
    pub class_ids: Vec<i32>,
}

/// game 服编排创建的一场进行中战斗：所在 battle 实例与参战玩家。
/// 战斗结果必须来自该实例且参战者一致才被接受。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BattleRecord {
    pub battle_instance_id: u32,
    pub player_ids: Vec<i64>,
}

#[derive(Default)]
struct BattleServiceLifecycle {
    epoch: u128,
    instances: HashMap<u32, bool>,
    instance_changed_at: HashMap<u32, u128>,
    gateway_disconnected_at: u128,
}

impl BattleServiceLifecycle {
    fn record_battle_instance(&mut self, instance: u32, online: bool) {
        self.epoch = self
            .epoch
            .checked_add(1)
            .expect("service lifecycle epoch exhausted");
        self.instances.insert(instance, online);
        self.instance_changed_at.insert(instance, self.epoch);
    }

    // Create 发出时尚不知道目标实例。回包后只核对该实例及 Gateway 的代次。
    fn battle_target_unchanged(&self, instance: u32, since: u128) -> bool {
        self.gateway_disconnected_at <= since
            && self.instances.get(&instance) != Some(&false)
            && self
                .instance_changed_at
                .get(&instance)
                .is_none_or(|&at| at <= since)
    }
}

/// 决斗邀请有效期：超时后邀请作废，目标不能再接受。
pub(crate) const DUEL_INVITE_TTL: Duration = Duration::from_secs(30);

/// 待定决斗：挑战者已发出邀请，等待目标回应。
#[derive(Clone, Copy)]
pub(crate) struct PendingDuel {
    pub challenger_session: u32,
    pub challenger_player_id: i64,
    pub target_session: u32,
    pub target_player_id: i64,
    pub created_at: Instant,
}

impl PendingDuel {
    pub(crate) fn is_expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.created_at) >= DUEL_INVITE_TTL
    }
}

/// 会话处于场景切换（进出城镇 / 进入决斗）期间持有；同一会话的切换互斥，
/// 防止并发请求把会话同时送进城镇和战斗。drop 时释放。
pub(crate) struct TransitionGuard<'a> {
    shared: &'a GameShared,
    sessions: Vec<u32>,
}

impl Drop for TransitionGuard<'_> {
    fn drop(&mut self) {
        let mut busy = self.shared.session_transitions.lock().unwrap();
        for sid in &self.sessions {
            busy.remove(sid);
        }
    }
}

// 游戏服的共享全局状态。
pub struct GameShared {
    pub session: Arc<BackendSession>,
    pub pool: PgPool,
    pub tables: Arc<GameTables>,
    pub account_sessions: Mutex<HashMap<i64, u32>>,
    pub(crate) account_gate: AccountGate,
    battle_sessions: Mutex<HashMap<u32, BattleSessionState>>,
    battle_instance_sessions: Mutex<HashMap<u32, HashSet<u32>>>,
    player_battles: Mutex<HashMap<i64, ActivePlayerBattle>>,
    active_battles: Mutex<HashMap<u32, BattleRecord>>,
    session_transitions: Mutex<HashSet<u32>>,
    town_sessions: Mutex<HashMap<u32, TownSessionState>>,
    town_instance_sessions: Mutex<HashMap<u32, HashSet<u32>>>,
    pending_duels: Mutex<HashMap<u32, PendingDuel>>,
    pub(crate) preparing_duels: Mutex<HashSet<u32>>,
    party_authority: Mutex<party::PartyAuthority>,
    party_dungeons: Mutex<HashMap<u32, PartyDungeonRecord>>,
    party_dungeon_member_status: Mutex<HashMap<(u32, u32), PartyDungeonMemberStatus>>,
    party_battle_route_attempts: Mutex<HashMap<(u32, u32), u32>>,
    party_recovery_tasks: Mutex<HashSet<u32>>,
    battle_service_lifecycle: Mutex<BattleServiceLifecycle>,
    town_service_lifecycle: Mutex<BattleServiceLifecycle>,
    selected_characters: Mutex<HashMap<u32, protocol::types::CharacterInfo>>,
    pub dummy_password_hash: String,
    pub argon2_limiter: Semaphore,
    self_weak: OnceLock<Weak<Self>>,
    random_seed_counter: AtomicU64,
    party_dungeon_counter: AtomicU64,
    town_binding_counter: AtomicU64,
}

impl GameShared {
    pub(crate) fn next_party_dungeon_id(&self) -> u64 {
        loop {
            let id = self.party_dungeon_counter.fetch_add(1, Ordering::Relaxed);
            if id != 0 {
                return id;
            }
        }
    }

    pub fn new(pool: PgPool, tables: Arc<GameTables>, session: Arc<BackendSession>) -> Arc<Self> {
        let seed_init = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1);
        Arc::new_cyclic(|weak| {
            let s = Self {
                session,
                pool,
                tables,
                account_sessions: Mutex::new(HashMap::new()),
                account_gate: AccountGate::new(),
                battle_sessions: Mutex::new(HashMap::new()),
                battle_instance_sessions: Mutex::new(HashMap::new()),
                player_battles: Mutex::new(HashMap::new()),
                active_battles: Mutex::new(HashMap::new()),
                session_transitions: Mutex::new(HashSet::new()),
                town_sessions: Mutex::new(HashMap::new()),
                town_instance_sessions: Mutex::new(HashMap::new()),
                pending_duels: Mutex::new(HashMap::new()),
                preparing_duels: Mutex::new(HashSet::new()),
                party_authority: Mutex::new(party::PartyAuthority::default()),
                party_dungeons: Mutex::new(HashMap::new()),
                party_dungeon_member_status: Mutex::new(HashMap::new()),
                party_battle_route_attempts: Mutex::new(HashMap::new()),
                party_recovery_tasks: Mutex::new(HashSet::new()),
                battle_service_lifecycle: Mutex::new(BattleServiceLifecycle::default()),
                town_service_lifecycle: Mutex::new(BattleServiceLifecycle::default()),
                selected_characters: Mutex::new(HashMap::new()),
                dummy_password_hash: generate_dummy_password_hash(),
                argon2_limiter: argon2_semaphore(),
                self_weak: OnceLock::new(),
                random_seed_counter: AtomicU64::new(seed_init.max(1)),
                party_dungeon_counter: AtomicU64::new(seed_init.rotate_left(17).max(1)),
                town_binding_counter: AtomicU64::new(0),
            };
            s.self_weak.set(weak.clone()).ok();
            s
        })
    }

    fn arc_self(&self) -> Arc<Self> {
        self.self_weak.get().unwrap().upgrade().unwrap()
    }

    // ── 网络收发（委托给 BackendSession） ───────────────────

    pub fn send_msg(&self, msg: &MessageType, serial: i32, session_id: u32) {
        self.session.send_msg(msg, serial, session_id);
    }

    pub async fn request_gateway_timeout(
        &self,
        msg: MessageType,
        timeout: Duration,
    ) -> Result<MessageType, RpcError> {
        self.session.request_gateway_timeout(msg, timeout).await
    }

    pub async fn request_server_timeout(
        &self,
        target: ServerSource,
        msg: MessageType,
        timeout: Duration,
    ) -> Result<MessageType, RpcError> {
        self.session
            .request_server_timeout(target, msg, timeout)
            .await
    }

    /// 向网关发 RPC 请求(默认超时 10s)。
    pub async fn request_gateway(&self, msg: MessageType) -> Result<MessageType, RpcError> {
        self.session.request_gateway(msg).await
    }

    /// 向其他服务发 RPC 请求(默认超时 10s)。
    pub async fn request_server(
        &self,
        target: ServerSource,
        msg: MessageType,
    ) -> Result<MessageType, RpcError> {
        self.session.request_server(target, msg).await
    }

    pub(crate) fn bind_battle_session(
        &self,
        session_id: u32,
        battle_id: u32,
        battle_instance_id: u32,
    ) {
        // Keep the forward route locked until its reverse membership is committed.
        let mut routes = self.battle_sessions.lock().unwrap();
        let mut by_instance = self.battle_instance_sessions.lock().unwrap();
        let old = routes.insert(
            session_id,
            BattleSessionState {
                battle_id,
                battle_instance_id,
            },
        );
        if let Some(old) = old
            && old.battle_instance_id != battle_instance_id
        {
            Self::remove_battle_instance_session(
                &mut by_instance,
                session_id,
                old.battle_instance_id,
            );
        }
        by_instance
            .entry(battle_instance_id)
            .or_default()
            .insert(session_id);
    }

    pub(crate) fn clear_battle_session(&self, session_id: u32) {
        self.clear_battle_route(session_id, None);
    }

    fn clear_battle_session_for_run(
        &self,
        session_id: u32,
        battle_id: u32,
        battle_instance_id: u32,
    ) {
        self.clear_battle_route(session_id, Some((battle_id, battle_instance_id)));
    }

    fn clear_battle_route(&self, session_id: u32, expected: Option<(u32, u32)>) {
        let mut routes = self.battle_sessions.lock().unwrap();
        let Some(state) = routes.get(&session_id).copied() else {
            return;
        };
        if expected.is_some_and(|run| run != (state.battle_id, state.battle_instance_id)) {
            return;
        }
        let mut by_instance = self.battle_instance_sessions.lock().unwrap();
        routes.remove(&session_id);
        Self::remove_battle_instance_session(&mut by_instance, session_id, state.battle_instance_id);
    }

    fn remove_battle_instance_session(
        by_instance: &mut HashMap<u32, HashSet<u32>>,
        session_id: u32,
        instance_id: u32,
    ) {
        if let Some(sessions) = by_instance.get_mut(&instance_id) {
            sessions.remove(&session_id);
            if sessions.is_empty() {
                by_instance.remove(&instance_id);
            }
        }
    }

    // ── 玩家进行中的战斗（跨 session，用于断线重连） ─────────

    pub(crate) fn bind_player_battle(&self, player_id: i64, battle: ActivePlayerBattle) {
        self.player_battles
            .lock()
            .unwrap()
            .insert(player_id, battle);
    }

    pub(crate) fn active_battle_for_player(&self, player_id: i64) -> Option<ActivePlayerBattle> {
        self.player_battles.lock().unwrap().get(&player_id).cloned()
    }

    /// 仅当记录仍指向该战斗时清除（避免误删玩家后来开始的新战斗）。
    pub(crate) fn clear_player_battle(&self, player_id: i64, battle_id: u32) {
        let mut battles = self.player_battles.lock().unwrap();
        if battles.get(&player_id).map(|b| b.battle_id) == Some(battle_id) {
            battles.remove(&player_id);
        }
    }

    /// 战斗结束：清除所有指向该战斗的玩家记录，返回受影响的玩家。
    pub(crate) fn clear_player_battles_of(&self, battle_id: u32) -> Vec<i64> {
        let mut battles = self.player_battles.lock().unwrap();
        let players: Vec<i64> = battles
            .iter()
            .filter(|(_, b)| b.battle_id == battle_id)
            .map(|(pid, _)| *pid)
            .collect();
        for pid in &players {
            battles.remove(pid);
        }
        players
    }

    pub(crate) fn register_battle(&self, battle_id: u32, record: BattleRecord) {
        self.active_battles
            .lock()
            .unwrap()
            .insert(battle_id, record);
    }

    /// 撤销尚未真正开始的战斗（编排中途失败）：删除战斗记录与仍指向它的玩家记录。
    pub(crate) fn unregister_battle(&self, battle_id: u32) {
        self.active_battles.lock().unwrap().remove(&battle_id);
        // 实例下线可能已认领战斗，但仍保留了等待恢复的玩家索引。
        self.clear_player_battles_of(battle_id);
    }

    // ── 场景切换互斥 ───────────────────────────────────────

    /// 原子地占用一组会话的切换权；任一会话已在切换中则全部不占用并返回 None。
    pub(crate) fn try_begin_transition(&self, sessions: &[u32]) -> Option<TransitionGuard<'_>> {
        let mut busy = self.session_transitions.lock().unwrap();
        if sessions.iter().any(|sid| busy.contains(sid)) {
            return None;
        }
        busy.extend(sessions.iter().copied());
        Some(TransitionGuard {
            shared: self,
            sessions: sessions.to_vec(),
        })
    }

    pub(crate) fn session_for_player(&self, player_id: i64) -> Option<u32> {
        self.account_sessions
            .lock()
            .unwrap()
            .get(&player_id)
            .copied()
    }

    pub(crate) fn bind_town_session(&self, session_id: u32, town_instance_id: u32) {
        let _lifecycle = self.town_service_lifecycle.lock().unwrap();
        let mut towns = self.town_sessions.lock().unwrap();
        self.bind_town_locked(&mut towns, session_id, town_instance_id);
    }

    fn bind_town_locked(
        &self,
        towns: &mut HashMap<u32, TownSessionState>,
        session_id: u32,
        town_instance_id: u32,
    ) {
        let mut by_instance = self.town_instance_sessions.lock().unwrap();
        if let Some(old) = towns.get(&session_id) {
            if let Some(sessions) = by_instance.get_mut(&old.instance_id) {
                sessions.remove(&session_id);
                if sessions.is_empty() {
                    by_instance.remove(&old.instance_id);
                }
            }
        }
        let generation = self
            .town_binding_counter
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .expect("Town binding generation exhausted");
        towns.insert(
            session_id,
            TownSessionState {
                instance_id: town_instance_id,
                generation,
            },
        );
        by_instance
            .entry(town_instance_id)
            .or_default()
            .insert(session_id);
    }

    pub(crate) fn clear_town_session(&self, session_id: u32) {
        let mut towns = self.town_sessions.lock().unwrap();
        let old = towns.remove(&session_id);
        if let Some(state) = old {
            let mut by_instance = self.town_instance_sessions.lock().unwrap();
            if let Some(sessions) = by_instance.get_mut(&state.instance_id) {
                sessions.remove(&session_id);
                if sessions.is_empty() {
                    by_instance.remove(&state.instance_id);
                }
            }
        }
    }

    pub(crate) fn town_instance_for_session(&self, session_id: u32) -> Option<u32> {
        self.town_sessions
            .lock()
            .unwrap()
            .get(&session_id)
            .map(|state| state.instance_id)
    }

    pub(crate) fn session_in_battle(&self, session_id: u32) -> bool {
        self.battle_sessions
            .lock()
            .unwrap()
            .contains_key(&session_id)
    }

    /// True only when this session's battle route is exactly battle_id/instance.
    pub(crate) fn session_battle_matches(
        &self,
        session_id: u32,
        battle_id: u32,
        battle_instance_id: u32,
    ) -> bool {
        self.battle_sessions
            .lock()
            .unwrap()
            .get(&session_id)
            .is_some_and(|state| {
                state.battle_id == battle_id && state.battle_instance_id == battle_instance_id
            })
    }

    pub(crate) fn session_in_town(&self, session_id: u32) -> bool {
        self.town_sessions.lock().unwrap().contains_key(&session_id)
    }

    pub(crate) fn create_party(
        &self,
        name: String,
        leader: PartyMember,
        presence: &PartyPresence,
    ) -> Result<PartySnapshot, PartyError> {
        self.with_party_presence(presence, |authority, sessions| {
            let party = authority.create(name, leader)?;
            self.notify_party_with_sessions(&party, sessions);
            Ok(party)
        })
    }

    pub(crate) fn invite_to_party(
        &self,
        from: PartyMember,
        target_player_id: i64,
        expected: &PartySnapshot,
        presence: &PartyPresence,
        now: Instant,
    ) -> Result<PendingPartyInvite, PartyError> {
        self.with_party_presence(presence, |authority, sessions| {
            if authority.party_for(from.player_id).as_ref() != Some(expected) {
                return Err(PartyError::PartyChanged);
            }
            if expected.leader_player_id != from.player_id {
                return Err(PartyError::NotCaptain);
            }
            let invite = authority.invite(from.player_id, target_player_id, now)?;
            let push = MessageType::GamePartyInvitePush(protocol::game::PartyInvitePush {
                party_id: invite.party_id,
                from_player_id: from.player_id,
                from_name: from.name,
                from_class_id: from.class_id,
                invitation_id: invite.invitation_id,
                remaining_ms: invite.remaining_ms(now),
            });
            self.send_msg(&push, 0, sessions[&target_player_id]);
            Ok(invite)
        })
    }

    pub(crate) fn party_invitation_for(
        &self,
        target_player_id: i64,
        from_player_id: i64,
        now: Instant,
    ) -> Option<PendingPartyInvite> {
        self.party_authority
            .lock()
            .unwrap()
            .invitation_for(target_player_id, from_player_id, now)
    }

    pub(crate) fn respond_party_invitation(
        &self,
        session_id: u32,
        invitation: PendingPartyInvite,
        invitation_id: u64,
        accept: bool,
        member: PartyMember,
        expected: &PartySnapshot,
        presence: Option<&PartyPresence>,
        now: Instant,
    ) -> Result<Option<PartySnapshot>, PartyError> {
        let commit = |authority: &mut party::PartyAuthority, sessions: &HashMap<i64, u32>| {
            if sessions.get(&member.player_id).copied() != Some(session_id) {
                return Err(PartyError::InactiveSession);
            }
            if invitation.invitation_id != invitation_id {
                return Err(PartyError::PartyChanged);
            }
            if authority.party_for(invitation.from_player_id).as_ref() != Some(expected)
                || authority.invitation_for(member.player_id, invitation.from_player_id, now)
                    != Some(invitation)
            {
                return Err(PartyError::PartyChanged);
            }
            let actor_player_id = member.player_id;
            let actor_name = member.name.clone();
            let result = authority.respond(
                member.player_id,
                invitation.from_player_id,
                invitation.party_id,
                accept,
                member,
                now,
            )?;
            if let Some(party) = &result {
                self.notify_party_with_sessions(party, sessions);
            }
            if let Some(recipient) = sessions.get(&invitation.from_player_id) {
                self.send_msg(
                    &MessageType::GamePartyActionResultPush(
                        protocol::game::PartyActionResultPush {
                            party_id: invitation.party_id,
                            action_id: invitation.invitation_id,
                            kind: protocol::game::PartyActionKind::PartyActionInvite as i32,
                            actor_player_id,
                            actor_name,
                            accepted: accept,
                        },
                    ),
                    0,
                    *recipient,
                );
            }
            Ok(result)
        };
        if let Some(presence) = presence {
            self.with_party_presence(presence, commit)
        } else {
            let sessions = self.account_sessions.lock().unwrap();
            let mut authority = self.party_authority.lock().unwrap();
            commit(&mut authority, &sessions)
        }
    }

    fn with_party_presence<T>(
        &self,
        presence: &PartyPresence,
        commit: impl FnOnce(&mut party::PartyAuthority, &HashMap<i64, u32>) -> Result<T, PartyError>,
    ) -> Result<T, PartyError> {
        // Membership commits and their pushes finish before an offline event can invalidate these routes.
        let sessions = self.account_sessions.lock().unwrap();
        let towns = self.town_sessions.lock().unwrap();
        for (player_id, session_id) in &presence.participants {
            if sessions.get(player_id) != Some(session_id) {
                return Err(PartyError::InactiveSession);
            }
            if towns.get(session_id).map(|state| state.instance_id)
                != Some(presence.town_instance_id)
            {
                return Err(PartyError::NotInTown);
            }
        }
        let mut authority = self.party_authority.lock().unwrap();
        commit(&mut authority, &sessions)
    }

    pub(crate) fn party_for_player(&self, player_id: i64) -> Option<PartySnapshot> {
        self.party_authority.lock().unwrap().party_for(player_id)
    }

    pub(crate) fn party_has_offline_member(&self, party_id: u64) -> bool {
        self.party_authority
            .lock()
            .unwrap()
            .has_offline_member(party_id)
    }

    pub(crate) fn party_member_character_id(&self, player_id: i64) -> Option<i64> {
        self.party_authority
            .lock()
            .unwrap()
            .party_for(player_id)?
            .members
            .into_iter()
            .find(|member| member.player_id == player_id)
            .map(|member| member.character_id)
    }

    /// Publish the authoritative roster only after the current session confirms
    /// the retained character, so login-time pushes cannot be lost by UI reset.
    pub(crate) fn confirm_party_member_session(
        &self,
        player_id: i64,
        session_id: u32,
        character_id: i64,
    ) -> Result<Option<PartySnapshot>, PartyError> {
        let sessions = self.account_sessions.lock().unwrap();
        if sessions.get(&player_id) != Some(&session_id) {
            return Err(PartyError::InactiveSession);
        }
        let mut authority = self.party_authority.lock().unwrap();
        let Some(current) = authority.party_for(player_id) else {
            return Ok(None);
        };
        if current
            .members
            .iter()
            .find(|member| member.player_id == player_id)
            .is_none_or(|member| member.character_id != character_id)
        {
            return Err(PartyError::PartyChanged);
        }
        let party = authority
            .set_online(player_id, true)
            .ok_or(PartyError::PartyChanged)?;
        self.notify_party_with_sessions(&party, &sessions);
        Ok(Some(party))
    }

    pub(crate) fn remove_party_member(&self, player_id: i64) -> Option<PartyRemoval> {
        let sessions = self.account_sessions.lock().unwrap();
        self.remove_party_member_with_sessions(player_id, &sessions)
    }

    pub(crate) fn remove_party_member_for_session(&self, session_id: u32) -> Option<PartyRemoval> {
        let sessions = self.account_sessions.lock().unwrap();
        let player_id = sessions
            .iter()
            .find_map(|(id, sid)| (*sid == session_id).then_some(*id))?;
        self.remove_party_member_with_sessions(player_id, &sessions)
    }

    /// Explicit client departure. Disconnect handling marks a retained slot offline.
    pub(crate) fn remove_party_member_explicit_for_session(
        &self,
        session_id: u32,
    ) -> Option<PartyRemoval> {
        let sessions = self.account_sessions.lock().unwrap();
        let player_id = sessions
            .iter()
            .find_map(|(id, sid)| (*sid == session_id).then_some(*id))?;
        self.remove_party_member_with_sessions(player_id, &sessions)
    }

    pub(crate) fn kick_offline_party_member(
        &self,
        captain_session_id: u32,
        expected: &PartySnapshot,
        captain_player_id: i64,
        target_player_id: i64,
    ) -> Result<Option<PartySnapshot>, PartyError> {
        let sessions = self.account_sessions.lock().unwrap();
        if sessions.get(&captain_player_id) != Some(&captain_session_id) {
            return Err(PartyError::InactiveSession);
        }
        let mut authority = self.party_authority.lock().unwrap();
        if authority.party_for(captain_player_id).as_ref() != Some(expected)
            || expected.leader_player_id != captain_player_id
            || target_player_id == captain_player_id
            || authority
                .party_for(target_player_id)
                .as_ref()
                .map(|party| party.party_id)
                != Some(expected.party_id)
            || !authority.is_offline(target_player_id)
        {
            return Err(PartyError::PartyChanged);
        }
        let was_captain = authority
            .party_for(target_player_id)
            .is_some_and(|party| party.leader_player_id == target_player_id);
        let removal = authority
            .remove_member(target_player_id)
            .ok_or(PartyError::PartyChanged)?;
        self.notify_party_removal(&authority, &sessions, &removal, was_captain);
        Ok(removal.remaining)
    }

    fn notify_party_removal(
        &self,
        authority: &party::PartyAuthority,
        sessions: &HashMap<i64, u32>,
        removal: &PartyRemoval,
        was_captain: bool,
    ) {
        for member_id in &removal.previous_member_ids {
            let Some(session_id) = sessions.get(member_id).copied() else {
                continue;
            };
            let message = if *member_id == removal.removed_player_id || removal.remaining.is_none()
            {
                protocol::game::PartyStatePush {
                    party_id: removal.party_id,
                    members: vec![],
                    leader_player_id: 0,
                    name: String::new(),
                    revision: removal.revision,
                    in_dungeon: false,
                }
            } else {
                let party = removal.remaining.as_ref().unwrap();
                protocol::game::PartyStatePush {
                    party_id: party.party_id,
                    members: party.member_info(),
                    leader_player_id: party.leader_player_id,
                    name: party.name.clone(),
                    revision: party.revision,
                    in_dungeon: party.in_dungeon,
                }
            };
            self.send_msg(&MessageType::GamePartyStatePush(message), 0, session_id);
        }
        if was_captain && let Some(party) = &removal.remaining {
            self.notify_pending_party_joins(authority, party, sessions, Instant::now());
        }
    }

    // The framework callback, dispatch cleanup and session stop can arrive in any
    // order. The original binding owns a single handoff and PvE cleanup.
    fn mark_session_offline_with_sessions(
        &self,
        player_id: i64,
        session_id: u32,
        sessions: &mut HashMap<i64, u32>,
    ) -> bool {
        if sessions.get(&player_id) != Some(&session_id) {
            return false;
        }
        self.mark_party_member_offline_with_sessions(player_id, sessions);
        self.clear_party_player_battle_for_session(session_id);
        true
    }

    fn mark_party_member_offline_with_sessions(
        &self,
        player_id: i64,
        sessions: &mut HashMap<i64, u32>,
    ) {
        let mut authority = self.party_authority.lock().unwrap();
        let previous = authority.party_for(player_id);
        let party = authority.mark_offline(player_id);
        sessions.remove(&player_id);
        let online_sessions: HashMap<_, _> = sessions
            .iter()
            .filter(|(id, _)| !authority.is_offline(**id))
            .map(|(id, session_id)| (*id, *session_id))
            .collect();
        let Some(party) = party else {
            return;
        };
        self.notify_party_with_sessions(&party, &online_sessions);
        if previous
            .as_ref()
            .is_some_and(|old| old.leader_player_id != party.leader_player_id)
        {
            self.notify_pending_party_joins(&authority, &party, &online_sessions, Instant::now());
        }
    }

    fn remove_party_member_with_sessions(
        &self,
        player_id: i64,
        sessions: &HashMap<i64, u32>,
    ) -> Option<PartyRemoval> {
        let mut authority = self.party_authority.lock().unwrap();
        let was_captain = authority
            .party_for(player_id)
            .is_some_and(|party| party.leader_player_id == player_id);
        let removal = authority.remove_member(player_id)?;
        self.notify_party_removal(&authority, sessions, &removal, was_captain);
        Some(removal)
    }

    fn notify_pending_party_joins(
        &self,
        authority: &party::PartyAuthority,
        party: &PartySnapshot,
        sessions: &HashMap<i64, u32>,
        now: Instant,
    ) {
        let Some(captain_session) = sessions.get(&party.leader_player_id) else {
            return;
        };
        for request in authority.pending_join_requests(party.party_id, now) {
            let Some(requester_session) = sessions.get(&request.requester_player_id) else {
                continue;
            };
            let Some(character) = self.character_for_session(*requester_session) else {
                continue;
            };
            self.send_msg(
                &MessageType::GamePartyJoinRequestPush(protocol::game::PartyJoinRequestPush {
                    party_id: request.party_id,
                    requester_player_id: request.requester_player_id,
                    requester_name: character.name,
                    requester_class_id: character.class_id,
                    requester_level: character.level,
                    request_id: request.request_id,
                    remaining_ms: request.remaining_ms(now),
                }),
                0,
                *captain_session,
            );
        }
    }

    fn notify_party_with_sessions(&self, party: &PartySnapshot, sessions: &HashMap<i64, u32>) {
        let push = MessageType::GamePartyStatePush(protocol::game::PartyStatePush {
            party_id: party.party_id,
            members: party.member_info(),
            leader_player_id: party.leader_player_id,
            name: party.name.clone(),
            revision: party.revision,
            in_dungeon: party.in_dungeon,
        });
        for member in &party.members {
            if let Some(session_id) = sessions.get(&member.player_id).copied() {
                self.send_msg(&push, 0, session_id);
            }
        }
    }

    pub(crate) fn browse_parties(&self) -> Vec<PartySnapshot> {
        self.party_authority.lock().unwrap().browse()
    }

    pub(crate) fn inspect_party(&self, party_id: u64) -> Option<PartySnapshot> {
        self.party_authority.lock().unwrap().inspect(party_id)
    }

    pub(crate) fn party_for_member(&self, player_id: i64) -> Option<PartySnapshot> {
        self.party_authority.lock().unwrap().party_for(player_id)
    }

    pub(crate) fn invite_to_party_complete(
        &self,
        from: PartyMember,
        target_player_id: i64,
        expected: &PartySnapshot,
        presence: &PartyPresence,
        now: Instant,
    ) -> Result<PendingPartyInvite, PartyError> {
        self.invite_to_party(from, target_player_id, expected, presence, now)
    }

    pub(crate) fn set_party_dungeon(
        &self,
        party_id: u64,
        captain_player_id: i64,
        in_dungeon: bool,
    ) -> Result<PartySnapshot, PartyError> {
        let sessions = self.account_sessions.lock().unwrap();
        let mut authority = self.party_authority.lock().unwrap();
        let party = authority.set_in_dungeon(party_id, captain_player_id, in_dungeon)?;
        self.notify_party_with_sessions(&party, &sessions);
        Ok(party)
    }

    pub(crate) fn reserve_party_dungeon(
        &self,
        expected: &PartySnapshot,
        presence: &PartyPresence,
    ) -> Result<PartySnapshot, PartyError> {
        self.with_party_presence(presence, |authority, _| {
            if authority.party_for(expected.leader_player_id).as_ref() != Some(expected) {
                return Err(PartyError::PartyChanged);
            }
            authority.set_in_dungeon(expected.party_id, expected.leader_player_id, true)
        })
    }

    pub(crate) async fn town_scene_players(
        &self,
        session_id: u32,
        player_id: i64,
    ) -> Result<protocol::town_internal::TownScenePlayersResp, RpcError> {
        let town_instance = self
            .town_instance_for_session(session_id)
            .ok_or_else(|| RpcError::Send("player is not in town".to_string()))?;
        let response = self
            .request_server(
                ServerSource::new(SERVICE_ID_TOWN, town_instance as i32),
                MessageType::TownInternalTownScenePlayersReq(
                    protocol::town_internal::TownScenePlayersReq {
                        session_id,
                        player_id,
                        subscribed_only: false,
                    },
                ),
            )
            .await?;
        match response {
            MessageType::TownInternalTownScenePlayersResp(resp) if resp.code == 0 => Ok(resp),
            MessageType::TownInternalTownScenePlayersResp(resp) => {
                Err(RpcError::Send(resp.message))
            }
            _ => Err(RpcError::Send(
                "invalid town scene-player response".to_string(),
            )),
        }
    }

    pub(crate) fn register_party_dungeon(
        &self,
        record: PartyDungeonRecord,
    ) -> Result<(), PartyError> {
        for member in &record.members {
            let attempt = member
                .enter_id
                .checked_add(1)
                .ok_or(PartyError::IdExhausted)?;
            if member.enter_id == 0 || member.return_enter_id != attempt {
                return Err(PartyError::InvalidMember);
            }
        }
        let battle_id = record.battle_id;
        let sessions: Vec<_> = record
            .members
            .iter()
            .map(|member| member.session_id)
            .collect();
        self.party_dungeons
            .lock()
            .unwrap()
            .insert(battle_id, record);
        let mut status = self.party_dungeon_member_status.lock().unwrap();
        for session_id in sessions {
            status.insert((battle_id, session_id), PartyDungeonMemberStatus::Active);
        }
        Ok(())
    }

    pub(crate) fn mark_party_battle_route_attempt(
        &self,
        battle_id: u32,
        session_id: u32,
        battle_instance_id: u32,
    ) -> bool {
        let records = self.party_dungeons.lock().unwrap();
        let Some(record) = records.get(&battle_id) else {
            return false;
        };
        if record.battle_instance_id != battle_instance_id
            || !record
                .members
                .iter()
                .any(|member| member.session_id == session_id)
        {
            return false;
        }
        self.party_battle_route_attempts
            .lock()
            .unwrap()
            .insert((battle_id, session_id), battle_instance_id);
        true
    }

    fn clear_party_battle_route_attempt(
        &self,
        battle_id: u32,
        session_id: u32,
        battle_instance_id: u32,
    ) {
        let mut attempts = self.party_battle_route_attempts.lock().unwrap();
        if attempts.get(&(battle_id, session_id)) == Some(&battle_instance_id) {
            attempts.remove(&(battle_id, session_id));
        }
    }

    pub(crate) fn party_dungeon_for_party(&self, party_id: u64) -> Option<PartyDungeonRecord> {
        self.party_dungeons
            .lock()
            .unwrap()
            .values()
            .find(|record| record.party_id == party_id)
            .cloned()
    }

    pub(crate) fn begin_party_dungeon_member_leave(
        &self,
        player_id: i64,
        session_id: u32,
    ) -> Result<(PartyDungeonRecord, PartyDungeonMemberReturn), PartyError> {
        let sessions = self.account_sessions.lock().unwrap();
        if sessions.get(&player_id) != Some(&session_id) {
            return Err(PartyError::InactiveSession);
        }
        let authority = self.party_authority.lock().unwrap();
        let party = authority
            .party_for(player_id)
            .ok_or(PartyError::NotInParty)?;
        if !party.in_dungeon || !authority.is_online(player_id) {
            return Err(PartyError::PartyChanged);
        }
        let records = self.party_dungeons.lock().unwrap();
        let record = records
            .get(
                &self
                    .active_battle_for_player(player_id)
                    .ok_or(PartyError::PartyChanged)?
                    .battle_id,
            )
            .filter(|record| record.party_id == party.party_id)
            .cloned()
            .ok_or(PartyError::PartyChanged)?;
        let member = record
            .members
            .iter()
            .find(|member| member.player_id == player_id && member.session_id == session_id)
            .cloned()
            .ok_or(PartyError::PartyChanged)?;
        let mut statuses = self.party_dungeon_member_status.lock().unwrap();
        let state = statuses.entry((record.battle_id, session_id)).or_default();
        if *state != PartyDungeonMemberStatus::Active {
            return Err(PartyError::PartyChanged);
        }
        *state = PartyDungeonMemberStatus::Removing;
        Ok((record, member))
    }

    pub(crate) fn finish_party_dungeon_member_removal(
        &self,
        battle_id: u32,
        party_dungeon_id: u64,
        player_id: i64,
        session_id: u32,
        accepted: bool,
    ) -> bool {
        let records = self.party_dungeons.lock().unwrap();
        let matches = records.get(&battle_id).is_some_and(|record| {
            record.party_dungeon_id == party_dungeon_id
                && record
                    .members
                    .iter()
                    .any(|member| member.player_id == player_id && member.session_id == session_id)
        });
        if !matches {
            return false;
        }
        let mut statuses = self.party_dungeon_member_status.lock().unwrap();
        let state = statuses.entry((battle_id, session_id)).or_default();
        if *state != PartyDungeonMemberStatus::Removing {
            return false;
        }
        *state = if accepted {
            PartyDungeonMemberStatus::Returning
        } else {
            PartyDungeonMemberStatus::Active
        };
        true
    }

    pub(crate) fn commit_party_member_departure(
        &self,
        battle_id: u32,
        party_dungeon_id: u64,
        player_id: i64,
        session_id: u32,
    ) -> Result<(), PartyError> {
        let sessions = self.account_sessions.lock().unwrap();
        let active = sessions.get(&player_id) == Some(&session_id);
        let finished = self.finish_party_dungeon_member_removal(
            battle_id,
            party_dungeon_id,
            player_id,
            session_id,
            active,
        );
        if !active {
            return Err(PartyError::InactiveSession);
        }
        if !finished {
            return Err(PartyError::PartyChanged);
        }
        self.remove_party_member_with_sessions(player_id, &sessions);
        Ok(())
    }

    pub(crate) fn party_dungeon_member_status(
        &self,
        battle_id: u32,
        session_id: u32,
    ) -> PartyDungeonMemberStatus {
        self.party_dungeon_member_status
            .lock()
            .unwrap()
            .get(&(battle_id, session_id))
            .copied()
            .unwrap_or(PartyDungeonMemberStatus::Active)
    }

    pub(crate) fn battle_enrollment_epoch(&self) -> u128 {
        self.battle_service_lifecycle.lock().unwrap().epoch
    }

    pub(crate) fn enroll_party_dungeon(&self, epoch: u128, record: PartyDungeonRecord) -> bool {
        self.enroll_party_dungeon_with_route_attempts(epoch, record, &[])
    }

    pub(crate) fn enroll_party_dungeon_with_route_attempts(
        &self,
        epoch: u128,
        record: PartyDungeonRecord,
        initially_bound_sessions: &[u32],
    ) -> bool {
        let lifecycle = self.battle_service_lifecycle.lock().unwrap();
        if lifecycle.epoch != epoch
            || lifecycle.instances.get(&record.battle_instance_id) == Some(&false)
        {
            return false;
        }
        assert!(initially_bound_sessions.iter().all(|session_id| {
            record
                .members
                .iter()
                .any(|member| member.session_id == *session_id)
        }));
        // Lifecycle -> active battles -> party records is also the result validation order.
        let mut active = self.active_battles.lock().unwrap();
        self.register_party_dungeon(record.clone())
            .expect("validated return intent");
        let mut route_attempts = self.party_battle_route_attempts.lock().unwrap();
        for session_id in initially_bound_sessions {
            route_attempts.insert((record.battle_id, *session_id), record.battle_instance_id);
        }
        active.insert(
            record.battle_id,
            BattleRecord {
                battle_instance_id: record.battle_instance_id,
                player_ids: record
                    .members
                    .iter()
                    .map(|member| member.player_id)
                    .collect(),
            },
        );
        true
    }

    pub(crate) async fn request_party_battle_timeout(
        &self,
        record: &PartyDungeonRecord,
        message: MessageType,
        timeout: Duration,
    ) -> Result<MessageType, RpcError> {
        let request = self.request_server_timeout(
            ServerSource::new(SERVICE_ID_BATTLE, record.battle_instance_id as i32),
            message,
            timeout,
        );
        tokio::pin!(request);
        let mut sent = false;
        poll_fn(|cx| {
            if sent {
                // Complete the original RPC so its response/timeout removes its
                // pending entry. Offline recovery supersedes any subsequent send.
                return request.as_mut().poll(cx);
            }
            // Polling first enqueues the RPC synchronously. Serialize that send with
            // offline/online, so an old room can never be canceled on a replacement process.
            let lifecycle = self.battle_service_lifecycle.lock().unwrap();
            if lifecycle.instances.get(&record.battle_instance_id) == Some(&false)
                || self
                    .active_battles
                    .lock()
                    .unwrap()
                    .get(&record.battle_id)
                    .is_none_or(|active| active.battle_instance_id != record.battle_instance_id)
            {
                return std::task::Poll::Ready(Err(RpcError::Send(
                    "party battle destination is no longer active".into(),
                )));
            }
            sent = true;
            request.as_mut().poll(cx)
        })
        .await
    }

    pub(crate) fn publish_party_dungeon_start(
        &self,
        expected: &PartySnapshot,
        record: &PartyDungeonRecord,
    ) -> bool {
        let _lifecycle = self.battle_service_lifecycle.lock().unwrap();
        let sessions = self.account_sessions.lock().unwrap();
        let authority = self.party_authority.lock().unwrap();
        let active = self.active_battles.lock().unwrap();
        if authority.inspect(expected.party_id).as_ref() != Some(expected)
            || !active.contains_key(&record.battle_id)
            || record
                .members
                .iter()
                .any(|member| sessions.get(&member.player_id) != Some(&member.session_id))
        {
            return false;
        }
        let roster = expected.member_info();
        let push = MessageType::GamePartyDungeonStartPush(protocol::game::PartyDungeonStartPush {
            battle_id: record.battle_id,
            room_id: record.room_id,
            copy_id: record.copy_id,
            party_dungeon_id: record.party_dungeon_id,
            class_ids: roster.iter().map(|member| member.class_id).collect(),
            roster,
        });
        // Enqueue the complete batch before an offline event can alter its recipients.
        for member in &record.members {
            self.send_msg(&push, 0, member.session_id);
        }
        true
    }

    fn take_party_dungeon(&self, battle_id: u32) -> Option<PartyDungeonRecord> {
        self.party_dungeons.lock().unwrap().remove(&battle_id)
    }

    pub(crate) fn clear_party_dungeon(&self, battle_id: u32) {
        self.party_dungeons.lock().unwrap().remove(&battle_id);
        self.party_dungeon_member_status
            .lock()
            .unwrap()
            .retain(|(current_battle_id, _), _| *current_battle_id != battle_id);
        self.party_battle_route_attempts
            .lock()
            .unwrap()
            .retain(|(current_battle_id, _), _| *current_battle_id != battle_id);
    }

    pub(crate) fn party_dungeon(&self, battle_id: u32) -> Option<PartyDungeonRecord> {
        self.party_dungeons.lock().unwrap().get(&battle_id).cloned()
    }

    pub(crate) fn request_party_join(
        &self,
        expected: &PartySnapshot,
        requester: PartyMember,
        presence: &PartyPresence,
        now: Instant,
    ) -> Result<PendingPartyJoin, PartyError> {
        self.with_party_presence(presence, |authority, sessions| {
            if authority.inspect(expected.party_id).as_ref() != Some(expected) {
                return Err(PartyError::PartyChanged);
            }
            if sessions.get(&requester.player_id)
                != presence
                    .participants
                    .iter()
                    .find(|(player_id, _)| *player_id == requester.player_id)
                    .map(|(_, session)| session)
            {
                return Err(PartyError::InactiveSession);
            }
            let captain_session = sessions
                .get(&expected.leader_player_id)
                .ok_or(PartyError::InactiveSession)?;
            let request = authority.request_join(expected.party_id, requester.player_id, now)?;
            self.send_msg(
                &MessageType::GamePartyJoinRequestPush(protocol::game::PartyJoinRequestPush {
                    party_id: request.party_id,
                    requester_player_id: requester.player_id,
                    requester_name: requester.name,
                    requester_class_id: requester.class_id,
                    requester_level: requester.level,
                    request_id: request.request_id,
                    remaining_ms: request.remaining_ms(now),
                }),
                0,
                *captain_session,
            );
            Ok(request)
        })
    }

    pub(crate) fn party_join_request_for(
        &self,
        party_id: u64,
        requester_player_id: i64,
        now: Instant,
    ) -> Option<PendingPartyJoin> {
        self.party_authority
            .lock()
            .unwrap()
            .join_request_for(party_id, requester_player_id, now)
    }

    pub(crate) fn respond_party_join(
        &self,
        captain_session_id: u32,
        request: PendingPartyJoin,
        captain_player_id: i64,
        accept: bool,
        member: PartyMember,
        presence: Option<&PartyPresence>,
        now: Instant,
    ) -> Result<Option<PartySnapshot>, PartyError> {
        let commit = |authority: &mut party::PartyAuthority, sessions: &HashMap<i64, u32>| {
            if sessions.get(&captain_player_id) != Some(&captain_session_id) {
                return Err(PartyError::InactiveSession);
            }
            let actor = authority
                .party_for(captain_player_id)
                .and_then(|party| {
                    party
                        .members
                        .into_iter()
                        .find(|member| member.player_id == captain_player_id)
                })
                .ok_or(PartyError::NotCaptain)?;
            let party =
                authority.respond_join_request(request, captain_player_id, accept, member, now)?;
            if let Some(party) = &party {
                self.notify_party_with_sessions(party, sessions);
            }
            if let Some(recipient) = sessions.get(&request.requester_player_id) {
                self.send_msg(
                    &MessageType::GamePartyActionResultPush(
                        protocol::game::PartyActionResultPush {
                            party_id: request.party_id,
                            action_id: request.request_id,
                            kind: protocol::game::PartyActionKind::PartyActionJoinRequest as i32,
                            actor_player_id: captain_player_id,
                            actor_name: actor.name,
                            accepted: accept,
                        },
                    ),
                    0,
                    *recipient,
                );
            }
            Ok(party)
        };
        if let Some(presence) = presence {
            self.with_party_presence(presence, commit)
        } else {
            let sessions = self.account_sessions.lock().unwrap();
            let mut authority = self.party_authority.lock().unwrap();
            commit(&mut authority, &sessions)
        }
    }

    pub(crate) fn transfer_party_captain(
        &self,
        session_id: u32,
        expected: &PartySnapshot,
        captain_player_id: i64,
        target_player_id: i64,
        presence: &PartyPresence,
    ) -> Result<PartySnapshot, PartyError> {
        self.with_party_presence(presence, |authority, sessions| {
            if sessions.get(&captain_player_id) != Some(&session_id)
                || authority.party_for(captain_player_id).as_ref() != Some(expected)
            {
                return Err(PartyError::PartyChanged);
            }
            let party = authority.transfer_captain(
                expected.party_id,
                captain_player_id,
                target_player_id,
            )?;
            self.notify_party_with_sessions(&party, sessions);
            self.notify_pending_party_joins(authority, &party, sessions, Instant::now());
            Ok(party)
        })
    }

    // ── 待定决斗 ───────────────────────────────────────────

    pub(crate) fn add_pending_duel(&self, pending: PendingDuel) {
        self.pending_duels
            .lock()
            .unwrap()
            .insert(pending.challenger_session, pending);
    }

    pub(crate) fn find_pending_duel_for_target(&self, target_session: u32) -> Option<PendingDuel> {
        self.pending_duels
            .lock()
            .unwrap()
            .values()
            .find(|p| p.target_session == target_session)
            .copied()
    }

    /// 移除并返回所有已过期的邀请，由调用方通知挑战者。
    pub(crate) fn take_expired_duels(&self, now: Instant) -> Vec<PendingDuel> {
        let mut duels = self.pending_duels.lock().unwrap();
        let expired: Vec<PendingDuel> = duels
            .values()
            .filter(|p| p.is_expired(now))
            .copied()
            .collect();
        for p in &expired {
            duels.remove(&p.challenger_session);
        }
        expired
    }

    pub(crate) fn has_pending_duel_from(&self, challenger_session: u32) -> bool {
        self.pending_duels
            .lock()
            .unwrap()
            .contains_key(&challenger_session)
    }

    pub(crate) fn remove_pending_duel(&self, challenger_session: u32) -> Option<PendingDuel> {
        self.pending_duels
            .lock()
            .unwrap()
            .remove(&challenger_session)
    }

    pub(crate) fn remove_pending_duels_for_session(&self, session_id: u32) {
        let mut duels = self.pending_duels.lock().unwrap();
        duels.retain(|_, p| p.challenger_session != session_id && p.target_session != session_id);
    }

    // ── 选中角色缓存（跨 session 可读） ─────────────────────

    pub(crate) fn set_selected_character_for_session(
        &self,
        session_id: u32,
        character: protocol::types::CharacterInfo,
    ) {
        self.selected_characters
            .lock()
            .unwrap()
            .insert(session_id, character);
    }

    pub(crate) fn character_for_session(
        &self,
        session_id: u32,
    ) -> Option<protocol::types::CharacterInfo> {
        self.selected_characters
            .lock()
            .unwrap()
            .get(&session_id)
            .cloned()
    }

    /// 代指定 session 离开城镇场景（用于决斗等需要同时移动双方的流程）。
    pub(crate) async fn leave_town_for_session(&self, session_id: u32) -> bool {
        self.leave_town_session(session_id, true).await
    }

    pub(crate) async fn leave_town_session(&self, session_id: u32, remove_party: bool) -> bool {
        self.leave_town_session_timeout(session_id, remove_party, Duration::from_secs(10))
            .await
    }

    async fn leave_town_session_timeout(
        &self,
        session_id: u32,
        remove_party: bool,
        timeout: Duration,
    ) -> bool {
        use protocol::town_internal::TownLeaveSceneReq;

        let (player_id, original, epoch) = {
            let lifecycle = self.town_service_lifecycle.lock().unwrap();
            let sessions = self.account_sessions.lock().unwrap();
            let Some(player_id) = sessions
                .iter()
                .find_map(|(pid, sid)| (*sid == session_id).then_some(*pid))
            else {
                return false;
            };
            let original = self.town_sessions.lock().unwrap().get(&session_id).copied();
            let Some(original) = original else {
                if remove_party {
                    self.remove_party_member_with_sessions(player_id, &sessions);
                }
                return true;
            };
            if lifecycle.instances.get(&original.instance_id) == Some(&false) {
                return false;
            }
            (player_id, original, lifecycle.epoch)
        };

        let leave_req = MessageType::TownInternalTownLeaveSceneReq(TownLeaveSceneReq {
            session_id,
            player_id,
        });
        let confirmed = matches!(self
            .request_server_timeout(
                ServerSource::new(SERVICE_ID_TOWN, original.instance_id as i32),
                leave_req,
                timeout,
            )
            .await,
            Ok(MessageType::TownInternalTownLeaveSceneResp(resp)) if resp.code == 0);
        let absent = if confirmed {
            true
        } else {
            // An absent snapshot names exactly the queried player and retains its
            // attempt high-water mark. Empty/mismatched metadata cannot prove leave.
            matches!(self.query_town_presence_timeout(session_id, player_id, original.instance_id, false, timeout).await,
                Ok(snapshot) if snapshot.code == 0 && snapshot.scene.is_none()
                    && snapshot.players.is_empty() && snapshot.player_ids == [player_id]
                    && snapshot.enter_ids.len() == 1 && snapshot.accepted_enter_ids == [0])
        };
        if !absent {
            return false;
        }
        // The evidence and its authority are committed together, before a restart,
        // replacement login or a new binding can invalidate the original leave.
        let lifecycle = self.town_service_lifecycle.lock().unwrap();
        let sessions = self.account_sessions.lock().unwrap();
        let mut towns = self.town_sessions.lock().unwrap();
        if lifecycle.epoch != epoch
            || sessions.get(&player_id) != Some(&session_id)
            || towns.get(&session_id) != Some(&original)
        {
            return false;
        }
        towns.remove(&session_id);
        let mut by_instance = self.town_instance_sessions.lock().unwrap();
        if let Some(town_sessions) = by_instance.get_mut(&original.instance_id) {
            town_sessions.remove(&session_id);
            if town_sessions.is_empty() {
                by_instance.remove(&original.instance_id);
            }
        }
        drop(by_instance);
        if remove_party {
            self.remove_party_member_with_sessions(player_id, &sessions);
        }
        true
    }

    pub(crate) fn town_service_epoch(&self) -> u128 {
        self.town_service_lifecycle.lock().unwrap().epoch
    }

    pub(crate) async fn query_town_presence(
        &self,
        session_id: u32,
        player_id: i64,
        town_instance_id: u32,
    ) -> Result<protocol::town_internal::TownScenePlayersResp, RpcError> {
        self.query_town_presence_timeout(
            session_id,
            player_id,
            town_instance_id,
            false,
            Duration::from_secs(10),
        )
        .await
    }

    async fn query_town_presence_timeout(
        &self,
        session_id: u32,
        player_id: i64,
        town_instance_id: u32,
        subscribed_only: bool,
        timeout: Duration,
    ) -> Result<protocol::town_internal::TownScenePlayersResp, RpcError> {
        match self
            .request_server_timeout(
                ServerSource::new(SERVICE_ID_TOWN, town_instance_id as i32),
                MessageType::TownInternalTownScenePlayersReq(
                    protocol::town_internal::TownScenePlayersReq {
                        session_id,
                        player_id,
                        subscribed_only,
                    },
                ),
                timeout,
            )
            .await?
        {
            MessageType::TownInternalTownScenePlayersResp(snapshot) => Ok(snapshot),
            _ => Err(RpcError::Send("invalid Town presence response".into())),
        }
    }

    pub(crate) async fn leave_town_for_party_dungeon(&self, session_id: u32) -> bool {
        if !self.leave_town_session(session_id, false).await {
            return false;
        }
        match self
            .request_gateway(MessageType::GatewayInternalUnbindServiceReq(
                protocol::gateway_internal::UnbindServiceReq {
                    session_id,
                    service_id: SERVICE_ID_TOWN,
                },
            ))
            .await
        {
            Ok(MessageType::GatewayInternalUnbindServiceResp(resp))
                if resp.code == 0
                    && resp.session_id == session_id
                    && resp.service_id == SERVICE_ID_TOWN =>
            {
                true
            }
            _ => false,
        }
    }

    fn clear_party_player_battle_for_session(&self, session_id: u32) {
        let records = self.party_dungeons.lock().unwrap();
        let member_runs: Vec<_> = records
            .values()
            .filter_map(|record| {
                record
                    .members
                    .iter()
                    .any(|member| member.session_id == session_id)
                    .then_some((record.battle_id, record.battle_instance_id))
            })
            .collect();
        let mut battles = self.player_battles.lock().unwrap();
        for record in records.values() {
            for member in &record.members {
                if member.session_id == session_id
                    && battles
                        .get(&member.player_id)
                        .is_some_and(|battle| battle.battle_id == record.battle_id)
                {
                    battles.remove(&member.player_id);
                }
            }
        }
        drop(battles);
        drop(records);
        // Battle's gateway session-offline path removes the sim participant;
        // clear only an index still owned by this retained run.
        for (battle_id, battle_instance_id) in member_runs {
            self.clear_battle_session_for_run(session_id, battle_id, battle_instance_id);
            self.clear_party_battle_route_attempt(battle_id, session_id, battle_instance_id);
        }
    }

    pub(crate) fn cleanup_account_session(&self, account_id: i64, session_id: u32) {
        let mut sessions = self.account_sessions.lock().unwrap();
        if !self.mark_session_offline_with_sessions(account_id, session_id, &mut sessions) {
            if sessions.values().any(|sid| *sid == session_id) {
                return;
            }
            // Battle creation can finish after the framework claimed the disconnect.
            // Only a run with this original session can own a late PvE index.
            return self.clear_session_runtime_state(session_id);
        }
        self.clear_session_routes_and_caches(session_id);
    }

    /// Party dungeon disconnect is a departure; only Duel keeps a rejoin index.
    pub(crate) fn clear_session_runtime_state(&self, session_id: u32) {
        self.clear_party_player_battle_for_session(session_id);
        self.clear_session_routes_and_caches(session_id);
    }

    fn clear_session_routes_and_caches(&self, session_id: u32) {
        self.clear_battle_session(session_id);
        self.clear_town_session(session_id);
        self.remove_pending_duels_for_session(session_id);
        self.selected_characters.lock().unwrap().remove(&session_id);
    }

    // gateway 重连会换掉会话路由，战斗及玩家归属仍用于接收迟到结果和重新登录。
    fn clear_gateway_session_state(&self) {
        let sessions: Vec<_> = self
            .account_sessions
            .lock()
            .unwrap()
            .values()
            .copied()
            .collect();
        for session_id in sessions {
            self.clear_party_player_battle_for_session(session_id);
        }
        self.account_sessions.lock().unwrap().clear();
        {
            let mut routes = self.battle_sessions.lock().unwrap();
            let mut by_instance = self.battle_instance_sessions.lock().unwrap();
            routes.clear();
            by_instance.clear();
        }
        self.session_transitions.lock().unwrap().clear();
        self.pending_duels.lock().unwrap().clear();
        self.party_authority.lock().unwrap().clear();
        self.selected_characters.lock().unwrap().clear();
        self.town_sessions.lock().unwrap().clear();
        self.town_instance_sessions.lock().unwrap().clear();
    }

    fn clear_all_runtime_state(&self) {
        self.clear_gateway_session_state();
        self.player_battles.lock().unwrap().clear();
        self.active_battles.lock().unwrap().clear();
        self.party_dungeons.lock().unwrap().clear();
        self.party_dungeon_member_status.lock().unwrap().clear();
        self.party_battle_route_attempts.lock().unwrap().clear();
        self.party_recovery_tasks.lock().unwrap().clear();
    }

    fn is_session_logged_in(&self, session_id: u32) -> bool {
        self.account_sessions
            .lock()
            .unwrap()
            .values()
            .any(|sid| *sid == session_id)
    }

    /// 校验战斗结果来源：必须是 game 服创建的战斗，来自创建它的 battle 实例，且参战玩家一致。
    fn accept_battle_result(
        &self,
        source: ServerSource,
        req: &BattleResultReq,
    ) -> Result<(), String> {
        let battles = self.active_battles.lock().unwrap();
        let Some(record) = battles.get(&req.battle_id) else {
            return Err(format!("unknown battle_id={}", req.battle_id));
        };
        if source.instance_id < 0 || record.battle_instance_id != source.instance_id as u32 {
            return Err(format!(
                "battle_id={} belongs to instance {} but result came from {}",
                req.battle_id, record.battle_instance_id, source
            ));
        }
        let mut expected = record.player_ids.clone();
        expected.sort_unstable();
        let mut reported: Vec<i64> = req.players.iter().map(|p| p.player_id).collect();
        reported.sort_unstable();
        if expected != reported {
            return Err(format!(
                "battle_id={} participants mismatch expected={:?} reported={:?}",
                req.battle_id, expected, reported
            ));
        }
        let party_dungeon = self
            .party_dungeons
            .lock()
            .unwrap()
            .get(&req.battle_id)
            .cloned();
        match (req.mode, party_dungeon) {
            (mode, Some(party_dungeon))
                if mode == protocol::battle_internal::BattleMode::PartyDungeon as i32
                    && req.copy_id == party_dungeon.copy_id
                    && req.party_dungeon_id == party_dungeon.party_dungeon_id
                    && matches!(
                        req.pve_result,
                        value if value == protocol::battle_internal::PveResult::Victory as i32
                            || value == protocol::battle_internal::PveResult::Failure as i32
                            || value == protocol::battle_internal::PveResult::Aborted as i32
                    )
                    && record.player_ids.iter().copied().collect::<HashSet<_>>()
                        == party_dungeon
                            .members
                            .iter()
                            .map(|member| member.player_id)
                            .collect() => {}
            (mode, None)
                if mode == protocol::battle_internal::BattleMode::Duel as i32
                    && req.copy_id == 0
                    && req.party_dungeon_id == 0
                    && req.pve_result == protocol::battle_internal::PveResult::None as i32 => {}
            _ => {
                return Err(format!(
                    "battle result mode metadata mismatch battle_id={}",
                    req.battle_id
                ));
            }
        }
        Ok(())
    }

    async fn handle_battle_result(&self, source: ServerSource, req: BattleResultReq) {
        if let Err(reason) = self.accept_battle_result(source, &req) {
            warn!("rejected battle result: {}", reason);
            return;
        }
        // Claim the battle before any asynchronous work, including concurrent duplicate deliveries.
        if self
            .active_battles
            .lock()
            .unwrap()
            .remove(&req.battle_id)
            .is_none()
        {
            return;
        }
        let party_dungeon = self.party_dungeon(req.battle_id);

        let session_ids: Vec<u32> = {
            let battles = self.battle_sessions.lock().unwrap();
            battles
                .iter()
                .filter(|(_, state)| state.battle_id == req.battle_id)
                .map(|(sid, _)| *sid)
                .collect()
        };

        if let Some(record) = party_dungeon {
            self.schedule_party_recovery(record, session_ids);
            return;
        }

        // 玩家记录与 session 无关：断线中的玩家没有 session，也必须清掉，否则重新登录会误入已结束的战斗。
        self.clear_player_battles_of(req.battle_id);

        info!(
            "battle result battle_id={} winner_camp={} reason={} end_frame={}",
            req.battle_id, req.winner_camp, req.reason, req.end_frame
        );

        let battle_instance_id = source.instance_id as u32;
        for &session_id in &session_ids {
            let unbind = MessageType::GatewayInternalUnbindServiceReq(UnbindServiceReq {
                session_id,
                service_id: SERVICE_ID_BATTLE,
            });
            let request = self.request_gateway(unbind);
            tokio::pin!(request);
            let mut sent = false;
            let response = poll_fn(|cx| {
                if sent {
                    return request.as_mut().poll(cx).map(Some);
                }
                // The first poll enqueues the RPC. A previous member's ACK may
                // have taken long enough for this session to start another Duel.
                let routes = self.battle_sessions.lock().unwrap();
                if !routes.get(&session_id).is_some_and(|route| {
                    route.battle_id == req.battle_id
                        && route.battle_instance_id == battle_instance_id
                }) {
                    return std::task::Poll::Ready(None);
                }
                sent = true;
                request.as_mut().poll(cx).map(Some)
            })
            .await;
            let Some(response) = response else {
                continue;
            };
            match response {
                Ok(MessageType::GatewayInternalUnbindServiceResp(resp)) if resp.code == 0 => {}
                Ok(MessageType::GatewayInternalUnbindServiceResp(resp)) => {
                    warn!(
                        "unbind battle service failed session={} code={} message={}",
                        session_id, resp.code, resp.message
                    );
                }
                Ok(_) => {
                    warn!(
                        "unexpected unbind battle service response session={}",
                        session_id
                    );
                }
                Err(err) => {
                    warn!(
                        "unbind battle service failed session={}: {}",
                        session_id, err
                    );
                }
            }
            self.clear_battle_session_for_run(session_id, req.battle_id, battle_instance_id);
        }
    }

    fn schedule_party_recovery(&self, record: PartyDungeonRecord, session_ids: Vec<u32>) {
        if !self
            .party_recovery_tasks
            .lock()
            .unwrap()
            .insert(record.battle_id)
        {
            return;
        }
        let shared = self.arc_self();
        tokio::spawn(async move {
            shared.run_party_recovery(record, session_ids).await;
        });
    }

    pub(crate) fn party_recovery_pending(&self, battle_id: u32) -> bool {
        self.party_recovery_tasks
            .lock()
            .unwrap()
            .contains(&battle_id)
    }

    async fn run_party_recovery(&self, record: PartyDungeonRecord, session_ids: Vec<u32>) {
        let connected: Vec<_> = record
            .members
            .iter()
            .filter(|member| {
                let status = self.party_dungeon_member_status(record.battle_id, member.session_id);
                // 建房确认前，队长的预选绑定也需要等待启动方移交切换权。
                let attempted = self.party_battle_route_attempts.lock().unwrap()
                    .get(&(record.battle_id, member.session_id))
                    == Some(&record.battle_instance_id);
                status != PartyDungeonMemberStatus::Returned
                    && (session_ids.contains(&member.session_id)
                        || attempted
                        || matches!(
                            status,
                            PartyDungeonMemberStatus::Removing
                                | PartyDungeonMemberStatus::Returning
                        ))
                    && self.session_for_player(member.player_id) == Some(member.session_id)
            })
            .map(|member| member.session_id)
            .collect();
        let _guard = loop {
            if let Some(guard) = self.try_begin_transition(&connected) {
                break guard;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        // Entry rollback may have completed while this task waited for its guard.
        if self.party_dungeon(record.battle_id).is_none() {
            self.party_recovery_tasks
                .lock()
                .unwrap()
                .remove(&record.battle_id);
            return;
        }
        for member in &record.members {
            // A personal return can finish while recovery waits for the guards.
            // Its session may already have entered another battle by now.
            if self.party_dungeon_member_status(record.battle_id, member.session_id)
                == PartyDungeonMemberStatus::Returned
            {
                continue;
            }
            if connected.contains(&member.session_id) {
                self.unbind_party_battle_for_run(
                    member,
                    record.battle_id,
                    record.battle_instance_id,
                    Duration::from_secs(10),
                )
                .await;
            } else {
                self.clear_battle_session_for_run(
                    member.session_id,
                    record.battle_id,
                    record.battle_instance_id,
                );
            }
        }
        self.return_party_dungeon(record.clone(), &connected).await;
        self.clear_player_battles_of(record.battle_id);
        self.active_battles
            .lock()
            .unwrap()
            .remove(&record.battle_id);
        self.clear_party_dungeon(record.battle_id);
        self.party_recovery_tasks
            .lock()
            .unwrap()
            .remove(&record.battle_id);
    }

    // A failed or lost bind response is still an attempted route mutation. Keep
    // the original session's intent until a matching unbind ACK or its disconnect.
    pub(crate) async fn unbind_party_battle(
        &self,
        member: &PartyDungeonMemberReturn,
        timeout: Duration,
    ) {
        while self.session_for_player(member.player_id) == Some(member.session_id) {
            let result = self
                .request_gateway_timeout(
                    MessageType::GatewayInternalUnbindServiceReq(UnbindServiceReq {
                        session_id: member.session_id,
                        service_id: SERVICE_ID_BATTLE,
                    }),
                    timeout,
                )
                .await;
            if matches!(result, Ok(MessageType::GatewayInternalUnbindServiceResp(resp))
                if resp.code == 0 && resp.session_id == member.session_id && resp.service_id == SERVICE_ID_BATTLE)
            {
                break;
            }
            warn!(
                "party battle unbind unconfirmed session={}",
                member.session_id
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        self.clear_battle_session(member.session_id);
    }

    async fn unbind_party_battle_for_run(
        &self,
        member: &PartyDungeonMemberReturn,
        battle_id: u32,
        battle_instance_id: u32,
        timeout: Duration,
    ) {
        let route_is_owned = || match self
            .battle_sessions
            .lock()
            .unwrap()
            .get(&member.session_id)
            .copied()
        {
            Some(state) => {
                state.battle_id == battle_id && state.battle_instance_id == battle_instance_id
            }
            None => {
                self.party_battle_route_attempts
                    .lock()
                    .unwrap()
                    .get(&(battle_id, member.session_id))
                    == Some(&battle_instance_id)
            }
        };
        while self.session_for_player(member.player_id) == Some(member.session_id)
            && route_is_owned()
        {
            let result = self
                .request_gateway_timeout(
                    MessageType::GatewayInternalUnbindServiceReq(UnbindServiceReq {
                        session_id: member.session_id,
                        service_id: SERVICE_ID_BATTLE,
                    }),
                    timeout,
                )
                .await;
            if matches!(result, Ok(MessageType::GatewayInternalUnbindServiceResp(resp))
                if resp.code == 0 && resp.session_id == member.session_id && resp.service_id == SERVICE_ID_BATTLE)
            {
                break;
            }
            warn!(
                "party battle unbind unconfirmed session={}",
                member.session_id
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        self.clear_battle_session_for_run(member.session_id, battle_id, battle_instance_id);
        self.clear_party_battle_route_attempt(battle_id, member.session_id, battle_instance_id);
    }

    pub(crate) async fn return_party_dungeon(
        &self,
        record: PartyDungeonRecord,
        battle_sessions: &[u32],
    ) {
        self.return_party_dungeon_timeout(record, battle_sessions, Duration::from_secs(10), true)
            .await;
    }

    pub(crate) async fn return_party_dungeon_member(
        &self,
        record: PartyDungeonRecord,
        player_id: i64,
        session_id: u32,
    ) {
        let Some(member) = record
            .members
            .iter()
            .find(|member| member.player_id == player_id && member.session_id == session_id)
        else {
            return;
        };
        if self.party_dungeon_member_status(record.battle_id, session_id)
            != PartyDungeonMemberStatus::Returning
        {
            return;
        }
        // The caller owns this original session's transition through the unbind
        // ACK and Town return. Keep the shared run and its frozen roster intact.
        self.unbind_party_battle_for_run(
            member,
            record.battle_id,
            record.battle_instance_id,
            Duration::from_secs(10),
        )
        .await;
        self.clear_player_battle(player_id, record.battle_id);
        self.return_party_dungeon_timeout(record, &[session_id], Duration::from_secs(10), false)
            .await;
    }

    fn handle_battle_server_offline(&self, battle_instance_id: u32) {
        let mut lifecycle = self.battle_service_lifecycle.lock().unwrap();
        lifecycle.record_battle_instance(battle_instance_id, false);
        let party_records: Vec<_> = self
            .party_dungeons
            .lock()
            .unwrap()
            .values()
            .filter(|record| record.battle_instance_id == battle_instance_id)
            .cloned()
            .collect();
        let party_battles: HashSet<_> = party_records
            .iter()
            .map(|record| record.battle_id)
            .collect();
        self.active_battles.lock().unwrap().retain(|id, b| {
            b.battle_instance_id != battle_instance_id || party_battles.contains(id)
        });
        self.player_battles.lock().unwrap().retain(|_, b| {
            b.battle_instance_id != battle_instance_id || party_battles.contains(&b.battle_id)
        });
        let mut affected = Vec::new();
        {
            let mut routes = self.battle_sessions.lock().unwrap();
            let mut by_instance = self.battle_instance_sessions.lock().unwrap();
            if let Some(sessions) = by_instance.get_mut(&battle_instance_id) {
                sessions.retain(|sid| {
                    let Some(state) = routes.get(sid).copied() else {
                        return false;
                    };
                    if state.battle_instance_id != battle_instance_id {
                        return false;
                    }
                    affected.push((*sid, state));
                    // Party recovery owns these routes through the unbind ACK.
                    if party_battles.contains(&state.battle_id) {
                        return true;
                    }
                    routes.remove(sid);
                    false
                });
                if sessions.is_empty() {
                    by_instance.remove(&battle_instance_id);
                }
            }
        }

        for (session_id, state) in affected {
            if !self.is_session_logged_in(session_id) {
                continue;
            }

            let push =
                MessageType::GameBattleServerOfflinePush(protocol::game::BattleServerOfflinePush {
                    battle_id: state.battle_id,
                    battle_instance_id,
                    reason: 1,
                    message: "battle server offline".to_string(),
                });
            self.send_msg(&push, 0, session_id);
        }
        for record in party_records {
            self.active_battles
                .lock()
                .unwrap()
                .remove(&record.battle_id);
            let sessions = record
                .members
                .iter()
                .map(|member| member.session_id)
                .collect();
            self.schedule_party_recovery(record, sessions);
        }
        // Enrollment and sends may resume only after every old record has a recovery owner.
        drop(lifecycle);
    }

    fn handle_town_server_offline(&self, town_instance_id: u32) {
        let mut lifecycle = self.town_service_lifecycle.lock().unwrap();
        lifecycle.epoch = lifecycle
            .epoch
            .checked_add(1)
            .expect("service lifecycle epoch exhausted");
        lifecycle.instances.insert(town_instance_id, false);
        let session_ids: Vec<u32> = self
            .town_instance_sessions
            .lock()
            .unwrap()
            .remove(&town_instance_id)
            .map(|sessions| sessions.into_iter().collect())
            .unwrap_or_default();

        for session_id in session_ids {
            let sessions = self.account_sessions.lock().unwrap();
            let player_id = sessions
                .iter()
                .find(|(_, sid)| **sid == session_id)
                .map(|(player_id, _)| *player_id);
            let removed = {
                let mut towns = self.town_sessions.lock().unwrap();
                if towns
                    .get(&session_id)
                    .is_some_and(|state| state.instance_id == town_instance_id)
                {
                    towns.remove(&session_id)
                } else {
                    None
                }
            };
            if removed.is_none() || player_id.is_none() {
                continue;
            }

            let push =
                MessageType::GameTownServerOfflinePush(protocol::game::TownServerOfflinePush {
                    town_instance_id,
                    reason: 1,
                    message: "town server offline".to_string(),
                });
            self.send_msg(&push, 0, session_id);
        }
    }

    // ── 账号管理 ────────────────────────────────────────────

    /// Permit-aware synchronous bind. Map commit and kick enqueue only; never
    /// awaits on_stop or a kick RPC. Callers must already hold the account permit.
    pub(crate) fn bind_account_commit(&self, session_id: u32, account_id: i64) {
        let old_binding = {
            let mut account_sessions = self.account_sessions.lock().unwrap();
            if let Some(old_session) = account_sessions.get(&account_id).copied()
                && old_session != session_id
            {
                // Direct replacement preserves the account's party slot and captaincy.
                self.clear_party_player_battle_for_session(old_session);
            }
            account_sessions.insert(account_id, session_id)
        };
        let kick_target = match old_binding {
            Some(old) if old != session_id => {
                let still_owner = {
                    let account_sessions = self.account_sessions.lock().unwrap();
                    account_sessions.get(&account_id).copied() == Some(session_id)
                };
                if still_owner { Some(old) } else { None }
            }
            _ => None,
        };
        if let Some(old_session_id) = kick_target {
            warn!(
                "account {} login from session {}, kicking old session {}",
                account_id, session_id, old_session_id
            );
            self.clear_session_runtime_state(old_session_id);

            let push_msg = MessageType::GameAccountKickedPush(protocol::game::AccountKickedPush {
                reason: 1,
                message: "Your account logged in elsewhere.".to_string(),
            });
            self.send_msg(&push_msg, 0, old_session_id);

            let msg = MessageType::GatewayInternalKickSessionReq(KickSessionReq {
                session_id: old_session_id,
            });
            if let Err(err) = self.session.send_control_msg(&msg, 0) {
                warn!("failed to kick old session {}: {}", old_session_id, err);
            }
        }
    }

    /// Test-only bind. Acquires the account permit so fixtures cannot bypass
    /// the production `complete_authenticated_login` entry.
    #[cfg(test)]
    pub async fn bind_account(&self, session_id: u32, account_id: i64) {
        let _permit = self.account_gate.acquire(account_id).await;
        self.bind_account_commit(session_id, account_id);
    }
}

// ═══════════════════════════════════════════════════════════════
// BackendDelegate 实现
// ═══════════════════════════════════════════════════════════════

#[async_trait]
impl BackendDelegate for GameShared {
    fn on_server_online(&self, service_id: u32, instance_id: u32) {
        if service_id == SERVICE_ID_BATTLE {
            let mut lifecycle = self.battle_service_lifecycle.lock().unwrap();
            lifecycle.record_battle_instance(instance_id, true);
        }
        if service_id == SERVICE_ID_TOWN {
            let mut lifecycle = self.town_service_lifecycle.lock().unwrap();
            lifecycle.epoch = lifecycle
                .epoch
                .checked_add(1)
                .expect("service lifecycle epoch exhausted");
            lifecycle.instances.insert(instance_id, true);
        }
    }

    fn on_disconnected(&self) {
        {
            let mut lifecycle = self.battle_service_lifecycle.lock().unwrap();
            lifecycle.epoch = lifecycle
                .epoch
                .checked_add(1)
                .expect("service lifecycle epoch exhausted");
            lifecycle.gateway_disconnected_at = lifecycle.epoch;
            lifecycle.instance_changed_at.clear();
            lifecycle.instances.clear();
        }
        {
            let mut lifecycle = self.town_service_lifecycle.lock().unwrap();
            lifecycle.epoch = lifecycle
                .epoch
                .checked_add(1)
                .expect("service lifecycle epoch exhausted");
            lifecycle.instances.clear();
        }
        self.clear_gateway_session_state();
    }

    fn on_server_offline(&self, service_id: u32, instance_id: u32) {
        match service_id {
            SERVICE_ID_BATTLE => self.handle_battle_server_offline(instance_id),
            SERVICE_ID_TOWN => self.handle_town_server_offline(instance_id),
            _ => {}
        }
    }

    fn on_session_offline(&self, session_id: u32) {
        let mut sessions = self.account_sessions.lock().unwrap();
        let player_id = sessions
            .iter()
            .find_map(|(id, sid)| (*sid == session_id).then_some(*id));
        if let Some(player_id) = player_id {
            self.mark_session_offline_with_sessions(player_id, session_id, &mut sessions);
        }
    }

    fn create_session_delegate(
        &self,
        session_id: u32,
        _session: Arc<BackendSession>,
        identity: ConnectionIdentity,
    ) -> Box<dyn SessionDelegate> {
        Box::new(PlayerSessionDelegate::new(
            session_id,
            self.arc_self(),
            identity,
        ))
    }

    async fn on_server_request(
        &self,
        _source: ServerSource,
        msg: MessageType,
    ) -> anyhow::Result<MessageType> {
        warn!("unhandled server request");
        drop(msg);
        Err(anyhow::anyhow!("no handler"))
    }

    async fn on_server_push(&self, source: ServerSource, msg: MessageType) -> anyhow::Result<()> {
        match msg {
            MessageType::BattleInternalBattleResultReq(req) => {
                if source.service_id != SERVICE_ID_BATTLE {
                    warn!(
                        "rejected battle result battle_id={} from non-battle source={}",
                        req.battle_id, source
                    );
                    return Ok(());
                }
                self.handle_battle_result(source, req).await
            }
            other => {
                debug!("unhandled server push");
                drop(other);
            }
        }
        Ok(())
    }

    async fn on_shutdown(&self) {
        info!("game server global shutdown cleanup");
        self.clear_all_runtime_state();
    }
}

#[cfg(test)]
mod tests {
    use backend_framework::service_id::SERVICE_ID_GAME;
    use sqlx::postgres::PgPoolOptions;

    use super::*;

    fn test_shared() -> Arc<GameShared> {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://test:test@127.0.0.1/test")
            .unwrap();
        GameShared::new(
            pool,
            Arc::new(crate::tables::tests::sample_tables()),
            BackendSession::new(SERVICE_ID_GAME, 1),
        )
    }

    fn battle(battle_id: u32, instance: u32, character_id: i64) -> ActivePlayerBattle {
        ActivePlayerBattle {
            battle_id,
            battle_instance_id: instance,
            room_id: 30002,
            character_id,
            class_ids: vec![2, 4],
        }
    }

    #[tokio::test]
    async fn player_battle_survives_session_disconnect() {
        let shared = test_shared();
        shared.bind_player_battle(100, battle(5, 1, 11));
        shared.bind_battle_session(7, 5, 1);

        // 客户端关闭：session 运行时状态被清理，但战斗记录必须保留以便重连。
        shared.clear_session_runtime_state(7);

        assert!(!shared.session_in_battle(7));
        assert_eq!(shared.active_battle_for_player(100), Some(battle(5, 1, 11)));
    }

    #[tokio::test]
    async fn battle_result_clears_player_records_even_when_offline() {
        let shared = test_shared();
        shared.bind_player_battle(100, battle(5, 1, 11));
        shared.bind_player_battle(200, battle(5, 1, 22));
        shared.bind_player_battle(300, battle(6, 1, 33));

        let mut cleared = shared.clear_player_battles_of(5);
        cleared.sort();

        assert_eq!(cleared, vec![100, 200]);
        assert_eq!(shared.active_battle_for_player(100), None);
        assert_eq!(shared.active_battle_for_player(200), None);
        assert_eq!(shared.active_battle_for_player(300), Some(battle(6, 1, 33)));
    }

    #[tokio::test]
    async fn stale_clear_does_not_drop_a_newer_battle() {
        let shared = test_shared();
        shared.bind_player_battle(100, battle(8, 1, 11));

        shared.clear_player_battle(100, 5);
        assert_eq!(shared.active_battle_for_player(100), Some(battle(8, 1, 11)));

        shared.clear_player_battle(100, 8);
        assert_eq!(shared.active_battle_for_player(100), None);
    }

    #[tokio::test]
    async fn same_instance_rebind_racing_old_cleanup_keeps_reverse_route() {
        let shared = test_shared();
        let (done, completed) = std::sync::mpsc::channel();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        for cleaner in [false, true] {
            let shared = shared.clone();
            let barrier = barrier.clone();
            let done = done.clone();
            std::thread::spawn(move || {
                for sid in 1..=64 {
                    if !cleaner {
                        shared.bind_battle_session(sid, 71, 4);
                    }
                    barrier.wait();
                    if cleaner {
                        shared.clear_battle_session_for_run(sid, 71, 4);
                    } else {
                        shared.bind_battle_session(sid, 72, 4);
                    }
                }
                done.send(()).unwrap();
            });
        }
        for _ in 0..2 {
            completed
                .recv_timeout(Duration::from_secs(2))
                .expect("route update stalled");
        }
        for sid in 1..=64 {
            assert!(shared.session_battle_matches(sid, 72, 4));
        }
        assert_eq!(
            shared.battle_instance_sessions.lock().unwrap()[&4],
            (1..=64).collect::<HashSet<_>>()
        );
        shared.handle_battle_server_offline(4);
        assert!(shared.battle_sessions.lock().unwrap().is_empty());
        assert!(shared.battle_instance_sessions.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn offline_old_instance_ignores_stale_reverse_entry_after_rebind() {
        let shared = test_shared();
        shared.bind_battle_session(7, 71, 4);
        shared.bind_battle_session(8, 71, 4);
        shared.bind_battle_session(7, 72, 5);
        {
            let mut by_instance = shared.battle_instance_sessions.lock().unwrap();
            assert_eq!(by_instance[&4], HashSet::from([8]));
            // Simulate a stale candidate from the old instance's reverse index.
            by_instance.get_mut(&4).unwrap().insert(7);
        }
        shared.account_sessions.lock().unwrap().insert(100, 7);
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        shared.session.set_gateway_tx(sender);
        shared.handle_battle_server_offline(4);
        shared.clear_battle_session_for_run(7, 71, 4);
        assert!(receiver.try_recv().is_err());
        assert!(!shared.session_in_battle(8));
        assert!(shared.session_battle_matches(7, 72, 5));
        assert_eq!(
            *shared.battle_instance_sessions.lock().unwrap(),
            HashMap::from([(5, HashSet::from([7]))])
        );
        shared.clear_battle_session(7);
        assert!(shared.battle_instance_sessions.lock().unwrap().is_empty());
    }

    async fn exercise_duel_result_unbind(replace_routes: bool) {
        use backend_framework::codec::{BackendFrame, try_extract_frame};
        use backend_framework::wire::BACKEND_CMD_CONTROL;
        use bytes::BytesMut;
        use protocol::message_map::{decode_message, encode_message};

        let shared = test_shared();
        shared.register_battle(71, BattleRecord {
            battle_instance_id: 4,
            player_ids: vec![100, 200],
        });
        for sid in [7, 8] {
            shared.bind_battle_session(sid, 71, 4);
        }
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        shared.session.set_gateway_tx(sender);
        let handling = shared.handle_battle_result(
            ServerSource::new(SERVICE_ID_BATTLE, 4),
            result(71, &[100, 200]),
        );
        tokio::pin!(handling);
        let mut unbound = HashSet::new();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let data = tokio::select! {
                    data = receiver.recv() => data.unwrap(),
                    _ = &mut handling => break,
                };
                let frame = try_extract_frame(&mut BytesMut::from(data.as_ref()))
                    .unwrap()
                    .unwrap();
                let MessageType::GatewayInternalUnbindServiceReq(req) =
                    decode_message(frame.msg_id as u32, &frame.payload).unwrap()
                else {
                    panic!("expected a Battle unbind");
                };
                assert_eq!(req.service_id, SERVICE_ID_BATTLE);
                assert!([7, 8].contains(&req.session_id));
                assert!(unbound.insert(req.session_id));
                assert!(!shared.active_battles.lock().unwrap().contains_key(&71));
                if replace_routes {
                    assert_eq!(unbound.len(), 1, "old result unbound a replacement route");
                    // HashMap iteration order is unspecified. Replace both while
                    // the first request is outstanding, before delivering its ACK.
                    for sid in [7, 8] {
                        shared.bind_battle_session(sid, 72, 5);
                    }
                }
                let ack = MessageType::GatewayInternalUnbindServiceResp(
                    protocol::gateway_internal::UnbindServiceResp {
                        session_id: req.session_id,
                        service_id: SERVICE_ID_BATTLE,
                        ..Default::default()
                    },
                );
                let (id, payload) = encode_message(&ack).unwrap();
                shared.session.handle_control_frame(BackendFrame {
                    cmd: BACKEND_CMD_CONTROL,
                    msg_id: id as u16,
                    serial: -frame.serial,
                    session_id: 0,
                    payload: payload.into(),
                });
            }
        })
        .await
        .expect("Duel result unbind did not complete");
        assert!(receiver.try_recv().is_err());
        assert_eq!(unbound.len(), if replace_routes { 1 } else { 2 });
        let expected = if replace_routes {
            HashMap::from([(5, HashSet::from([7, 8]))])
        } else {
            HashMap::new()
        };
        assert_eq!(*shared.battle_instance_sessions.lock().unwrap(), expected);
        for sid in [7, 8] {
            if replace_routes {
                assert!(shared.session_battle_matches(sid, 72, 5));
            } else {
                assert!(!shared.session_in_battle(sid));
            }
        }
    }

    #[tokio::test]
    async fn duel_result_late_unbind_ack_preserves_both_replacement_routes() {
        exercise_duel_result_unbind(true).await;
    }

    #[tokio::test]
    async fn duel_result_unbinds_and_clears_both_original_routes() {
        exercise_duel_result_unbind(false).await;
    }

    fn result(battle_id: u32, players: &[i64]) -> BattleResultReq {
        BattleResultReq {
            battle_id,
            players: players
                .iter()
                .map(|pid| protocol::types::BattlePlayerResult {
                    player_id: *pid,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn register_duel(shared: &GameShared) {
        shared.register_battle(
            5,
            BattleRecord {
                battle_instance_id: 1,
                player_ids: vec![100, 200],
            },
        );
    }

    #[tokio::test]
    async fn gateway_disconnect_preserves_battles_and_accepts_late_result_once() {
        let shared = test_shared();
        register_duel(&shared);
        shared.bind_player_battle(100, battle(5, 1, 11));
        shared.bind_player_battle(200, battle(5, 1, 22));
        shared
            .account_sessions
            .lock()
            .unwrap()
            .extend([(100, 7), (200, 8)]);
        shared.bind_battle_session(7, 5, 1);
        shared.bind_battle_session(8, 5, 1);
        shared.bind_town_session(9, 2);
        shared.set_selected_character_for_session(7, Default::default());
        shared.add_pending_duel(PendingDuel {
            challenger_session: 9,
            challenger_player_id: 300,
            target_session: 10,
            target_player_id: 400,
            created_at: Instant::now(),
        });
        let guard = shared.try_begin_transition(&[7, 8]).unwrap();

        shared.on_disconnected();

        assert!(shared.account_sessions.lock().unwrap().is_empty());
        assert!(shared.battle_sessions.lock().unwrap().is_empty());
        assert!(shared.battle_instance_sessions.lock().unwrap().is_empty());
        assert!(shared.town_sessions.lock().unwrap().is_empty());
        assert!(shared.town_instance_sessions.lock().unwrap().is_empty());
        assert!(shared.pending_duels.lock().unwrap().is_empty());
        assert!(shared.selected_characters.lock().unwrap().is_empty());
        assert!(shared.session_transitions.lock().unwrap().is_empty());
        assert_eq!(shared.active_battle_for_player(100), Some(battle(5, 1, 11)));
        assert_eq!(shared.active_battle_for_player(200), Some(battle(5, 1, 22)));
        let source = ServerSource::new(SERVICE_ID_BATTLE, 1);
        assert!(
            shared
                .accept_battle_result(source, &result(5, &[100, 200]))
                .is_ok()
        );
        drop(guard);

        // 没有在线会话时也必须结算并删掉记录；重复结果不能清除后来开始的战斗。
        shared
            .on_server_push(
                source,
                MessageType::BattleInternalBattleResultReq(result(5, &[100, 200])),
            )
            .await
            .unwrap();
        assert!(shared.active_battles.lock().unwrap().is_empty());
        assert!(shared.player_battles.lock().unwrap().is_empty());
        assert!(
            shared
                .accept_battle_result(source, &result(5, &[100, 200]))
                .is_err()
        );
        shared.bind_player_battle(100, battle(6, 1, 11));
        shared
            .handle_battle_result(source, result(5, &[100, 200]))
            .await;
        assert_eq!(shared.active_battle_for_player(100), Some(battle(6, 1, 11)));
    }

    #[tokio::test]
    async fn shutdown_clears_preserved_battle_records() {
        let shared = test_shared();
        register_duel(&shared);
        shared.bind_player_battle(100, battle(5, 1, 11));

        shared.on_shutdown().await;

        assert!(shared.active_battles.lock().unwrap().is_empty());
        assert!(shared.player_battles.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn battle_result_requires_matching_instance_and_participants() {
        let shared = test_shared();
        register_duel(&shared);
        let from_owner = ServerSource::new(SERVICE_ID_BATTLE, 1);

        assert!(
            shared
                .accept_battle_result(from_owner, &result(5, &[200, 100]))
                .is_ok()
        );
        assert!(
            shared
                .accept_battle_result(from_owner, &result(6, &[100, 200]))
                .is_err()
        );
        assert!(
            shared
                .accept_battle_result(
                    ServerSource::new(SERVICE_ID_BATTLE, 2),
                    &result(5, &[100, 200])
                )
                .is_err()
        );
        assert!(
            shared
                .accept_battle_result(from_owner, &result(5, &[100, 300]))
                .is_err()
        );
        assert!(
            shared
                .accept_battle_result(from_owner, &result(5, &[100]))
                .is_err()
        );
    }

    #[tokio::test]
    async fn rejected_battle_result_keeps_player_records() {
        let shared = test_shared();
        register_duel(&shared);
        shared.bind_player_battle(100, battle(5, 1, 11));

        shared
            .handle_battle_result(
                ServerSource::new(SERVICE_ID_BATTLE, 2),
                result(5, &[100, 200]),
            )
            .await;
        assert_eq!(shared.active_battle_for_player(100), Some(battle(5, 1, 11)));

        shared
            .on_server_push(
                ServerSource::new(SERVICE_ID_TOWN, 1),
                MessageType::BattleInternalBattleResultReq(result(5, &[100, 200])),
            )
            .await
            .unwrap();
        assert_eq!(shared.active_battle_for_player(100), Some(battle(5, 1, 11)));
    }

    #[tokio::test]
    async fn unregister_battle_rolls_back_player_records() {
        let shared = test_shared();
        register_duel(&shared);
        shared.bind_player_battle(100, battle(5, 1, 11));
        shared.bind_player_battle(200, battle(5, 1, 22));

        shared.unregister_battle(5);

        assert_eq!(shared.active_battle_for_player(100), None);
        assert_eq!(shared.active_battle_for_player(200), None);
        assert!(
            shared
                .accept_battle_result(
                    ServerSource::new(SERVICE_ID_BATTLE, 1),
                    &result(5, &[100, 200])
                )
                .is_err()
        );
    }

    #[tokio::test]
    async fn expired_duel_invites_are_removed() {
        let shared = test_shared();
        let now = Instant::now();
        shared.add_pending_duel(PendingDuel {
            challenger_session: 1,
            challenger_player_id: 100,
            target_session: 2,
            target_player_id: 200,
            created_at: now,
        });

        assert!(shared.take_expired_duels(now).is_empty());
        let expired = shared.take_expired_duels(now + DUEL_INVITE_TTL);
        assert_eq!(expired.len(), 1);
        assert!(!shared.has_pending_duel_from(1));
    }

    #[tokio::test]
    async fn transition_guard_is_exclusive_and_released_on_drop() {
        let shared = test_shared();
        let guard = shared.try_begin_transition(&[1, 2]).unwrap();
        assert!(shared.try_begin_transition(&[2]).is_none());
        assert!(shared.try_begin_transition(&[3]).is_some());
        drop(guard);
        assert!(shared.try_begin_transition(&[1, 2]).is_some());
    }

    fn party_member(player_id: i64) -> PartyMember {
        PartyMember {
            player_id,
            character_id: player_id + 1000,
            name: format!("player-{player_id}"),
            class_id: 1,
            profession_id: 1,
            level: 10,
            online: true,
        }
    }

    fn add_two_player_party(shared: &GameShared) {
        let now = Instant::now();
        let mut authority = shared.party_authority.lock().unwrap();
        let party = authority.create("Party".into(), party_member(100)).unwrap();
        authority.invite(100, 200, now).unwrap();
        authority
            .respond(200, 100, party.party_id, true, party_member(200), now)
            .unwrap();
    }

    #[tokio::test]
    async fn party_presence_commit_rejects_stale_session_or_town_snapshot() {
        let shared = test_shared();
        shared.account_sessions.lock().unwrap().insert(100, 7);
        shared.bind_town_session(7, 3);
        let presence = PartyPresence {
            participants: vec![(100, 7)],
            town_instance_id: 3,
        };
        shared.account_sessions.lock().unwrap().insert(100, 8);
        assert_eq!(
            shared.create_party("A".into(), party_member(100), &presence),
            Err(PartyError::InactiveSession)
        );
        shared.account_sessions.lock().unwrap().insert(100, 7);
        shared.clear_town_session(7);
        assert_eq!(
            shared.create_party("A".into(), party_member(100), &presence),
            Err(PartyError::NotInTown)
        );
    }

    #[tokio::test]
    async fn client_disconnect_preserves_ordered_offline_slot_and_hands_off_captain() {
        let shared = test_shared();
        add_two_player_party(&shared);
        shared
            .account_sessions
            .lock()
            .unwrap()
            .extend([(100, 7), (200, 8)]);

        shared.on_session_offline(7);

        let retained = shared.party_for_player(100).unwrap();
        assert_eq!(retained.leader_player_id, 200);
        assert_eq!(
            retained
                .members
                .iter()
                .map(|member| member.player_id)
                .collect::<Vec<_>>(),
            vec![100, 200]
        );
        assert_eq!(retained.member_info()[0].slot, 0);
        assert!(!retained.member_info()[0].online);
        let remaining = shared.party_for_player(200).unwrap();
        assert_eq!(remaining.leader_player_id, 200);
        assert_eq!(remaining.members.len(), 2);
        assert_eq!(shared.session_for_player(100), None);
    }

    #[tokio::test]
    async fn party_dungeon_disconnect_clears_only_that_members_rejoin_index() {
        let shared = test_shared();
        add_two_player_party(&shared);
        let party = shared.party_for_player(100).unwrap();
        shared.set_party_dungeon(party.party_id, 100, true).unwrap();
        shared
            .account_sessions
            .lock()
            .unwrap()
            .extend([(100, 7), (200, 8)]);
        shared.register_battle(
            71,
            BattleRecord {
                battle_instance_id: 4,
                player_ids: vec![100, 200],
            },
        );
        shared.bind_player_battle(100, battle(71, 4, 1100));
        shared.bind_player_battle(200, battle(71, 4, 1200));
        shared
            .register_party_dungeon(PartyDungeonRecord {
                party_id: party.party_id,
                battle_id: 71,
                battle_instance_id: 4,
                copy_id: 17,
                room_id: 20017,
                party_dungeon_id: 902,
                members: vec![
                    PartyDungeonMemberReturn {
                        player_id: 100,
                        session_id: 7,
                        town_instance_id: 3,
                        enter_id: 5,
                        return_enter_id: 6,
                        scene: Default::default(),
                        movement: Default::default(),
                    },
                    PartyDungeonMemberReturn {
                        player_id: 200,
                        session_id: 8,
                        town_instance_id: 3,
                        enter_id: 9,
                        return_enter_id: 10,
                        scene: Default::default(),
                        movement: Default::default(),
                    },
                ],
            })
            .unwrap();
        shared.on_session_offline(7);
        assert_eq!(shared.active_battle_for_player(100), None);
        assert_eq!(
            shared.active_battle_for_player(200),
            Some(battle(71, 4, 1200))
        );
        let retained = shared.party_for_player(100).unwrap();
        assert_eq!(retained.leader_player_id, 200);
        assert_eq!(retained.members.len(), 2);
        assert!(!retained.members[0].online);
        let retained = shared.party_for_player(200).unwrap();
        assert_eq!(retained.leader_player_id, 200);
        assert!(shared.party_dungeon(71).is_some());

        shared.account_sessions.lock().unwrap().insert(200, 9);
        shared.bind_player_battle(200, battle(88, 9, 1888));
        shared.clear_session_runtime_state(8);
        assert_eq!(
            shared.active_battle_for_player(200),
            Some(battle(88, 9, 1888))
        );
    }

    #[tokio::test]
    async fn duel_disconnect_keeps_rejoin_index_and_stale_old_session_cannot_clear_replacement() {
        let shared = test_shared();
        shared.account_sessions.lock().unwrap().insert(100, 9);
        shared.bind_player_battle(100, battle(90, 2, 1900));
        shared.clear_session_runtime_state(7);
        assert_eq!(
            shared.active_battle_for_player(100),
            Some(battle(90, 2, 1900))
        );
        shared.on_session_offline(7);
        assert_eq!(
            shared.active_battle_for_player(100),
            Some(battle(90, 2, 1900))
        );
    }

    #[tokio::test]
    async fn old_session_cleanup_preserves_replacement_party_battle_index() {
        let shared = test_shared();
        add_two_player_party(&shared);
        let party = shared.party_for_player(100).unwrap();
        shared.set_party_dungeon(party.party_id, 100, true).unwrap();
        shared
            .account_sessions
            .lock()
            .unwrap()
            .extend([(100, 9), (200, 8)]);
        shared.bind_player_battle(100, battle(71, 4, 1100));
        shared
            .register_party_dungeon(PartyDungeonRecord {
                party_id: party.party_id,
                battle_id: 71,
                battle_instance_id: 4,
                copy_id: 17,
                room_id: 20017,
                party_dungeon_id: 902,
                members: vec![PartyDungeonMemberReturn {
                    player_id: 100,
                    session_id: 7,
                    town_instance_id: 3,
                    enter_id: 5,
                    return_enter_id: 6,
                    scene: Default::default(),
                    movement: Default::default(),
                }],
            })
            .unwrap();
        shared.clear_session_runtime_state(7);
        assert_eq!(shared.active_battle_for_player(100), None);
        shared.bind_player_battle(100, battle(88, 9, 1888));
        shared.clear_session_runtime_state(7);
        assert_eq!(
            shared.active_battle_for_player(100),
            Some(battle(88, 9, 1888))
        );
    }

    #[tokio::test]
    async fn town_instance_loss_keeps_party_membership_for_online_sessions() {
        let shared = test_shared();
        add_two_player_party(&shared);
        shared
            .account_sessions
            .lock()
            .unwrap()
            .extend([(100, 7), (200, 8)]);
        shared.bind_town_session(7, 3);
        shared.bind_town_session(8, 3);

        shared.handle_town_server_offline(3);

        let party = shared.party_for_player(100).unwrap();
        assert_eq!(party.members.len(), 2);
        assert_eq!(shared.party_for_player(200), Some(party));
        assert_eq!(shared.town_instance_for_session(7), None);
        assert_eq!(shared.town_instance_for_session(8), None);
    }

    #[tokio::test]
    async fn party_dungeon_result_requires_exact_metadata_and_has_one_claim() {
        let shared = test_shared();
        register_duel(&shared);
        shared.active_battles.lock().unwrap().insert(
            5,
            BattleRecord {
                battle_instance_id: 1,
                player_ids: vec![100, 200],
            },
        );
        shared.party_dungeons.lock().unwrap().insert(
            5,
            PartyDungeonRecord {
                party_id: 9,
                battle_id: 5,
                battle_instance_id: 1,
                copy_id: 17,
                room_id: 20017,
                party_dungeon_id: 99,
                members: vec![
                    PartyDungeonMemberReturn {
                        player_id: 100,
                        session_id: 7,
                        town_instance_id: 3,
                        enter_id: 1,
                        return_enter_id: 2,
                        scene: protocol::types::SceneInfo::default(),
                        movement: protocol::types::TownMovement::default(),
                    },
                    PartyDungeonMemberReturn {
                        player_id: 200,
                        session_id: 8,
                        town_instance_id: 3,
                        enter_id: 1,
                        return_enter_id: 2,
                        scene: protocol::types::SceneInfo::default(),
                        movement: protocol::types::TownMovement::default(),
                    },
                ],
            },
        );
        let mut result = result(5, &[200, 100]);
        result.mode = protocol::battle_internal::BattleMode::PartyDungeon as i32;
        result.pve_result = protocol::battle_internal::PveResult::Victory as i32;
        result.copy_id = 17;
        result.party_dungeon_id = 99;
        assert!(
            shared
                .accept_battle_result(ServerSource::new(SERVICE_ID_BATTLE, 1), &result)
                .is_ok()
        );
        result.copy_id = 18;
        assert!(
            shared
                .accept_battle_result(ServerSource::new(SERVICE_ID_BATTLE, 1), &result)
                .is_err()
        );
        assert_eq!(shared.take_party_dungeon(5).unwrap().party_dungeon_id, 99);
        assert!(shared.take_party_dungeon(5).is_none());
    }

    async fn exercise_party_return_dispatch(offline: bool) {
        use backend_framework::codec::{BackendFrame, encode_frame, try_extract_frame};
        use backend_framework::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};
        use bytes::BytesMut;
        use protocol::message_map::{decode_message, encode_message};

        fn push_result(session: &BackendSession, req: BattleResultReq) {
            let (id, payload) =
                encode_message(&MessageType::BattleInternalBattleResultReq(req)).unwrap();
            let forward: MessageType = protocol::gateway_internal::ForwardToServerReq {
                target_service_id: SERVICE_ID_GAME,
                target_instance_id: 1,
                source_service_id: SERVICE_ID_BATTLE,
                source_instance_id: 4,
                payload: encode_frame(BACKEND_CMD_BUSINESS, id as u16, 0, 0, &payload).to_vec(),
            }
            .into();
            let (id, payload) = encode_message(&forward).unwrap();
            session.handle_control_frame(BackendFrame {
                cmd: BACKEND_CMD_CONTROL,
                msg_id: id as u16,
                serial: 0,
                session_id: 0,
                payload: payload.into(),
            });
        }

        let shared = test_shared();
        add_two_player_party(&shared);
        let party = shared.party_for_player(100).unwrap();
        shared.set_party_dungeon(party.party_id, 100, true).unwrap();
        let scene = protocol::types::SceneInfo {
            map_id: 1001,
            ..Default::default()
        };
        let members: Vec<_> = [(100, 7), (200, 8)]
            .into_iter()
            .map(|(player_id, session_id)| {
                shared
                    .account_sessions
                    .lock()
                    .unwrap()
                    .insert(player_id, session_id);
                shared.set_selected_character_for_session(session_id, Default::default());
                shared.bind_battle_session(session_id, 71, 4);
                shared.bind_player_battle(player_id, battle(71, 4, player_id + 1000));
                PartyDungeonMemberReturn {
                    player_id,
                    session_id,
                    town_instance_id: 3,
                    enter_id: 2,
                    return_enter_id: 3,
                    scene: scene.clone(),
                    movement: Default::default(),
                }
            })
            .collect();
        shared.register_battle(
            71,
            BattleRecord {
                battle_instance_id: 4,
                player_ids: vec![100, 200],
            },
        );
        shared
            .register_party_dungeon(PartyDungeonRecord {
                party_id: party.party_id,
                battle_id: 71,
                battle_instance_id: 4,
                copy_id: 17,
                room_id: 20017,
                party_dungeon_id: 902,
                members,
            })
            .unwrap();
        let mut result = result(71, &[100, 200]);
        result.mode = protocol::battle_internal::BattleMode::PartyDungeon as i32;
        result.pve_result = protocol::battle_internal::PveResult::Victory as i32;
        result.copy_id = 17;
        result.party_dungeon_id = 902;
        let duplicate = result.clone();
        let source = ServerSource::new(SERVICE_ID_BATTLE, 4);
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        shared.session.set_gateway_tx(sender);
        shared.session.set_delegate(shared.clone());
        let shutdown = tokio_util::sync::CancellationToken::new();
        let dispatcher = shared.session.start_server_dispatcher(shutdown.clone());
        if offline {
            shared.handle_battle_server_offline(4);
            // Repeated offline notices must share the original recovery task.
            shared.handle_battle_server_offline(4);
        } else {
            push_result(&shared.session, result);
        }
        let running = shared.clone();
        let mut task = tokio::spawn(async move {
            while running.party_dungeon(71).is_some() {
                tokio::task::yield_now().await;
            }
        });
        let mut unbinds = HashMap::new();
        let mut entered = HashSet::new();
        let mut pushes = HashSet::new();
        let mut replayed = false;
        let mut second_result_accepted = false;
        let mut town_failed = false;
        let mut town_binds = HashSet::new();
        let mut town_latest: HashMap<u32, u64> = [(7, 2), (8, 2)].into_iter().collect();
        let mut town_accepted: HashMap<u32, u64> = [(7, 2), (8, 2)].into_iter().collect();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let data = tokio::select! {
                    biased;
                    data = receiver.recv() => data.unwrap(),
                    result = &mut task => { result.unwrap(); break; }
                };
                let frame = try_extract_frame(&mut BytesMut::from(data.as_ref()))
                    .unwrap()
                    .unwrap();
                let message = decode_message(frame.msg_id as u32, &frame.payload).unwrap();
                let (serial, response, forwarded): (_, MessageType, _) = match message {
                    MessageType::GatewayInternalUnbindServiceReq(req) => {
                        assert_eq!(req.service_id, SERVICE_ID_BATTLE);
                        assert!(shared.session_in_battle(req.session_id));
                        assert!(shared.active_battle_for_player(100).is_some());
                        assert!(shared.inspect_party(party.party_id).unwrap().in_dungeon);
                        assert!(shared.try_begin_transition(&[7, 8]).is_none());
                        if !replayed {
                            shared.handle_battle_server_offline(4);
                            assert!(shared.session_in_battle(7));
                            assert!(shared.session_in_battle(8));
                            assert!(shared.party_dungeon(71).is_some());
                            shared.handle_battle_result(source, duplicate.clone()).await;
                            assert_eq!(shared.party_recovery_tasks.lock().unwrap().len(), 1);
                            replayed = true;
                        }
                        let attempts = unbinds.entry(req.session_id).or_insert(0);
                        *attempts += 1;
                        (
                            frame.serial,
                            protocol::gateway_internal::UnbindServiceResp {
                                session_id: req.session_id,
                                service_id: if *attempts == 1 {
                                    SERVICE_ID_TOWN
                                } else {
                                    SERVICE_ID_BATTLE
                                },
                                code: if *attempts == 2 { 503 } else { 0 },
                                message: String::new(),
                            }
                            .into(),
                            false,
                        )
                    }
                    MessageType::GatewayInternalForwardToServerReq(forward) => {
                        assert_eq!(
                            (forward.target_service_id, forward.target_instance_id),
                            (SERVICE_ID_TOWN, 3)
                        );
                        assert_eq!(unbinds.len(), 2);
                        assert!(unbinds.values().all(|attempts| *attempts == 3));
                        let inner =
                            try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
                                .unwrap()
                                .unwrap();
                        let response = match decode_message(inner.msg_id as u32, &inner.payload)
                            .unwrap()
                        {
                            MessageType::TownInternalTownScenePlayersReq(req) => {
                                let present = entered.contains(&req.session_id);
                                protocol::town_internal::TownScenePlayersResp {
                                    code: 0,
                                    scene: Some(scene.clone()),
                                    player_ids: vec![req.player_id],
                                    enter_ids: vec![*town_latest.get(&req.session_id).unwrap()],
                                    accepted_enter_ids: vec![if present {
                                        *town_accepted.get(&req.session_id).unwrap()
                                    } else {
                                        0
                                    }],
                                    ..Default::default()
                                }
                                .into()
                            }
                            MessageType::TownInternalTownEnterSceneReq(req) => {
                                let latest = town_latest.entry(req.session_id).or_insert(0);
                                assert!(
                                    req.enter_id > *latest,
                                    "Town must reject stale return IDs"
                                );
                                *latest = req.enter_id;
                                town_accepted.insert(req.session_id, req.enter_id);
                                if !town_failed {
                                    town_failed = true;
                                    assert!(
                                        shared.inspect_party(party.party_id).unwrap().in_dungeon
                                    );
                                    assert!(shared.try_begin_transition(&[7, 8]).is_none());
                                    shared.register_battle(
                                        72,
                                        BattleRecord {
                                            battle_instance_id: 4,
                                            player_ids: vec![300, 400],
                                        },
                                    );
                                    push_result(
                                        &shared.session,
                                        super::tests::result(72, &[300, 400]),
                                    );
                                    // The first return RPC is deliberately unanswered here.
                                    // Only the sole server dispatcher can claim this second result.
                                    tokio::time::timeout(Duration::from_millis(250), async {
                                        while shared
                                            .active_battles
                                            .lock()
                                            .unwrap()
                                            .contains_key(&72)
                                        {
                                            tokio::task::yield_now().await;
                                        }
                                    })
                                    .await
                                    .expect("Town recovery must not block other battle results");
                                    second_result_accepted = true;
                                    let response: MessageType =
                                        protocol::town_internal::TownEnterSceneResp {
                                            code: 503,
                                            enter_id: req.enter_id,
                                            ..Default::default()
                                        }
                                        .into();
                                    let (id, payload) = encode_message(&response).unwrap();
                                    let forward: MessageType =
                                        protocol::gateway_internal::ForwardToServerReq {
                                            target_service_id: SERVICE_ID_GAME,
                                            target_instance_id: 1,
                                            source_service_id: SERVICE_ID_TOWN,
                                            source_instance_id: 3,
                                            payload: encode_frame(
                                                BACKEND_CMD_BUSINESS,
                                                id as u16,
                                                -inner.serial,
                                                0,
                                                &payload,
                                            )
                                            .to_vec(),
                                        }
                                        .into();
                                    let (id, payload) = encode_message(&forward).unwrap();
                                    shared.session.handle_control_frame(BackendFrame {
                                        cmd: BACKEND_CMD_CONTROL,
                                        msg_id: id as u16,
                                        serial: 0,
                                        session_id: 0,
                                        payload: payload.into(),
                                    });
                                    continue;
                                }
                                assert!(entered.insert(req.session_id));
                                protocol::town_internal::TownEnterSceneResp {
                                    code: 0,
                                    scene: Some(scene.clone()),
                                    town_instance_id: 3,
                                    enter_id: req.enter_id,
                                    ..Default::default()
                                }
                                .into()
                            }
                            _ => panic!("unexpected Town RPC"),
                        };
                        (inner.serial, response, true)
                    }
                    MessageType::GatewayInternalBindServiceReq(req) => {
                        assert_eq!(req.service_id, SERVICE_ID_TOWN);
                        town_binds.insert(req.session_id);
                        (
                            frame.serial,
                            protocol::gateway_internal::BindServiceResp {
                                session_id: req.session_id,
                                service_id: SERVICE_ID_TOWN,
                                instance_id: 3,
                                code: 0,
                                message: String::new(),
                            }
                            .into(),
                            false,
                        )
                    }
                    MessageType::GamePartyStatePush(push) => {
                        if !push.in_dungeon {
                            assert_eq!(town_binds.len(), 2);
                        }
                        continue;
                    }
                    MessageType::GameBattleServerOfflinePush(_) => continue,
                    MessageType::GamePartyDungeonReturnPush(_) => {
                        let push =
                            match decode_message(frame.msg_id as u32, &frame.payload).unwrap() {
                                MessageType::GamePartyDungeonReturnPush(push) => push,
                                _ => unreachable!(),
                            };
                        assert_eq!(
                            push.enter_id,
                            *town_accepted.get(&frame.session_id).unwrap()
                        );
                        assert!(pushes.insert(frame.session_id));
                        continue;
                    }
                    _ => panic!("unexpected result recovery message"),
                };
                let (id, payload) = encode_message(&response).unwrap();
                let response = if forwarded {
                    let forward: MessageType = protocol::gateway_internal::ForwardToServerReq {
                        target_service_id: SERVICE_ID_GAME,
                        target_instance_id: 1,
                        source_service_id: SERVICE_ID_TOWN,
                        source_instance_id: 3,
                        payload: encode_frame(
                            BACKEND_CMD_BUSINESS,
                            id as u16,
                            -serial,
                            0,
                            &payload,
                        )
                        .to_vec(),
                    }
                    .into();
                    let (id, payload) = encode_message(&forward).unwrap();
                    BackendFrame {
                        cmd: BACKEND_CMD_CONTROL,
                        msg_id: id as u16,
                        serial: 0,
                        session_id: 0,
                        payload: payload.into(),
                    }
                } else {
                    BackendFrame {
                        cmd: BACKEND_CMD_CONTROL,
                        msg_id: id as u16,
                        serial: -serial,
                        session_id: 0,
                        payload: payload.into(),
                    }
                };
                shared.session.handle_control_frame(response);
            }
        })
        .await
        .unwrap();
        shutdown.cancel();
        dispatcher.await.unwrap();
        assert!(second_result_accepted);
        assert!(shared.party_recovery_tasks.lock().unwrap().is_empty());
        assert_eq!(pushes.len(), 2);
        assert_eq!(entered.len(), 2);
        assert!(shared.active_battle_for_player(100).is_none());
        assert!(!shared.inspect_party(party.party_id).unwrap().in_dungeon);
        assert_eq!(
            shared.inspect_party(party.party_id).unwrap().members.len(),
            2
        );
    }

    #[tokio::test]
    async fn party_result_retries_without_blocking_other_results() {
        exercise_party_return_dispatch(false).await;
    }

    #[tokio::test]
    async fn party_battle_offline_restores_members_before_releasing_flag() {
        exercise_party_return_dispatch(true).await;
    }

    #[tokio::test]
    async fn party_action_results_emit_after_commit_once_with_opaque_ids() {
        use backend_framework::codec::try_extract_frame;
        use bytes::BytesMut;
        use protocol::message_map::decode_message;

        for accepted in [false, true] {
            for joining in [false, true] {
                let shared = test_shared();
                shared
                    .account_sessions
                    .lock()
                    .unwrap()
                    .extend([(100, 7), (200, 8)]);
                shared.bind_town_session(7, 3);
                shared.bind_town_session(8, 3);
                let presence = PartyPresence {
                    participants: vec![(100, 7), (200, 8)],
                    town_instance_id: 3,
                };
                let now = Instant::now();
                let party = shared
                    .party_authority
                    .lock()
                    .unwrap()
                    .create("Party".into(), party_member(100))
                    .unwrap();
                let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
                shared.session.set_gateway_tx(sender);
                let (action_id, recipient, actor, kind) = if joining {
                    let request = shared
                        .party_authority
                        .lock()
                        .unwrap()
                        .request_join(party.party_id, 200, now)
                        .unwrap();
                    assert!(
                        shared
                            .respond_party_join(
                                999,
                                request,
                                100,
                                accepted,
                                party_member(200),
                                None,
                                now
                            )
                            .is_err()
                    );
                    assert!(receiver.try_recv().is_err());
                    shared
                        .respond_party_join(
                            7,
                            request,
                            100,
                            accepted,
                            party_member(200),
                            accepted.then_some(&presence),
                            now,
                        )
                        .unwrap();
                    assert!(
                        shared
                            .respond_party_join(
                                7,
                                request,
                                100,
                                accepted,
                                party_member(200),
                                accepted.then_some(&presence),
                                now
                            )
                            .is_err()
                    );
                    (
                        request.request_id,
                        8,
                        party_member(100),
                        protocol::game::PartyActionKind::PartyActionJoinRequest,
                    )
                } else {
                    let invite = shared
                        .party_authority
                        .lock()
                        .unwrap()
                        .invite(100, 200, now)
                        .unwrap();
                    assert!(
                        shared
                            .respond_party_invitation(
                                999,
                                invite,
                                invite.invitation_id,
                                accepted,
                                party_member(200),
                                &party,
                                None,
                                now
                            )
                            .is_err()
                    );
                    assert!(receiver.try_recv().is_err());
                    shared
                        .respond_party_invitation(
                            8,
                            invite,
                            invite.invitation_id,
                            accepted,
                            party_member(200),
                            &party,
                            accepted.then_some(&presence),
                            now,
                        )
                        .unwrap();
                    assert!(
                        shared
                            .respond_party_invitation(
                                8,
                                invite,
                                invite.invitation_id,
                                accepted,
                                party_member(200),
                                &party,
                                accepted.then_some(&presence),
                                now
                            )
                            .is_err()
                    );
                    (
                        invite.invitation_id,
                        7,
                        party_member(200),
                        protocol::game::PartyActionKind::PartyActionInvite,
                    )
                };
                let mut results = 0;
                while let Ok(data) = receiver.try_recv() {
                    let frame = try_extract_frame(&mut BytesMut::from(data.as_ref()))
                        .unwrap()
                        .unwrap();
                    if let MessageType::GamePartyActionResultPush(push) =
                        decode_message(frame.msg_id as u32, &frame.payload).unwrap()
                    {
                        results += 1;
                        assert_eq!(frame.msg_id, 1425);
                        assert_eq!(frame.serial, 0);
                        assert_eq!(frame.session_id, recipient);
                        assert_eq!(push.party_id, party.party_id);
                        assert_eq!(push.action_id, action_id);
                        assert_eq!(push.kind, kind as i32);
                        assert_eq!(push.actor_player_id, actor.player_id);
                        assert_eq!(push.actor_name, actor.name);
                        assert_eq!(push.accepted, accepted);
                    }
                }
                assert_eq!(results, 1);
            }
        }
    }

    async fn exercise_monotonic_party_return(lose_enter_response: bool, restart_town: bool) {
        use backend_framework::codec::{BackendFrame, encode_frame, try_extract_frame};
        use backend_framework::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};
        use bytes::BytesMut;
        use protocol::message_map::{decode_message, encode_message};

        let shared = test_shared();
        add_two_player_party(&shared);
        let party = shared.party_for_player(100).unwrap();
        shared.set_party_dungeon(party.party_id, 100, true).unwrap();
        let scene = protocol::types::SceneInfo {
            map_id: 1001,
            ..Default::default()
        };
        let members: Vec<_> = [(100, 7), (200, 8)]
            .into_iter()
            .map(|(player_id, session_id)| {
                shared
                    .account_sessions
                    .lock()
                    .unwrap()
                    .insert(player_id, session_id);
                shared
                    .selected_characters
                    .lock()
                    .unwrap()
                    .insert(session_id, Default::default());
                PartyDungeonMemberReturn {
                    player_id,
                    session_id,
                    town_instance_id: 3,
                    enter_id: 2,
                    return_enter_id: 3,
                    scene: scene.clone(),
                    movement: Default::default(),
                }
            })
            .collect();
        let record = PartyDungeonRecord {
            party_id: party.party_id,
            battle_id: 71,
            battle_instance_id: 4,
            copy_id: 17,
            room_id: 20017,
            party_dungeon_id: 902,
            members,
        };
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        shared.session.set_gateway_tx(sender);
        let returning = shared.clone();
        let mut handle = tokio::spawn(async move {
            returning
                .return_party_dungeon_timeout(record, &[7, 8], Duration::from_millis(40), true)
                .await
        });
        let mut entered = HashSet::new();
        let mut binds = HashMap::new();
        let mut pushes = HashSet::new();
        let mut latest: HashMap<u32, u64> = [(7, 2), (8, 2)].into_iter().collect();
        let mut actual_accepted: HashMap<u32, u64> = HashMap::new();
        let mut restarted = false;
        let mut lost_final = false;
        let mut confirmed = HashSet::new();
        let mut appearance_updates = 0;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let data = tokio::select! {
                    biased;
                    data = receiver.recv() => data.unwrap(),
                    result = &mut handle => { result.unwrap(); break; }
                };
                let frame = try_extract_frame(&mut BytesMut::from(data.as_ref()))
                    .unwrap()
                    .unwrap();
                let message = decode_message(frame.msg_id as u32, &frame.payload).unwrap();
                let (serial, response, forwarded) = match message {
                    MessageType::GatewayInternalForwardToServerReq(forward) => {
                        assert_eq!(forward.target_service_id, SERVICE_ID_TOWN);
                        let inner =
                            try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
                                .unwrap()
                                .unwrap();
                        let response = match decode_message(inner.msg_id as u32, &inner.payload)
                            .unwrap()
                        {
                            MessageType::TownInternalTownScenePlayersReq(req) => {
                                assert!(req.subscribed_only);
                                let present = entered.contains(&req.session_id);
                                if restarted && shared.session_in_town(7) && shared.session_in_town(8) {
                                    assert!(shared.inspect_party(party.party_id).unwrap().in_dungeon);
                                    for sid in [7, 8] {
                                        assert_ne!(
                                            shared.party_dungeon_member_status(71, sid),
                                            PartyDungeonMemberStatus::Returned
                                        );
                                    }
                                    if req.session_id == 8 && !lost_final {
                                        lost_final = true;
                                        confirmed.clear();
                                        continue;
                                    }
                                    confirmed.insert(req.session_id);
                                }
                                protocol::town_internal::TownScenePlayersResp {
                                    code: 0,
                                    scene: present.then(|| scene.clone()),
                                    player_ids: vec![req.player_id],
                                    enter_ids: vec![latest[&req.session_id]],
                                    accepted_enter_ids: vec![
                                        actual_accepted.get(&req.session_id).copied().unwrap_or(0),
                                    ],
                                    ..Default::default()
                                }
                                .into()
                            }
                            MessageType::TownInternalTownEnterSceneReq(req) => {
                                assert!(entered.insert(req.session_id), "member must enter once");
                                assert!(
                                    req.enter_id > latest[&req.session_id],
                                    "reject stale entry even after leave"
                                );
                                latest.insert(req.session_id, req.enter_id);
                                actual_accepted.insert(req.session_id, req.enter_id);
                                assert_eq!(req.enter_id, if restarted { 5 } else { 3 });
                                if lose_enter_response && req.session_id == 7 {
                                    // Town committed this enter; its RPC response is lost.
                                    assert_eq!(req.appearance.unwrap().pet_id, 0);
                                    let mut character = shared.character_for_session(7).unwrap();
                                    character.active_pet_id = 42;
                                    shared.set_selected_character_for_session(7, character);
                                    continue;
                                }
                                protocol::town_internal::TownEnterSceneResp {
                                    code: 0,
                                    town_instance_id: 3,
                                    scene: Some(scene.clone()),
                                    enter_id: req.enter_id,
                                    ..Default::default()
                                }
                                .into()
                            }
                            MessageType::TownInternalTownUpdateAppearanceReq(req) => {
                                assert!(lose_enter_response);
                                assert_eq!((req.session_id, req.player_id), (7, 100));
                                assert_eq!(req.appearance.unwrap().pet_id, 42);
                                assert!(shared.session_in_town(7));
                                appearance_updates += 1;
                                continue;
                            }
                            _ => panic!("unexpected Town message"),
                        };
                        (inner.serial, response, true)
                    }
                    MessageType::GatewayInternalBindServiceReq(req) => {
                        let attempts = binds.entry(req.session_id).or_insert(0);
                        *attempts += 1;
                        if restart_town && req.session_id == 8 && !restarted {
                            assert!(shared.session_in_town(7));
                            assert!(!shared.session_in_town(8));
                            assert_ne!(shared.party_dungeon_member_status(71, 7), PartyDungeonMemberStatus::Returned);
                            shared.on_server_offline(SERVICE_ID_TOWN, 3);
                            shared.on_server_online(SERVICE_ID_TOWN, 3);
                            assert!(!shared.session_in_town(7));
                            entered.clear();
                            actual_accepted.clear();
                            latest = [(7, 4), (8, 4)].into_iter().collect();
                            restarted = true;
                        }
                        (
                            frame.serial,
                            protocol::gateway_internal::BindServiceResp {
                                session_id: req.session_id,
                                service_id: SERVICE_ID_TOWN,
                                instance_id: 3,
                                code: if !restart_town && req.session_id == 7 && *attempts == 1 {
                                    503
                                } else {
                                    0
                                },
                                message: String::new(),
                            }
                            .into(),
                            false,
                        )
                    }
                    MessageType::GamePartyDungeonReturnPush(push) => {
                        assert_eq!(push.enter_id, actual_accepted[&frame.session_id]);
                        assert_eq!(push.enter_id, if restart_town { 5 } else { 3 });
                        if restart_town {
                            assert!(lost_final);
                            assert_eq!(confirmed.len(), 2);
                        }
                        assert!(pushes.insert(frame.session_id));
                        continue;
                    }
                    MessageType::GameTownServerOfflinePush(_) if restart_town => continue,
                    MessageType::GamePartyStatePush(_) => continue,
                    _ => panic!("unexpected message"),
                };
                let (msg_id, payload) = encode_message(&response).unwrap();
                let response = if forwarded {
                    let forward: MessageType = protocol::gateway_internal::ForwardToServerReq {
                        target_service_id: SERVICE_ID_GAME,
                        target_instance_id: 1,
                        source_service_id: SERVICE_ID_TOWN,
                        source_instance_id: 3,
                        payload: encode_frame(
                            BACKEND_CMD_BUSINESS,
                            msg_id as u16,
                            -serial,
                            0,
                            &payload,
                        )
                        .to_vec(),
                    }
                    .into();
                    let (id, payload) = encode_message(&forward).unwrap();
                    BackendFrame {
                        cmd: BACKEND_CMD_CONTROL,
                        msg_id: id as u16,
                        serial: 0,
                        session_id: 0,
                        payload: payload.into(),
                    }
                } else {
                    BackendFrame {
                        cmd: BACKEND_CMD_CONTROL,
                        msg_id: msg_id as u16,
                        serial: -serial,
                        session_id: 0,
                        payload: payload.into(),
                    }
                };
                shared.session.handle_control_frame(response);
            }
        })
        .await
        .unwrap();
        assert_eq!(entered.len(), 2);
        assert_eq!(binds.get(&7), Some(&2));
        assert_eq!(binds[&8], if restart_town { 2 } else { 1 });
        assert_eq!(appearance_updates, if lose_enter_response { 1 } else { 0 });
        assert_eq!(shared.town_instance_for_session(7), Some(3));
        assert_eq!(shared.town_instance_for_session(8), Some(3));
        let party = shared.party_for_player(100).unwrap();
        assert_eq!(party.members.len(), 2);
        assert!(!party.in_dungeon);
        assert_eq!(pushes.len(), 2);
    }

    #[tokio::test]
    async fn party_return_retries_binding_without_reentering_and_retains_party() {
        exercise_monotonic_party_return(false, false).await;
    }

    #[tokio::test]
    async fn party_return_recovers_lost_accepted_enter_response_with_same_id() {
        exercise_monotonic_party_return(true, false).await;
    }

    #[tokio::test]
    async fn party_return_rebinds_after_town_restart_and_retries_lost_final_snapshot() {
        exercise_monotonic_party_return(false, true).await;
    }

    #[tokio::test]
    async fn party_dungeon_result_claims_once_and_retains_party_after_return() {
        let shared = test_shared();
        add_two_player_party(&shared);
        let party = shared.party_for_player(100).unwrap();
        shared.set_party_dungeon(party.party_id, 100, true).unwrap();
        shared.register_battle(
            71,
            BattleRecord {
                battle_instance_id: 4,
                player_ids: vec![100, 200],
            },
        );
        shared
            .register_party_dungeon(PartyDungeonRecord {
                party_id: party.party_id,
                battle_id: 71,
                battle_instance_id: 4,
                copy_id: 17,
                room_id: 20017,
                party_dungeon_id: 902,
                members: vec![
                    PartyDungeonMemberReturn {
                        player_id: 100,
                        session_id: 7,
                        town_instance_id: 3,
                        enter_id: 1,
                        return_enter_id: 2,
                        scene: protocol::types::SceneInfo::default(),
                        movement: protocol::types::TownMovement::default(),
                    },
                    PartyDungeonMemberReturn {
                        player_id: 200,
                        session_id: 8,
                        town_instance_id: 3,
                        enter_id: 1,
                        return_enter_id: 2,
                        scene: protocol::types::SceneInfo::default(),
                        movement: protocol::types::TownMovement::default(),
                    },
                ],
            })
            .unwrap();
        let mut result = result(71, &[100, 200]);
        result.mode = protocol::battle_internal::BattleMode::PartyDungeon as i32;
        result.copy_id = 17;
        result.party_dungeon_id = 902;
        result.pve_result = protocol::battle_internal::PveResult::Victory as i32;

        let source = ServerSource::new(SERVICE_ID_BATTLE, 4);
        shared.handle_battle_result(source, result.clone()).await;
        shared.handle_battle_result(source, result).await;

        tokio::time::timeout(Duration::from_secs(1), async {
            while shared.party_dungeon(71).is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        assert!(shared.active_battles.lock().unwrap().is_empty());
        assert!(shared.party_dungeon(71).is_none());
        let retained = shared.party_for_player(100).unwrap();
        assert_eq!(retained.members.len(), 2);
        assert!(!retained.in_dungeon);
    }

    #[tokio::test]
    async fn battle_server_offline_drops_only_its_players() {
        let shared = test_shared();
        shared.bind_player_battle(100, battle(5, 1, 11));
        shared.bind_player_battle(200, battle(6, 2, 22));

        shared.handle_battle_server_offline(1);

        assert_eq!(shared.active_battle_for_player(100), None);
        assert_eq!(shared.active_battle_for_player(200), Some(battle(6, 2, 22)));
    }
}
