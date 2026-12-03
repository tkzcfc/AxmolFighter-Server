use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use protocol::battle_internal::BattleResultReq;
use protocol::gateway_internal::{KickSessionReq, UnbindServiceReq};
use protocol::message_map::MessageType;
use sqlx::PgPool;
use tokio::sync::Semaphore;
use tracing::{debug, info, warn};

use backend_framework::delegate::BackendDelegate;
use backend_framework::rpc::RpcError;
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::{SERVICE_ID_BATTLE, SERVICE_ID_TOWN};
use backend_framework::session::BackendSession;
use backend_framework::session_delegate::SessionDelegate;

use crate::player::{argon2_semaphore, generate_dummy_password_hash, PlayerSessionDelegate};
use crate::tables::GameTables;

// 数据访问和业务辅助函数（battle id 序列、DB 查询、max_character_count 等）
mod data;
pub(crate) use data::{CharacterProgress, backfill_character_professions};

#[derive(Clone, Copy)]
pub(crate) struct BattleSessionState {
    pub battle_id: u32,
    pub battle_instance_id: u32,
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
    battle_sessions: Mutex<HashMap<u32, BattleSessionState>>,
    battle_instance_sessions: Mutex<HashMap<u32, HashSet<u32>>>,
    player_battles: Mutex<HashMap<i64, ActivePlayerBattle>>,
    active_battles: Mutex<HashMap<u32, BattleRecord>>,
    session_transitions: Mutex<HashSet<u32>>,
    town_sessions: Mutex<HashMap<u32, u32>>,
    town_instance_sessions: Mutex<HashMap<u32, HashSet<u32>>>,
    pending_duels: Mutex<HashMap<u32, PendingDuel>>,
    selected_characters: Mutex<HashMap<u32, protocol::types::CharacterInfo>>,
    pub dummy_password_hash: String,
    pub argon2_limiter: Semaphore,
    self_weak: OnceLock<Weak<Self>>,
    random_seed_counter: AtomicU64,
}

