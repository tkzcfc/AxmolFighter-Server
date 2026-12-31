use super::GameShared;
use crate::domain::battle::{ActivePlayerBattle, BattleRecord};
use crate::domain::duel::PendingDuel;
use crate::domain::rejoin::DuelRejoinAttempt;
use crate::repository::skills::valid_authorization_shape;
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_BATTLE;
use protocol::gateway_internal::UnbindServiceReq;
use protocol::message_map::MessageType;
use std::future::{Future, poll_fn};
use tracing::warn;

/// 登记后结果已可认领，只有两个 Start 都入队后才允许重连。
pub(crate) struct PreparingDuel<'a> {
    shared: &'a GameShared,
    epoch: u128,
    record: BattleRecord,
    sessions: [u32; 2],
    players: [ActivePlayerBattle; 2],
}

impl PreparingDuel<'_> {
    /// 与结果认领、实例下线、登录替换和重连共用锁边界。只在同步提交期间持锁。
    fn commit(&self, bound: usize, starts: Option<[MessageType; 2]>) -> bool {
        let shared = self.shared;
        let id = self.players[0].battle_id;
        let instance = self.record.battle_instance_id;
        let lifecycle = shared
            .domain
            .battle
            .battle_service_lifecycle
            .lock()
            .unwrap();
        let sessions = shared.account.account_sessions.lock().unwrap();
        let records = shared.domain.battle.active_battles.lock().unwrap();
        let mut preparing = shared.domain.duel.preparing_duels.lock().unwrap();
        let players = shared.domain.battle.player_battles.lock().unwrap();
        let mut routes = shared.domain.battle.battle_sessions.lock().unwrap();
        if lifecycle.epoch != self.epoch
            || lifecycle.instances.get(&instance) == Some(&false)
            || records.get(&id) != Some(&self.record)
            || !preparing.contains(&id)
        {
            return false;
        }
        for (i, pid) in self.record.player_ids.iter().enumerate() {
            let sid = self.sessions[i];
            let route_ok = match routes.get(&sid) {
                Some(route) => {
                    i < bound && route.battle_id == id && route.battle_instance_id == instance
                }
                None => i >= bound,
            };
            if sessions.get(pid) != Some(&sid)
                || players.get(pid) != Some(&self.players[i])
                || !route_ok
            {
                return false;
            }
        }
        if let Some(pushes) = starts {
            for (sid, push) in self.sessions.into_iter().zip(pushes) {
                shared.send_msg(&push, 0, sid);
            }
            preparing.remove(&id);
        } else {
            let sid = self.sessions[bound];
            shared
                .domain
                .battle
                .bind_battle_session_locked(&mut routes, sid, id, instance);
        }
        true
    }

    pub(crate) fn commit_bind(&self, slot: usize) -> bool {
        self.commit(slot, None)
    }

    pub(crate) fn publish(&self, starts: [MessageType; 2]) -> bool {
        self.commit(self.sessions.len(), Some(starts))
    }
}

impl Drop for PreparingDuel<'_> {
    fn drop(&mut self) {
        let id = self.players[0].battle_id;
        let mut records = self.shared.domain.battle.active_battles.lock().unwrap();
        let mut preparing = self.shared.domain.duel.preparing_duels.lock().unwrap();
        if !preparing.remove(&id) || records.get(&id) != Some(&self.record) {
            return;
        }
        // Future 被取消时也不能把未发布的房间暴露给重连。
        records.remove(&id);
        let mut players = self.shared.domain.battle.player_battles.lock().unwrap();
        for (i, pid) in self.record.player_ids.iter().enumerate() {
            if players.get(pid) == Some(&self.players[i]) {
                players.remove(pid);
            }
            self.shared.domain.battle.clear_battle_session_for_run(
                self.sessions[i],
                id,
                self.record.battle_instance_id,
            );
        }
    }
}

/// 对权威 BattleRejoin 回复的本地落定。不从 epoch 或传输错误推断终局。
pub(crate) enum DuelRejoinDecision {
    /// 仍是当前运行，本 session 可接回。
    Restore,
    /// 权威 1/2/3：仅清本玩家这一场次，保留 BattleRecord 与队友。
    ReleaseThisPlayer,
    /// 非终局或过期回复：保留进行中的战斗。
    KeepUnavailable,
    /// 结果或真实下线已清掉本玩家记录：不复活，本 session 可进城。
    AlreadyCleared,
}

impl GameShared {
    pub(crate) async fn cancel_created_duel(
        &self,
        id: u32,
        instance: u32,
        epoch: u128,
        expected: Option<&BattleRecord>,
    ) -> bool {
        let request = self.request_server(
            ServerSource::new(SERVICE_ID_BATTLE, instance as i32),
            MessageType::BattleInternalBattleCancelReq(
                protocol::battle_internal::BattleCancelReq { battle_id: id },
            ),
        );
        tokio::pin!(request);
        let mut sent = false;
        let response = poll_fn(|cx| {
            if sent {
                return request.as_mut().poll(cx).map(Some);
            }
            // 首次 poll 同步入队，结果或实例下线已接管时不再撤房。
            let lifecycle = self.domain.battle.battle_service_lifecycle.lock().unwrap();
            let records = self.domain.battle.active_battles.lock().unwrap();
            if records.get(&id) != expected || !lifecycle.battle_target_unchanged(instance, epoch) {
                return std::task::Poll::Ready(None);
            }
            sent = true;
            request.as_mut().poll(cx).map(Some)
        })
        .await;
        let Some(response) = response else {
            return false;
        };
        if !matches!(response, Ok(MessageType::BattleInternalBattleCancelResp(resp)) if matches!(resp.code, 0 | 1))
        {
            warn!(
                "cancel duel battle failed battle={} instance={}",
                id, instance
            );
        }
        true
    }
}