impl GameShared {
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
                battle_sessions: Mutex::new(HashMap::new()),
                battle_instance_sessions: Mutex::new(HashMap::new()),
                player_battles: Mutex::new(HashMap::new()),
                active_battles: Mutex::new(HashMap::new()),
                session_transitions: Mutex::new(HashSet::new()),
                town_sessions: Mutex::new(HashMap::new()),
                town_instance_sessions: Mutex::new(HashMap::new()),
                pending_duels: Mutex::new(HashMap::new()),
                selected_characters: Mutex::new(HashMap::new()),
                dummy_password_hash: generate_dummy_password_hash(),
                argon2_limiter: argon2_semaphore(),
                self_weak: OnceLock::new(),
                random_seed_counter: AtomicU64::new(seed_init.max(1)),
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
        self.clear_battle_session(session_id);
        self.battle_sessions.lock().unwrap().insert(
            session_id,
            BattleSessionState {
                battle_id,
                battle_instance_id,
            },
        );
        self.battle_instance_sessions
            .lock()
            .unwrap()
            .entry(battle_instance_id)
            .or_default()
            .insert(session_id);
    }

    pub(crate) fn clear_battle_session(&self, session_id: u32) {
        let old = self.battle_sessions.lock().unwrap().remove(&session_id);
        if let Some(state) = old {
            let mut by_instance = self.battle_instance_sessions.lock().unwrap();
            if let Some(sessions) = by_instance.get_mut(&state.battle_instance_id) {
                sessions.remove(&session_id);
                if sessions.is_empty() {
                    by_instance.remove(&state.battle_instance_id);
                }
            }
        }
    }

    // ── 玩家进行中的战斗（跨 session，用于断线重连） ─────────

    pub(crate) fn bind_player_battle(&self, player_id: i64, battle: ActivePlayerBattle) {
        self.player_battles.lock().unwrap().insert(player_id, battle);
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
        self.active_battles.lock().unwrap().insert(battle_id, record);
    }

    /// 撤销尚未真正开始的战斗（编排中途失败）：删除战斗记录与仍指向它的玩家记录。
    pub(crate) fn unregister_battle(&self, battle_id: u32) {
        if let Some(record) = self.active_battles.lock().unwrap().remove(&battle_id) {
            for pid in record.player_ids {
                self.clear_player_battle(pid, battle_id);
            }
        }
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
        self.account_sessions.lock().unwrap().get(&player_id).copied()
    }

    pub(crate) fn bind_town_session(&self, session_id: u32, town_instance_id: u32) {
        self.clear_town_session(session_id);
        self.town_sessions
            .lock()
            .unwrap()
            .insert(session_id, town_instance_id);
        self.town_instance_sessions
            .lock()
            .unwrap()
            .entry(town_instance_id)
            .or_default()
            .insert(session_id);
    }

    pub(crate) fn clear_town_session(&self, session_id: u32) {
        let old = self.town_sessions.lock().unwrap().remove(&session_id);
        if let Some(town_instance_id) = old {
            let mut by_instance = self.town_instance_sessions.lock().unwrap();
            if let Some(sessions) = by_instance.get_mut(&town_instance_id) {
                sessions.remove(&session_id);
                if sessions.is_empty() {
                    by_instance.remove(&town_instance_id);
                }
            }
        }
    }

    pub(crate) fn town_instance_for_session(&self, session_id: u32) -> Option<u32> {
        self.town_sessions.lock().unwrap().get(&session_id).copied()
    }

    pub(crate) fn session_in_battle(&self, session_id: u32) -> bool {
        self.battle_sessions.lock().unwrap().contains_key(&session_id)
    }

    pub(crate) fn session_in_town(&self, session_id: u32) -> bool {
        self.town_sessions.lock().unwrap().contains_key(&session_id)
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
        let expired: Vec<PendingDuel> = duels.values().filter(|p| p.is_expired(now)).copied().collect();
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
        use protocol::town_internal::TownLeaveSceneReq;

        let Some(town_instance_id) = self.town_instance_for_session(session_id) else {
            return true;
        };
        let player_id = {
            let sessions = self.account_sessions.lock().unwrap();
            sessions
                .iter()
                .find(|(_, sid)| **sid == session_id)
                .map(|(pid, _)| *pid)
        };
        let Some(player_id) = player_id else {
            return false;
        };

        let leave_req = MessageType::TownInternalTownLeaveSceneReq(TownLeaveSceneReq {
            session_id,
            player_id,
        });
        match self
            .request_server(
                ServerSource::new(SERVICE_ID_TOWN, town_instance_id as i32),
                leave_req,
            )
            .await
        {
            Ok(MessageType::TownInternalTownLeaveSceneResp(resp)) => resp.code == 0,
            Ok(_) => {
                warn!("unexpected town leave scene response type");
                false
            }
            Err(err) => {
                warn!("town leave scene request failed: {}", err);
                false
            }
        }
    }

    /// 会话断开 / 被踢时清理。注意不清 `player_battles`：战斗在 battle 服继续，玩家可重连。
    pub(crate) fn clear_session_runtime_state(&self, session_id: u32) {
        self.clear_battle_session(session_id);
        self.clear_town_session(session_id);
        self.remove_pending_duels_for_session(session_id);
        self.selected_characters.lock().unwrap().remove(&session_id);
    }

    // gateway 重连会换掉会话路由，战斗及玩家归属仍用于接收迟到结果和重新登录。
    fn clear_gateway_session_state(&self) {
        self.account_sessions.lock().unwrap().clear();
        self.battle_sessions.lock().unwrap().clear();
        self.battle_instance_sessions.lock().unwrap().clear();
        self.session_transitions.lock().unwrap().clear();
        self.pending_duels.lock().unwrap().clear();
        self.selected_characters.lock().unwrap().clear();
        self.town_sessions.lock().unwrap().clear();
        self.town_instance_sessions.lock().unwrap().clear();
    }

    fn clear_all_runtime_state(&self) {
        self.clear_gateway_session_state();
        self.player_battles.lock().unwrap().clear();
        self.active_battles.lock().unwrap().clear();
    }

    fn is_session_logged_in(&self, session_id: u32) -> bool {
        self.account_sessions
            .lock()
            .unwrap()
            .values()
            .any(|sid| *sid == session_id)
    }

    /// 校验战斗结果来源：必须是 game 服创建的战斗，来自创建它的 battle 实例，且参战玩家一致。
    fn accept_battle_result(&self, source: ServerSource, req: &BattleResultReq) -> Result<(), String> {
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
        Ok(())
    }

    async fn handle_battle_result(&self, source: ServerSource, req: BattleResultReq) {
        if let Err(reason) = self.accept_battle_result(source, &req) {
            warn!("rejected battle result: {}", reason);
            return;
        }
        self.active_battles.lock().unwrap().remove(&req.battle_id);

        let session_ids: Vec<u32> = {
            let battles = self.battle_sessions.lock().unwrap();
            battles
                .iter()
                .filter(|(_, state)| state.battle_id == req.battle_id)
                .map(|(sid, _)| *sid)
                .collect()
        };

        // 玩家记录与 session 无关：断线中的玩家没有 session，也必须清掉，否则重新登录会误入已结束的战斗。
        self.clear_player_battles_of(req.battle_id);

        info!(
            "battle result battle_id={} winner_camp={} reason={} end_frame={}",
            req.battle_id, req.winner_camp, req.reason, req.end_frame
        );

        for session_id in session_ids {
            let unbind = MessageType::GatewayInternalUnbindServiceReq(UnbindServiceReq {
                session_id,
                service_id: SERVICE_ID_BATTLE,
            });
            match self.request_gateway(unbind).await {
                Ok(MessageType::GatewayInternalUnbindServiceResp(resp)) if resp.code == 0 => {}
                Ok(MessageType::GatewayInternalUnbindServiceResp(resp)) => {
                    warn!(
                        "unbind battle service failed session={} code={} message={}",
                        session_id, resp.code, resp.message
                    );
                }
                Ok(_) => {
                    warn!("unexpected unbind battle service response session={}", session_id);
                }
                Err(err) => {
                    warn!("unbind battle service failed session={}: {}", session_id, err);
                }
            }
            self.clear_battle_session(session_id);
        }
    }

    fn handle_battle_server_offline(&self, battle_instance_id: u32) {
        self.active_battles
            .lock()
            .unwrap()
            .retain(|_, b| b.battle_instance_id != battle_instance_id);
        self.player_battles
            .lock()
            .unwrap()
            .retain(|_, b| b.battle_instance_id != battle_instance_id);
        let session_ids: Vec<u32> = self
            .battle_instance_sessions
            .lock()
            .unwrap()
            .remove(&battle_instance_id)
            .map(|sessions| sessions.into_iter().collect())
            .unwrap_or_default();

        for session_id in session_ids {
            let state = self.battle_sessions.lock().unwrap().remove(&session_id);
            let Some(state) = state else {
                continue;
            };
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
    }

    fn handle_town_server_offline(&self, town_instance_id: u32) {
        let session_ids: Vec<u32> = self
            .town_instance_sessions
            .lock()
            .unwrap()
            .remove(&town_instance_id)
            .map(|sessions| sessions.into_iter().collect())
            .unwrap_or_default();

        for session_id in session_ids {
            let removed = self.town_sessions.lock().unwrap().remove(&session_id);
            if removed != Some(town_instance_id) || !self.is_session_logged_in(session_id) {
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

    pub async fn bind_account(&self, session_id: u32, account_id: i64) {
        let old_binding = {
            let mut account_sessions = self.account_sessions.lock().unwrap();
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

            // 先向旧客户端发送被踢下线的 Push 通知（原因：在其他地方登录）
            let push_msg = MessageType::GameAccountKickedPush(protocol::game::AccountKickedPush {
                reason: 1,
                message: "Your account logged in elsewhere.".to_string(),
            });
            self.send_msg(&push_msg, 0, old_session_id);

            // 再通知网关踢掉旧会话
            let msg = MessageType::GatewayInternalKickSessionReq(KickSessionReq {
                session_id: old_session_id,
            });
            if let Err(err) = self.session.send_control_msg(&msg, 0) {
                warn!("failed to kick old session {}: {}", old_session_id, err);
            }
        }
    }
}

// ═══════════════════════════════════════════════════════════════
// BackendDelegate 实现
// ═══════════════════════════════════════════════════════════════

#[async_trait]
impl BackendDelegate for GameShared {
    fn on_disconnected(&self) {
        self.clear_gateway_session_state();
    }

    fn on_server_offline(&self, service_id: u32, instance_id: u32) {
        match service_id {
            SERVICE_ID_BATTLE => self.handle_battle_server_offline(instance_id),
            SERVICE_ID_TOWN => self.handle_town_server_offline(instance_id),
            _ => {}
        }
    }

    fn create_session_delegate(
        &self,
        session_id: u32,
        _session: Arc<BackendSession>,
    ) -> Box<dyn SessionDelegate> {
        Box::new(PlayerSessionDelegate::new(session_id, self.arc_self()))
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
        shared.account_sessions.lock().unwrap().extend([(100, 7), (200, 8)]);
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
        assert!(shared.accept_battle_result(source, &result(5, &[100, 200])).is_ok());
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
        assert!(shared.accept_battle_result(source, &result(5, &[100, 200])).is_err());
        shared.bind_player_battle(100, battle(6, 1, 11));
        shared.handle_battle_result(source, result(5, &[100, 200])).await;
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

        assert!(shared.accept_battle_result(from_owner, &result(5, &[200, 100])).is_ok());
        assert!(shared.accept_battle_result(from_owner, &result(6, &[100, 200])).is_err());
        assert!(
            shared
                .accept_battle_result(ServerSource::new(SERVICE_ID_BATTLE, 2), &result(5, &[100, 200]))
                .is_err()
        );
        assert!(shared.accept_battle_result(from_owner, &result(5, &[100, 300])).is_err());
        assert!(shared.accept_battle_result(from_owner, &result(5, &[100])).is_err());
    }

    #[tokio::test]
    async fn rejected_battle_result_keeps_player_records() {
        let shared = test_shared();
        register_duel(&shared);
        shared.bind_player_battle(100, battle(5, 1, 11));

        shared
            .handle_battle_result(ServerSource::new(SERVICE_ID_BATTLE, 2), result(5, &[100, 200]))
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
                .accept_battle_result(ServerSource::new(SERVICE_ID_BATTLE, 1), &result(5, &[100, 200]))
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