impl PreparingDuel<'_> {
    /// Bind 失败或回包丢失时，当前槽位也可能已经在 Gateway 绑定。
    pub(crate) async fn rollback(&self, uncommitted: Option<usize>) {
        let id = self.players[0].battle_id;
        let instance = self.record.battle_instance_id;
        if !self
            .shared
            .cancel_created_duel(id, instance, self.epoch, Some(&self.record))
            .await
        {
            // 结果只接管已提交的路由。尚未提交的 Bind 仍由本次准备流程回收。
            if let Some(slot) = uncommitted {
                self.unbind(slot, true).await;
            }
            return;
        }
        let attempted = uncommitted.map_or(self.sessions.len(), |slot| slot + 1);
        for slot in 0..attempted {
            self.unbind(slot, uncommitted == Some(slot)).await;
        }
    }

    async fn unbind(&self, slot: usize, uncommitted: bool) {
        let shared = self.shared;
        let id = self.players[slot].battle_id;
        let instance = self.record.battle_instance_id;
        let pid = self.record.player_ids[slot];
        let sid = self.sessions[slot];
        let request = shared.request_gateway(MessageType::GatewayInternalUnbindServiceReq(
            UnbindServiceReq {
                session_id: sid,
                service_id: SERVICE_ID_BATTLE,
            },
        ));
        tokio::pin!(request);
        let mut sent = false;
        let response = poll_fn(|cx| {
            if sent {
                return request.as_mut().poll(cx).map(Some);
            }
            // Gateway 仅按 sid 解绑。已提交后被清掉的路由不能当成未提交的 Bind。
            let lifecycle = shared
                .domain
                .battle
                .battle_service_lifecycle
                .lock()
                .unwrap();
            let sessions = shared.account.account_sessions.lock().unwrap();
            let records = shared.domain.battle.active_battles.lock().unwrap();
            let preparing = shared.domain.duel.preparing_duels.lock().unwrap();
            let players = shared.domain.battle.player_battles.lock().unwrap();
            let routes = shared.domain.battle.battle_sessions.lock().unwrap();
            let owns_route = match records.get(&id) {
                Some(record) => {
                    record == &self.record
                        && players.get(&pid) == Some(&self.players[slot])
                        && routes.get(&sid).map_or(uncommitted, |route| {
                            route.battle_id == id && route.battle_instance_id == instance
                        })
                }
                // 结果认领与清理玩家索引之间也可能收到 Bind 回复。
                None => {
                    uncommitted
                        && !routes.contains_key(&sid)
                        && players
                            .get(&pid)
                            .is_none_or(|active| active == &self.players[slot])
                }
            };
            if !lifecycle.battle_target_unchanged(instance, self.epoch)
                || sessions.get(&pid) != Some(&sid)
                || !preparing.contains(&id)
                || !owns_route
            {
                return std::task::Poll::Ready(None);
            }
            sent = true;
            request.as_mut().poll(cx).map(Some)
        })
        .await;
        if let Some(Err(err)) = response {
            warn!("unbind duel failed session={}: {}", sid, err);
        }
    }
}

impl GameShared {
    pub(crate) fn prepare_duel(
        &self,
        epoch: u128,
        pending: &PendingDuel,
        players: [ActivePlayerBattle; 2],
    ) -> Option<PreparingDuel<'_>> {
        let id = players[0].battle_id;
        let instance = players[0].battle_instance_id;
        let sessions = [pending.challenger_session, pending.target_session];
        let record = BattleRecord {
            battle_instance_id: instance,
            player_ids: vec![pending.challenger_player_id, pending.target_player_id],
        };
        let lifecycle = self.domain.battle.battle_service_lifecycle.lock().unwrap();
        let logins = self.account.account_sessions.lock().unwrap();
        let mut records = self.domain.battle.active_battles.lock().unwrap();
        let mut preparing = self.domain.duel.preparing_duels.lock().unwrap();
        let mut active = self.domain.battle.player_battles.lock().unwrap();
        let routes = self.domain.battle.battle_sessions.lock().unwrap();
        if lifecycle.epoch != epoch
            || lifecycle.instances.get(&instance) == Some(&false)
            || records.contains_key(&id)
            || record.player_ids.iter().zip(sessions).any(|(pid, sid)| {
                logins.get(pid) != Some(&sid)
                    || active.contains_key(pid)
                    || routes.contains_key(&sid)
            })
            || !preparing.insert(id)
        {
            return None;
        }
        records.insert(id, record.clone());
        for (&pid, player) in record.player_ids.iter().zip(&players) {
            active.insert(pid, player.clone());
        }
        Some(PreparingDuel {
            shared: self,
            epoch,
            record,
            sessions,
            players,
        })
    }

    /// 锁序：lifecycle → account_sessions → active_battles → party_dungeons → player_battles。
    pub(crate) fn capture_duel_rejoin_attempt(
        &self,
        account_id: i64,
        session_id: u32,
        active: &ActivePlayerBattle,
    ) -> Option<DuelRejoinAttempt> {
        let lifecycle = self.domain.battle.battle_service_lifecycle.lock().unwrap();
        let sessions = self.account.account_sessions.lock().unwrap();
        let records = self.domain.battle.active_battles.lock().unwrap();
        // 副本不支持重连，不能让 Duel 的 NoPlayer 回复释放副本归属。
        if self.domain.party.is_party_dungeon_battle(active)
            || self
                .domain
                .duel
                .preparing_duels
                .lock()
                .unwrap()
                .contains(&active.battle_id)
        {
            return None;
        }
        let player_battles = self.domain.battle.player_battles.lock().unwrap();

        if sessions.get(&account_id) != Some(&session_id) {
            return None;
        }
        if player_battles.get(&account_id) != Some(active) {
            return None;
        }
        let record = records.get(&active.battle_id)?.clone();
        let seat = active.duel_seat.as_ref()?;
        let slot = usize::try_from(seat.slot?).ok()?;
        if record.battle_instance_id != active.battle_instance_id
            || record.player_ids.len() != 2
            || active.class_ids.len() != 2
            || record.player_ids.get(slot) != Some(&account_id)
            || active.class_ids.get(slot) != Some(&seat.class_id)
            || seat.player_id != account_id
            || seat.character_id != active.character_id
            || seat.current_weapon_id.is_none()
            || seat.profession_id <= 0
            || !seat
                .profession_skill_authorization
                .as_ref()
                .is_some_and(valid_authorization_shape)
            || seat.appearance.as_ref().is_none_or(|a| {
                a.class_id != seat.class_id || a.current_weapon_id != seat.current_weapon_id
            })
            || self.tables.validate_hotbar(&seat.skill_slots).is_err()
            || self.domain.battle.session_in_battle(session_id)
        {
            return None;
        }
        if lifecycle.instances.get(&active.battle_instance_id) == Some(&false) {
            return None;
        }
        Some(DuelRejoinAttempt {
            account_id,
            session_id,
            active: active.clone(),
            record,
            lifecycle_epoch: lifecycle.epoch,
        })
    }

    pub(crate) fn duel_attempt_is_current(&self, attempt: &DuelRejoinAttempt) -> bool {
        self.capture_duel_rejoin_attempt(attempt.account_id, attempt.session_id, &attempt.active)
            .is_some_and(|current| {
                current.lifecycle_epoch == attempt.lifecycle_epoch
                    && current.record == attempt.record
            })
    }

    /// Gateway 的解绑只携带会话号，首次 poll 入队前须证明归属未交给新登录或新场次。
    pub(crate) async fn unbind_duel_attempt(&self, attempt: &DuelRejoinAttempt) -> bool {
        let sid = attempt.session_id;
        let request = self.request_gateway(MessageType::GatewayInternalUnbindServiceReq(
            UnbindServiceReq {
                session_id: sid,
                service_id: SERVICE_ID_BATTLE,
            },
        ));
        tokio::pin!(request);
        let mut sent = false;
        poll_fn(|cx| {
            let mut poll_unbind = || request.as_mut().poll(cx).map(|reply| {
                matches!(reply, Ok(MessageType::GatewayInternalUnbindServiceResp(resp))
                    if resp.code == 0 && resp.session_id == sid && resp.service_id == SERVICE_ID_BATTLE)
            });
            if sent {
                return poll_unbind();
            }
            let lifecycle = self.domain.battle.battle_service_lifecycle.lock().unwrap();
            let sessions = self.account.account_sessions.lock().unwrap();
            let records = self.domain.battle.active_battles.lock().unwrap();
            let players = self.domain.battle.player_battles.lock().unwrap();
            let routes = self.domain.battle.battle_sessions.lock().unwrap();
            let active = players.get(&attempt.account_id);
            let record = records.get(&attempt.active.battle_id);
            if sessions.get(&attempt.account_id) != Some(&sid)
                || routes.contains_key(&sid)
                || active.is_some_and(|a| a != &attempt.active)
                || record.is_some_and(|r| r != &attempt.record) {
                return std::task::Poll::Ready(false);
            }
            if !lifecycle.battle_target_unchanged(attempt.active.battle_instance_id, attempt.lifecycle_epoch) {
                // 实例下线会由 Gateway 移除全部旧路由，禁止对同编号的新进程解绑。
                return std::task::Poll::Ready(active.is_none() && record.is_none());
            }
            sent = true;
            poll_unbind()
        }).await
    }

    /// 在同一锁边界上核对仍是同一 live 归属再决定绑定或清本玩家。不清 BattleRecord，不动队友。
    pub(crate) fn commit_duel_rejoin_reply(
        &self,
        attempt: &DuelRejoinAttempt,
        code: i32,
    ) -> DuelRejoinDecision {
        let lifecycle = self.domain.battle.battle_service_lifecycle.lock().unwrap();
        let sessions = self.account.account_sessions.lock().unwrap();
        let records = self.domain.battle.active_battles.lock().unwrap();
        let mut player_battles = self.domain.battle.player_battles.lock().unwrap();

        let live_session = sessions.get(&attempt.account_id).copied();
        let current_active = player_battles.get(&attempt.account_id);
        let current_record = records.get(&attempt.active.battle_id);
        let same_run = live_session == Some(attempt.session_id)
            && current_active == Some(&attempt.active)
            && current_record == Some(&attempt.record)
            && lifecycle.epoch == attempt.lifecycle_epoch
            && lifecycle.instances.get(&attempt.active.battle_instance_id) != Some(&false);
        let already_cleared = live_session == Some(attempt.session_id)
            && current_active.is_none()
            && current_record.is_none();
        if self.domain.battle.session_in_battle(attempt.session_id) {
            return DuelRejoinDecision::KeepUnavailable;
        }

        match code {
            0 if same_run => DuelRejoinDecision::Restore,
            1 | 2 | 3 if same_run => {
                player_battles.remove(&attempt.account_id);
                DuelRejoinDecision::ReleaseThisPlayer
            }
            0 | 1 | 2 | 3 if already_cleared => DuelRejoinDecision::AlreadyCleared,
            _ => DuelRejoinDecision::KeepUnavailable,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use backend_framework::codec::{BackendFrame, encode_frame, try_extract_frame};
    use backend_framework::connection_identity::ConnectionIdentity;
    use backend_framework::delegate::BackendDelegate;
    use backend_framework::service_id::{SERVICE_ID_BATTLE, SERVICE_ID_GAME, SERVICE_ID_TOWN};
    use backend_framework::session::BackendSession;
    use backend_framework::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};
    use bytes::BytesMut;
    use protocol::battle_internal::{BattleRejoinResp, BattleResultReq};
    use protocol::game::EnterSceneReq;
    use protocol::gateway_internal::{BindServiceResp, ForwardToServerReq, UnbindServiceResp};
    use protocol::message_map::{decode_message, encode_message};
    use protocol::types::{
        BattlePlayerResult, CharacterInfo, SceneEnterType, TownMovement, TownVec3,
    };
    use sqlx::postgres::PgPoolOptions;
    use tokio::sync::mpsc::UnboundedReceiver;

    use super::*;
    use crate::account::SelectedCharacter;
    use crate::player::PlayerSessionDelegate;
    use protocol::types::{CharacterSnapshot, FrozenDuelSeat, InventoryInfo, TownAppearance};

    const BATTLE_ID: u32 = 5;
    const INSTANCE: u32 = 3;
    const OTHER_INSTANCE: u32 = 9;
    const ROOM_ID: i32 = 30002;
    const PLAYER_SESSION: u32 = 42;
    const TEAMMATE_SESSION: u32 = 43;
    const REPLACEMENT_SESSION: u32 = 99;
    const ACCOUNT: i64 = 100;
    const TEAMMATE: i64 = 200;
    const CHARACTER: i64 = 11;
    const TEAMMATE_CHARACTER: i64 = 22;

    struct DuelFixture {
        player: Arc<PlayerSessionDelegate>,
        teammate: PlayerSessionDelegate,
        active: ActivePlayerBattle,
        teammate_active: ActivePlayerBattle,
        record: BattleRecord,
    }

    fn character(character_id: i64) -> CharacterInfo {
        CharacterInfo {
            active_pet_id: Some(0),
            current_weapon_id: Some(0),
            character_id,
            class_id: 1,
            profession_id: 1,
            name: format!("Character{character_id}"),
            ..Default::default()
        }
    }

    fn active_for(character_id: i64) -> ActivePlayerBattle {
        let (player_id, slot, class_id) = if character_id == CHARACTER {
            (ACCOUNT, 0, 1)
        } else {
            (TEAMMATE, 1, 2)
        };
        ActivePlayerBattle {
            duel_seat: Some(FrozenDuelSeat {
                player_id,
                character_id,
                slot: Some(slot),
                class_id,
                profession_id: class_id,
                current_weapon_id: Some(0),
                skill_slots: crate::tables::tests::sample_tables().complete_hotbar(&[]),
                profession_skill_authorization: Some(Default::default()),
                appearance: Some(TownAppearance {
                    class_id,
                    current_weapon_id: Some(0),
                    ..Default::default()
                }),
            }),
            battle_id: BATTLE_ID,
            battle_instance_id: INSTANCE,
            room_id: ROOM_ID,
            character_id,
            class_ids: vec![1, 2],
        }
    }

    async fn closed_pool() -> sqlx::PgPool {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://test:test@127.0.0.1/test")
            .unwrap();
        pool.close().await;
        pool
    }

    async fn duel_fixture() -> DuelFixture {
        let shared = GameShared::new(
            closed_pool().await,
            Arc::new(crate::tables::tests::sample_tables()),
            BackendSession::new(SERVICE_ID_GAME, 1),
        );
        shared.on_server_online(SERVICE_ID_BATTLE, INSTANCE);
        let active = active_for(CHARACTER);
        let teammate_active = active_for(TEAMMATE_CHARACTER);
        let record = BattleRecord {
            battle_instance_id: INSTANCE,
            player_ids: vec![ACCOUNT, TEAMMATE],
        };
        shared
            .domain
            .battle
            .register_battle(BATTLE_ID, record.clone());
        shared
            .domain
            .battle
            .bind_player_battle(ACCOUNT, active.clone());
        shared
            .domain
            .battle
            .bind_player_battle(TEAMMATE, teammate_active.clone());
        shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .extend([(ACCOUNT, PLAYER_SESSION), (TEAMMATE, TEAMMATE_SESSION)]);
        shared
            .domain
            .battle
            .bind_battle_session(TEAMMATE_SESSION, BATTLE_ID, INSTANCE);
        shared.account.seed_selection_for_test(
            ACCOUNT,
            PLAYER_SESSION,
            SelectedCharacter::for_test(character(CHARACTER)),
        );
        shared.account.seed_selection_for_test(
            TEAMMATE,
            TEAMMATE_SESSION,
            SelectedCharacter::for_test(character(TEAMMATE_CHARACTER)),
        );

        let (identity, owner) = ConnectionIdentity::issue_owned(PLAYER_SESSION);
        let player = PlayerSessionDelegate::new(PLAYER_SESSION, shared.clone(), identity);
        player.bind_fixture_identity(owner);
        let player = Arc::new(player);
        *player.account_id.lock().unwrap() = Some(ACCOUNT);
        let (teammate_identity, teammate_owner) = ConnectionIdentity::issue_owned(TEAMMATE_SESSION);
        let teammate = PlayerSessionDelegate::new(TEAMMATE_SESSION, shared, teammate_identity);
        teammate.bind_fixture_identity(teammate_owner);
        *teammate.account_id.lock().unwrap() = Some(TEAMMATE);
        DuelFixture {
            player,
            teammate,
            active,
            teammate_active,
            record,
        }
    }

    fn reply_frame(serial: i32, message: MessageType) -> BackendFrame {
        let (id, payload) = encode_message(&message).unwrap();
        BackendFrame {
            cmd: BACKEND_CMD_CONTROL,
            msg_id: id as u16,
            serial: -serial,
            session_id: 0,
            payload: payload.into(),
        }
    }

    async fn next_frame(receiver: &mut UnboundedReceiver<bytes::Bytes>) -> BackendFrame {
        let data = receiver.recv().await.unwrap();
        try_extract_frame(&mut BytesMut::from(data.as_ref()))
            .unwrap()
            .unwrap()
    }

    fn drain_observed(receiver: &mut UnboundedReceiver<bytes::Bytes>) {
        while receiver.try_recv().is_ok() {}
    }

    fn reply_bind(
        shared: &GameShared,
        serial: i32,
        session_id: u32,
        service_id: u32,
        instance_id: u32,
    ) {
        shared.session.handle_control_frame(reply_frame(
            serial,
            BindServiceResp {
                session_id,
                service_id,
                instance_id,
                ..Default::default()
            }
            .into(),
        ));
    }

    fn reply_unbind(shared: &GameShared, serial: i32, session_id: u32) {
        shared.session.handle_control_frame(reply_frame(
            serial,
            UnbindServiceResp {
                session_id,
                service_id: SERVICE_ID_BATTLE,
                code: 0,
                message: String::new(),
            }
            .into(),
        ));
    }

    fn reply_from_battle(shared: &GameShared, serial: i32, message: MessageType) {
        let response = reply_frame(serial, message);
        shared.session.handle_control_frame(reply_frame(
            0,
            ForwardToServerReq {
                target_service_id: SERVICE_ID_GAME,
                target_instance_id: 1,
                source_service_id: SERVICE_ID_BATTLE,
                source_instance_id: INSTANCE,
                payload: encode_frame(
                    BACKEND_CMD_BUSINESS,
                    response.msg_id,
                    response.serial,
                    0,
                    &response.payload,
                )
                .unwrap()
                .to_vec(),
            }
            .into(),
        ));
    }

    fn reply_rejoin(shared: &GameShared, serial: i32, code: i32) {
        reply_from_battle(
            shared,
            serial,
            BattleRejoinResp {
                code,
                message: String::new(),
            }
            .into(),
        );
    }

    fn decode_msg(frame: &BackendFrame) -> MessageType {
        decode_message(u32::from(frame.msg_id), &frame.payload).unwrap()
    }

    fn rejoin_inner_serial(frame: &BackendFrame) -> i32 {
        let MessageType::GatewayInternalForwardToServerReq(forward) = decode_msg(frame) else {
            panic!("expected forwarded Battle rejoin");
        };
        assert_eq!(
            (forward.target_service_id, forward.target_instance_id),
            (SERVICE_ID_BATTLE, INSTANCE as i32)
        );
        let inner = try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
            .unwrap()
            .unwrap();
        let MessageType::BattleInternalBattleRejoinReq(request) =
            decode_message(u32::from(inner.msg_id), &inner.payload).unwrap()
        else {
            panic!("expected Battle rejoin request");
        };
        assert_eq!(
            (request.battle_id, request.player_id, request.session_id),
            (BATTLE_ID, ACCOUNT, PLAYER_SESSION)
        );
        inner.serial
    }

    async fn observe_bind(receiver: &mut UnboundedReceiver<bytes::Bytes>) -> i32 {
        let frame = next_frame(receiver).await;
        let MessageType::GatewayInternalBindServiceReq(request) = decode_msg(&frame) else {
            panic!("expected Battle gateway bind");
        };
        assert_eq!(
            (
                request.session_id,
                request.service_id,
                request.target_instance_id
            ),
            (PLAYER_SESSION, SERVICE_ID_BATTLE, INSTANCE as i32)
        );
        frame.serial
    }

    async fn observe_unbind(receiver: &mut UnboundedReceiver<bytes::Bytes>) -> (i32, u32) {
        let frame = next_frame(receiver).await;
        let MessageType::GatewayInternalUnbindServiceReq(request) = decode_msg(&frame) else {
            panic!("expected Battle gateway unbind");
        };
        assert_eq!(request.service_id, SERVICE_ID_BATTLE);
        (frame.serial, request.session_id)
    }

    #[derive(Debug, PartialEq, Eq)]
    enum ObservedRejoin {
        Restored {
            battle_id: u32,
            room_id: i32,
            class_ids: Vec<i32>,
        },
        Stale,
        Unavailable,
    }

    fn spawn_rejoin(
        player: Arc<PlayerSessionDelegate>,
        active: ActivePlayerBattle,
    ) -> tokio::task::JoinHandle<ObservedRejoin> {
        tokio::spawn(async move {
            let expected = player
                .shared
                .account
                .selection_ref_for_session(PLAYER_SESSION);
            match player.rejoin_active_battle(ACCOUNT, active).await {
                crate::domain::rejoin::RejoinOutcome::Stale => ObservedRejoin::Stale,
                crate::domain::rejoin::RejoinOutcome::Unavailable => ObservedRejoin::Unavailable,
                crate::domain::rejoin::RejoinOutcome::Rejoined(attempt) => {
                    let snapshot = CharacterSnapshot {
                        player_id: ACCOUNT,
                        character: Some(character(CHARACTER)),
                        inventory: Some(InventoryInfo::default()),
                        prologue: Some(crate::player::character::prologue::PrologueMark::NotApplicable.into()),
                        profession_skill_authorization: Some(Default::default()),
                    };
                    let response = player.finish_select_character(
                        ACCOUNT,
                        CHARACTER,
                        expected,
                        snapshot,
                        Some(attempt),
                    );
                    let info = response.rejoin.expect("rejoin restored");
                    assert_eq!(info.seat, active_for(CHARACTER).duel_seat);
                    ObservedRejoin::Restored {
                        battle_id: info.battle_id,
                        room_id: info.room_id,
                        class_ids: info.class_ids,
                    }
                }
            }
        })
    }

    struct HeldRejoin {
        fixture: DuelFixture,
        task: tokio::task::JoinHandle<ObservedRejoin>,
        receiver: UnboundedReceiver<bytes::Bytes>,
        rejoin_serial: i32,
    }

    async fn hold_after_rejoin_rpc() -> HeldRejoin {
        let fixture = duel_fixture().await;
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        fixture.player.shared.session.set_gateway_tx(sender);
        let task = spawn_rejoin(fixture.player.clone(), fixture.active.clone());
        let bind_serial = observe_bind(&mut receiver).await;
        reply_bind(
            &fixture.player.shared,
            bind_serial,
            PLAYER_SESSION,
            SERVICE_ID_BATTLE,
            INSTANCE,
        );
        let rejoin_frame = next_frame(&mut receiver).await;
        let rejoin_serial = rejoin_inner_serial(&rejoin_frame);
        HeldRejoin {
            fixture,
            task,
            receiver,
            rejoin_serial,
        }
    }

    async fn complete_after_reply(
        mut held: HeldRejoin,
        expect_unbind: bool,
    ) -> (DuelFixture, ObservedRejoin) {
        if expect_unbind {
            let (serial, session_id) = observe_unbind(&mut held.receiver).await;
            assert_eq!(session_id, PLAYER_SESSION);
            reply_unbind(&held.fixture.player.shared, serial, session_id);
        }
        let outcome = held.task.await.unwrap();
        assert!(
            held.receiver.try_recv().is_err(),
            "unexpected extra RPC after rejoin commit"
        );
        (held.fixture, outcome)
    }

    fn duel_result() -> BattleResultReq {
        BattleResultReq {
            battle_id: BATTLE_ID,
            players: vec![
                BattlePlayerResult {
                    player_id: ACCOUNT,
                    ..Default::default()
                },
                BattlePlayerResult {
                    player_id: TEAMMATE,
                    ..Default::default()
                },
            ],
            mode: protocol::battle_internal::BattleMode::Duel as i32,
            copy_id: 0,
            party_dungeon_id: 0,
            pve_result: protocol::battle_internal::PveResult::None as i32,
            ..Default::default()
        }
    }

    fn enter_request() -> EnterSceneReq {
        EnterSceneReq {
            enter_id: 11,
            r#type: SceneEnterType::Map as i32,
            map_id: 1001,
            movement: Some(TownMovement {
                pos: Some(TownVec3 {
                    x: 1000,
                    y: 0,
                    z: -2000,
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    async fn assert_town_enter_request_emitted(player: Arc<PlayerSessionDelegate>) {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        player.shared.session.set_gateway_tx(sender);
        let running = player.clone();
        let task = tokio::spawn(async move { running.handle_enter_scene(enter_request()).await });
        let frame = next_frame(&mut receiver).await;
        let MessageType::GatewayInternalForwardToServerReq(forward) = decode_msg(&frame) else {
            panic!("expected forwarded TownEnter");
        };
        assert_eq!(forward.target_service_id, SERVICE_ID_TOWN);
        let inner = try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
            .unwrap()
            .unwrap();
        assert!(
            matches!(
                decode_message(u32::from(inner.msg_id), &inner.payload).unwrap(),
                MessageType::TownInternalTownEnterSceneReq(req)
                    if req.enter_id == 11
                        && req.session_id == PLAYER_SESSION
                        && req.player_id == ACCOUNT
            ),
            "TownEnter must be sent after authoritative Duel release"
        );
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }

    fn assert_teammate_run_retained(fixture: &DuelFixture) {
        assert_eq!(
            fixture
                .player
                .shared
                .domain
                .battle
                .active_battle_for_player(TEAMMATE),
            Some(fixture.teammate_active.clone())
        );
        assert!(
            fixture
                .player
                .shared
                .domain
                .battle
                .session_in_battle(TEAMMATE_SESSION)
        );
        assert_eq!(
            fixture
                .player
                .shared
                .domain
                .battle
                .active_battles
                .lock()
                .unwrap()
                .get(&BATTLE_ID)
                .cloned(),
            Some(fixture.record.clone())
        );
    }

    #[tokio::test]
    async fn unavailable_rejoin_keeps_battle_and_same_character_retry_code_0_restores() {
        for first in [4, 5, 99] {
            let fixture = duel_fixture().await;
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            fixture.player.shared.session.set_gateway_tx(sender);
            let task = spawn_rejoin(fixture.player.clone(), fixture.active.clone());
            let bind_serial = observe_bind(&mut receiver).await;
            reply_bind(
                &fixture.player.shared,
                bind_serial,
                PLAYER_SESSION,
                SERVICE_ID_BATTLE,
                INSTANCE,
            );
            let rejoin_serial = rejoin_inner_serial(&next_frame(&mut receiver).await);
            reply_rejoin(&fixture.player.shared, rejoin_serial, first);
            let (unbind_serial, session_id) = observe_unbind(&mut receiver).await;
            assert_eq!(session_id, PLAYER_SESSION);
            reply_unbind(&fixture.player.shared, unbind_serial, session_id);
            assert_eq!(task.await.unwrap(), ObservedRejoin::Unavailable);
            assert_eq!(
                fixture
                    .player
                    .shared
                    .domain
                    .battle
                    .active_battle_for_player(ACCOUNT),
                Some(fixture.active.clone())
            );
            assert!(
                !fixture
                    .player
                    .shared
                    .domain
                    .battle
                    .session_in_battle(PLAYER_SESSION)
            );
            assert_teammate_run_retained(&fixture);
            let blocked = fixture.player.handle_enter_scene(enter_request()).await;
            assert_eq!(
                (blocked.code, blocked.message.as_str()),
                (405, "player is in battle")
            );
            let teammate_blocked = fixture.teammate.handle_enter_scene(enter_request()).await;
            assert_eq!(
                (teammate_blocked.code, teammate_blocked.message.as_str()),
                (405, "player is in battle")
            );

            let task = spawn_rejoin(fixture.player.clone(), fixture.active.clone());
            let bind_serial = observe_bind(&mut receiver).await;
            reply_bind(
                &fixture.player.shared,
                bind_serial,
                PLAYER_SESSION,
                SERVICE_ID_BATTLE,
                INSTANCE,
            );
            let rejoin_serial = rejoin_inner_serial(&next_frame(&mut receiver).await);
            reply_rejoin(&fixture.player.shared, rejoin_serial, 0);
            assert_eq!(
                task.await.unwrap(),
                ObservedRejoin::Restored {
                    battle_id: BATTLE_ID,
                    room_id: ROOM_ID,
                    class_ids: fixture.active.class_ids.clone(),
                }
            );
            assert!(
                fixture
                    .player
                    .shared
                    .domain
                    .battle
                    .session_in_battle(PLAYER_SESSION)
            );
            assert_eq!(
                fixture
                    .player
                    .shared
                    .domain
                    .battle
                    .active_battle_for_player(ACCOUNT),
                Some(fixture.active.clone())
            );
            assert!(receiver.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn authoritative_rejoin_codes_1_2_3_release_only_this_player_and_allow_town_enter() {
        for code in [1, 2, 3] {
            let held = hold_after_rejoin_rpc().await;
            reply_rejoin(&held.fixture.player.shared, held.rejoin_serial, code);
            let (fixture, outcome) = complete_after_reply(held, true).await;
            assert_eq!(outcome, ObservedRejoin::Stale);
            assert_eq!(
                fixture
                    .player
                    .shared
                    .domain
                    .battle
                    .active_battle_for_player(ACCOUNT),
                None
            );
            assert!(
                !fixture
                    .player
                    .shared
                    .domain
                    .battle
                    .session_in_battle(PLAYER_SESSION)
            );
            assert_teammate_run_retained(&fixture);
            let teammate_blocked = fixture.teammate.handle_enter_scene(enter_request()).await;
            assert_eq!(
                (teammate_blocked.code, teammate_blocked.message.as_str()),
                (405, "player is in battle")
            );
            assert_town_enter_request_emitted(fixture.player.clone()).await;
        }
    }

    #[tokio::test]
    async fn rejoin_transport_and_nonterminal_codes_keep_active_battle() {
        let fixture = duel_fixture().await;
        let outcome = fixture
            .player
            .rejoin_active_battle(ACCOUNT, fixture.active.clone())
            .await;
        assert!(outcome.is_unavailable());
        assert_eq!(
            fixture
                .player
                .shared
                .domain
                .battle
                .active_battle_for_player(ACCOUNT),
            Some(fixture.active.clone())
        );

        let fixture = duel_fixture().await;
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        fixture.player.shared.session.set_gateway_tx(sender);
        let task = spawn_rejoin(fixture.player.clone(), fixture.active.clone());
        let bind_serial = observe_bind(&mut receiver).await;
        reply_bind(
            &fixture.player.shared,
            bind_serial,
            PLAYER_SESSION,
            SERVICE_ID_BATTLE,
            INSTANCE,
        );
        let rejoin_serial = rejoin_inner_serial(&next_frame(&mut receiver).await);
        reply_from_battle(
            &fixture.player.shared,
            rejoin_serial,
            MessageType::GameDuelInviteResp(protocol::game::DuelInviteResp {
                code: -1,
                message: "unexpected".into(),
            }),
        );
        let (unbind_serial, session_id) = observe_unbind(&mut receiver).await;
        reply_unbind(&fixture.player.shared, unbind_serial, session_id);
        assert_eq!(task.await.unwrap(), ObservedRejoin::Unavailable);
        assert_eq!(
            fixture
                .player
                .shared
                .domain
                .battle
                .active_battle_for_player(ACCOUNT),
            Some(fixture.active.clone())
        );
        assert!(
            !fixture
                .player
                .shared
                .domain
                .battle
                .session_in_battle(PLAYER_SESSION)
        );
        assert_teammate_run_retained(&fixture);
    }

    #[tokio::test]
    async fn held_code_0_after_result_does_not_resurrect() {
        let mut held = hold_after_rejoin_rpc().await;
        let shared = held.fixture.player.shared.clone();
        let result_task = tokio::spawn(async move {
            shared
                .on_server_push(
                    ServerSource::new(SERVICE_ID_BATTLE, INSTANCE as i32),
                    MessageType::BattleInternalBattleResultReq(duel_result()),
                )
                .await
                .unwrap();
        });
        let (serial, session_id) = observe_unbind(&mut held.receiver).await;
        assert_eq!(session_id, TEAMMATE_SESSION);
        reply_unbind(&held.fixture.player.shared, serial, session_id);
        result_task.await.unwrap();
        assert_eq!(
            held.fixture
                .player
                .shared
                .domain
                .battle
                .active_battle_for_player(ACCOUNT),
            None
        );
        assert!(
            held.fixture
                .player
                .shared
                .domain
                .battle
                .active_battles
                .lock()
                .unwrap()
                .is_empty()
        );
        reply_rejoin(&held.fixture.player.shared, held.rejoin_serial, 0);
        let (fixture, outcome) = complete_after_reply(held, true).await;
        assert_eq!(outcome, ObservedRejoin::Stale);
        assert_eq!(
            fixture
                .player
                .shared
                .domain
                .battle
                .active_battle_for_player(ACCOUNT),
            None
        );
        assert!(
            !fixture
                .player
                .shared
                .domain
                .battle
                .session_in_battle(PLAYER_SESSION)
        );
        assert_town_enter_request_emitted(fixture.player.clone()).await;
    }

    #[tokio::test]
    async fn held_code_0_after_target_instance_offline_online_does_not_resurrect() {
        let mut held = hold_after_rejoin_rpc().await;
        held.fixture
            .player
            .shared
            .on_server_offline(SERVICE_ID_BATTLE, INSTANCE);
        drain_observed(&mut held.receiver);
        held.fixture
            .player
            .shared
            .on_server_online(SERVICE_ID_BATTLE, INSTANCE);
        assert_eq!(
            held.fixture
                .player
                .shared
                .domain
                .battle
                .active_battle_for_player(ACCOUNT),
            None
        );
        reply_rejoin(&held.fixture.player.shared, held.rejoin_serial, 0);
        let (fixture, outcome) = complete_after_reply(held, false).await;
        assert_eq!(outcome, ObservedRejoin::Stale);
        assert_eq!(
            fixture
                .player
                .shared
                .domain
                .battle
                .active_battle_for_player(ACCOUNT),
            None
        );
        assert!(
            !fixture
                .player
                .shared
                .domain
                .battle
                .session_in_battle(PLAYER_SESSION)
        );
        assert_town_enter_request_emitted(fixture.player.clone()).await;
    }

    #[tokio::test]
    async fn other_instance_epoch_change_rejects_late_reply_without_clearing_battle() {
        let held = hold_after_rejoin_rpc().await;
        held.fixture
            .player
            .shared
            .on_server_online(SERVICE_ID_BATTLE, OTHER_INSTANCE);
        reply_rejoin(&held.fixture.player.shared, held.rejoin_serial, 0);
        let (fixture, outcome) = complete_after_reply(held, true).await;
        assert_eq!(outcome, ObservedRejoin::Unavailable);
        assert_eq!(
            fixture
                .player
                .shared
                .domain
                .battle
                .active_battle_for_player(ACCOUNT),
            Some(fixture.active.clone())
        );
        assert!(
            !fixture
                .player
                .shared
                .domain
                .battle
                .session_in_battle(PLAYER_SESSION)
        );
        assert_teammate_run_retained(&fixture);
        let blocked = fixture.player.handle_enter_scene(enter_request()).await;
        assert_eq!(
            (blocked.code, blocked.message.as_str()),
            (405, "player is in battle")
        );
    }

    #[tokio::test]
    async fn replaced_login_old_rejoin_reply_does_not_bind_or_clear_new_owner() {
        let mut held = hold_after_rejoin_rpc().await;
        held.fixture
            .player
            .shared
            .bind_account(REPLACEMENT_SESSION, ACCOUNT)
            .await;
        drain_observed(&mut held.receiver);
        assert_eq!(
            held.fixture
                .player
                .shared
                .account
                .session_for_player(ACCOUNT),
            Some(REPLACEMENT_SESSION)
        );
        assert_eq!(
            held.fixture
                .player
                .shared
                .domain
                .battle
                .active_battle_for_player(ACCOUNT),
            Some(held.fixture.active.clone())
        );
        reply_rejoin(&held.fixture.player.shared, held.rejoin_serial, 0);
        let (fixture, outcome) = complete_after_reply(held, false).await;
        assert_eq!(outcome, ObservedRejoin::Unavailable);
        assert_eq!(
            fixture
                .player
                .shared
                .domain
                .battle
                .active_battle_for_player(ACCOUNT),
            Some(fixture.active.clone())
        );
        assert!(
            !fixture
                .player
                .shared
                .domain
                .battle
                .session_in_battle(PLAYER_SESSION)
        );
        assert!(
            !fixture
                .player
                .shared
                .domain
                .battle
                .session_in_battle(REPLACEMENT_SESSION)
        );
        assert_teammate_run_retained(&fixture);
    }

    #[tokio::test]
    async fn new_run_after_result_ignores_old_code_0_reply() {
        let mut held = hold_after_rejoin_rpc().await;
        let shared = held.fixture.player.shared.clone();
        let result_task = tokio::spawn(async move {
            shared
                .on_server_push(
                    ServerSource::new(SERVICE_ID_BATTLE, INSTANCE as i32),
                    MessageType::BattleInternalBattleResultReq(duel_result()),
                )
                .await
                .unwrap();
        });
        let (serial, session_id) = observe_unbind(&mut held.receiver).await;
        assert_eq!(session_id, TEAMMATE_SESSION);
        reply_unbind(&held.fixture.player.shared, serial, session_id);
        result_task.await.unwrap();

        let new_active = ActivePlayerBattle {
            duel_seat: active_for(CHARACTER).duel_seat,
            battle_id: 8,
            battle_instance_id: INSTANCE,
            room_id: ROOM_ID,
            character_id: CHARACTER,
            class_ids: vec![1, 2],
        };
        held.fixture.player.shared.domain.battle.register_battle(
            8,
            BattleRecord {
                battle_instance_id: INSTANCE,
                player_ids: vec![ACCOUNT, TEAMMATE],
            },
        );
        held.fixture
            .player
            .shared
            .domain
            .battle
            .bind_player_battle(ACCOUNT, new_active.clone());
        held.fixture.player.shared.domain.battle.bind_player_battle(
            TEAMMATE,
            ActivePlayerBattle {
                character_id: TEAMMATE_CHARACTER,
                duel_seat: active_for(TEAMMATE_CHARACTER).duel_seat,
                ..new_active.clone()
            },
        );
        held.fixture
            .player
            .shared
            .domain
            .battle
            .bind_battle_session(TEAMMATE_SESSION, 8, INSTANCE);

        reply_rejoin(&held.fixture.player.shared, held.rejoin_serial, 0);
        let (fixture, outcome) = complete_after_reply(held, false).await;
        assert_eq!(outcome, ObservedRejoin::Unavailable);
        assert_eq!(
            fixture
                .player
                .shared
                .domain
                .battle
                .active_battle_for_player(ACCOUNT),
            Some(new_active)
        );
        assert!(
            !fixture
                .player
                .shared
                .domain
                .battle
                .session_in_battle(PLAYER_SESSION)
        );
        assert!(
            fixture
                .player
                .shared
                .domain
                .battle
                .session_in_battle(TEAMMATE_SESSION)
        );
        assert!(
            fixture
                .player
                .shared
                .domain
                .battle
                .active_battles
                .lock()
                .unwrap()
                .contains_key(&8)
        );
        assert!(
            !fixture
                .player
                .shared
                .domain
                .battle
                .active_battles
                .lock()
                .unwrap()
                .contains_key(&BATTLE_ID)
        );
    }

    #[tokio::test]
    async fn wrong_bind_echo_rejects_without_battle_rejoin_rpc() {
        for (session_id, service_id, instance_id) in [
            (PLAYER_SESSION + 1, SERVICE_ID_BATTLE, INSTANCE),
            (PLAYER_SESSION, SERVICE_ID_TOWN, INSTANCE),
            (PLAYER_SESSION, SERVICE_ID_BATTLE, OTHER_INSTANCE),
        ] {
            let fixture = duel_fixture().await;
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            fixture.player.shared.session.set_gateway_tx(sender);
            let task = spawn_rejoin(fixture.player.clone(), fixture.active.clone());
            let bind_serial = observe_bind(&mut receiver).await;
            reply_bind(
                &fixture.player.shared,
                bind_serial,
                session_id,
                service_id,
                instance_id,
            );
            assert_eq!(task.await.unwrap(), ObservedRejoin::Unavailable);
            assert!(
                receiver.try_recv().is_err(),
                "wrong bind echo must not send BattleRejoin"
            );
            assert_eq!(
                fixture
                    .player
                    .shared
                    .domain
                    .battle
                    .active_battle_for_player(ACCOUNT),
                Some(fixture.active.clone())
            );
            assert!(
                !fixture
                    .player
                    .shared
                    .domain
                    .battle
                    .session_in_battle(PLAYER_SESSION)
            );
            assert_teammate_run_retained(&fixture);
        }
    }

    #[tokio::test]
    async fn capture_requires_live_account_record_and_matching_run() {
        let pool = closed_pool().await;
        let shared = GameShared::new(
            pool,
            Arc::new(crate::tables::tests::sample_tables()),
            BackendSession::new(SERVICE_ID_GAME, 1),
        );
        let active = active_for(CHARACTER);
        shared.on_server_online(SERVICE_ID_BATTLE, INSTANCE);
        shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(ACCOUNT, PLAYER_SESSION);
        shared
            .domain
            .battle
            .bind_player_battle(ACCOUNT, active.clone());
        assert!(
            shared
                .capture_duel_rejoin_attempt(ACCOUNT, PLAYER_SESSION, &active)
                .is_none()
        );
        shared.domain.battle.register_battle(
            BATTLE_ID,
            BattleRecord {
                battle_instance_id: INSTANCE,
                player_ids: vec![ACCOUNT, TEAMMATE],
            },
        );
        assert!(
            shared
                .capture_duel_rejoin_attempt(ACCOUNT, PLAYER_SESSION, &active)
                .is_some()
        );
        shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(ACCOUNT, REPLACEMENT_SESSION);
        assert!(
            shared
                .capture_duel_rejoin_attempt(ACCOUNT, PLAYER_SESSION, &active)
                .is_none()
        );
    }

    #[tokio::test]
    async fn terminal_rejoin_requires_matching_unbind_ack() {
        let mut held = hold_after_rejoin_rpc().await;
        reply_rejoin(&held.fixture.player.shared, held.rejoin_serial, 1);
        let (serial, _) = observe_unbind(&mut held.receiver).await;
        reply_unbind(&held.fixture.player.shared, serial, TEAMMATE_SESSION);
        assert_eq!(held.task.await.unwrap(), ObservedRejoin::Unavailable);
        assert_teammate_run_retained(&held.fixture);
    }

    #[tokio::test]
    async fn rejoin_rejects_invalid_frozen_seat_before_bind() {
        for invalid in 0..8 {
            let mut f = duel_fixture().await;
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            f.player.shared.session.set_gateway_tx(sender);
            let seat = f.active.duel_seat.as_mut().unwrap();
            match invalid {
                0 => seat.player_id = TEAMMATE,
                1 => seat.character_id = TEAMMATE_CHARACTER,
                2 => seat.slot = None,
                3 => seat.current_weapon_id = None,
                4 => seat.skill_slots.clear(),
                5 => seat.profession_skill_authorization = None,
                6 => {
                    seat.profession_skill_authorization
                        .as_mut()
                        .unwrap()
                        .confirmed_rule_ids = vec![1, 1];
                }
                _ => f.active.duel_seat = None,
            }
            f.player
                .shared
                .domain
                .battle
                .bind_player_battle(ACCOUNT, f.active.clone());
            assert!(
                f.player
                    .rejoin_active_battle(ACCOUNT, f.active)
                    .await
                    .is_unavailable()
            );
            assert!(receiver.try_recv().is_err());
        }
    }
}
