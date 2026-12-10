use protocol::battle_internal::{BattleCancelReq, BattleCreateReq, BattleMode, BattleRejoinReq};
use protocol::game::*;
use protocol::gateway_internal::{BindServiceReq, UnbindServiceReq};
use protocol::message_map::MessageType;
use protocol::types::{BattlePlayerSpec, CharacterInfo, SkillSlotInfo};
use tracing::warn;

use crate::game_shared::{ActivePlayerBattle, BattleRecord, PendingDuel};
use crate::player::PlayerSessionDelegate;
use crate::player::town::town_appearance_from_character;
use crate::tables::{CharacterClassId, GameTables, ProfessionId};
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_BATTLE;

/// PVP 决斗房间 id（1v1 竞技场）。
const PVP_DUEL_ROOM_ID: i32 = 30002;

/// 与属性导入使用的养成上限一致（other_level_limit.lv_max）。
const MAX_HERO_LEVEL: i32 = 150;

/// 重连尝试的结果。
pub(crate) enum RejoinOutcome {
    /// 已接回战斗，客户端应直接进入战斗界面而不是城镇。
    Rejoined(BattleRejoinInfo),
    /// 战斗记录已过期（已结束 / 不存在），已丢弃，按普通选角进城镇。
    Stale,
    /// 基础设施暂时不可用（gateway / battle 服无响应），记录保留，本次按普通选角进城镇。
    Unavailable,
}

/// 选角时的重连决定：账号有进行中的战斗则必须选回参战角色并重连（忽略请求的角色），
/// 否则按请求选角。返回最终角色 id 与需要重连的战斗。
pub(crate) fn resolve_select_character(
    requested_character_id: i64,
    active: Option<ActivePlayerBattle>,
) -> (i64, Option<ActivePlayerBattle>) {
    match active {
        Some(battle) => (battle.character_id, Some(battle)),
        None => (requested_character_id, None),
    }
}

impl PlayerSessionDelegate {
    // ── 决斗 ───────────────────────────────────────────────

    pub(crate) async fn handle_duel_invite(&self, req: DuelInviteReq) -> DuelInviteResp {
        let Some(account_id) = self.account_id() else {
            return Self::duel_invite_error(401, "please login first");
        };
        let Some(character) = self.selected_character() else {
            return Self::duel_invite_error(402, "please select character first");
        };

        if req.target_player_id == account_id {
            return Self::duel_invite_error(403, "cannot duel yourself");
        }

        let target_session = {
            let sessions = self.shared.account_sessions.lock().unwrap();
            sessions.get(&req.target_player_id).copied()
        };
        let Some(target_session) = target_session else {
            return Self::duel_invite_error(404, "target player not online");
        };

        if self.shared.session_in_battle(self.session_id)
            || self.shared.session_in_battle(target_session)
        {
            return Self::duel_invite_error(405, "player already in battle");
        }
        if !self.shared.session_in_town(self.session_id)
            || !self.shared.session_in_town(target_session)
        {
            return Self::duel_invite_error(406, "both players must be in town");
        }
        self.expire_pending_duels();
        if self.shared.has_pending_duel_from(self.session_id) {
            return Self::duel_invite_error(407, "you already have a pending duel invite");
        }

        self.shared.add_pending_duel(PendingDuel {
            challenger_session: self.session_id,
            challenger_player_id: account_id,
            target_session,
            target_player_id: req.target_player_id,
            created_at: std::time::Instant::now(),
        });

        let push = MessageType::GameDuelInvitePush(DuelInvitePush {
            from_player_id: account_id,
            from_name: character.name.clone(),
            from_class_id: character.class_id,
        });
        self.shared.send_msg(&push, 0, target_session);

        DuelInviteResp {
            code: 0,
            message: String::new(),
        }
    }

    /// 作废过期邀请并通知挑战者（原因 2=邀请过期）。
    fn expire_pending_duels(&self) {
        for expired in self.shared.take_expired_duels(std::time::Instant::now()) {
            let push = MessageType::GameDuelEndPush(DuelEndPush {
                reason: 2,
                message: "duel invite expired".to_string(),
            });
            self.shared.send_msg(&push, 0, expired.challenger_session);
        }
    }

    /// 接受邀请时重新确认双方状态：邀请发出后任一方可能已下线、换号、进了战斗或离开城镇。
    fn recheck_duel_participants(&self, pending: &PendingDuel) -> Result<(), &'static str> {
        if self.account_id() != Some(pending.target_player_id) {
            return Err("duel invite is not for this player");
        }
        if self.shared.session_for_player(pending.challenger_player_id)
            != Some(pending.challenger_session)
        {
            return Err("challenger is no longer online");
        }
        for (session_id, player_id) in [
            (pending.challenger_session, pending.challenger_player_id),
            (pending.target_session, pending.target_player_id),
        ] {
            if self.shared.session_in_battle(session_id)
                || self.shared.active_battle_for_player(player_id).is_some()
            {
                return Err("player already in battle");
            }
            if !self.shared.session_in_town(session_id) {
                return Err("both players must be in town");
            }
        }
        Ok(())
    }

    pub(crate) async fn handle_duel_respond(&self, req: DuelRespondReq) -> DuelRespondResp {
        self.expire_pending_duels();
        let Some(pending) = self.shared.find_pending_duel_for_target(self.session_id) else {
            return Self::duel_respond_error(404, "no pending duel invite");
        };

        self.shared.remove_pending_duel(pending.challenger_session);

        if req.accept == 0 {
            let push = MessageType::GameDuelEndPush(DuelEndPush {
                reason: 1,
                message: "duel invite rejected".to_string(),
            });
            self.shared.send_msg(&push, 0, pending.challenger_session);
            return DuelRespondResp {
                code: 0,
                message: String::new(),
            };
        }

        // 双方在整个开战编排期间占用切换权，期间的进出城镇请求会被拒绝。
        let Some(_transition) = self
            .shared
            .try_begin_transition(&[pending.challenger_session, pending.target_session])
        else {
            self.notify_duel_failed(&pending, "player is changing scene");
            return Self::duel_respond_error(409, "player is changing scene");
        };

        if let Err(message) = self.recheck_duel_participants(&pending) {
            self.notify_duel_failed(&pending, message);
            return Self::duel_respond_error(405, message);
        }

        if let Err(message) = self.start_duel_battle(&pending).await {
            warn!(
                "duel battle start failed challenger={} target={}: {}",
                pending.challenger_session, pending.target_session, message
            );
            self.notify_duel_failed(&pending, &message);
            return Self::duel_respond_error(-1, &message);
        }

        DuelRespondResp {
            code: 0,
            message: String::new(),
        }
    }

    /// 原因 3=对方不在城镇/状态异常。
    fn notify_duel_failed(&self, pending: &PendingDuel, message: &str) {
        let push = MessageType::GameDuelEndPush(DuelEndPush {
            reason: 3,
            message: message.to_string(),
        });
        self.shared.send_msg(&push, 0, pending.challenger_session);
        self.shared.send_msg(&push, 0, pending.target_session);
    }

    async fn start_duel_battle(&self, pending: &PendingDuel) -> Result<(), String> {
        // 双方当前选中角色
        let challenger_char = self.character_for_session(pending.challenger_session)?;
        let target_char = self.character_for_session(pending.target_session)?;

        let players = build_duel_player_specs(
            &self.shared.tables,
            pending.challenger_session,
            pending.challenger_player_id,
            &challenger_char,
            pending.target_session,
            pending.target_player_id,
            &target_char,
        )?;
        let class_ids = class_ids_by_slot(&players);

        let battle_id = self
            .shared
            .next_battle_id()
            .await
            .map_err(|e| format!("allocate battle id failed: {}", e))?;
        let random_seed = self.shared.next_random_seed();

        let create_req = MessageType::BattleInternalBattleCreateReq(BattleCreateReq {
            battle_id,
            room_id: PVP_DUEL_ROOM_ID,
            random_seed,
            pvp: true,
            players,
            mode: BattleMode::Duel as i32,
            copy_id: 0,
            party_dungeon_id: 0,
        });

        let create_resp = match self
            .shared
            .request_server(ServerSource::any_instance(SERVICE_ID_BATTLE), create_req)
            .await
        {
            Ok(MessageType::BattleInternalBattleCreateResp(resp)) => resp,
            Ok(_) => return Err("invalid battle create response".to_string()),
            Err(err) => return Err(format!("battle server unavailable: {}", err)),
        };

        if create_resp.code != 0 {
            return Err(if create_resp.message.is_empty() {
                "battle create failed".to_string()
            } else {
                create_resp.message
            });
        }
        let battle_instance_id = create_resp.battle_instance_id;

        // 先登记战斗与参战玩家，结果推送据此校验；后续任何一步失败都整体回滚。
        self.shared.register_battle(
            battle_id,
            BattleRecord {
                battle_instance_id,
                player_ids: vec![pending.challenger_player_id, pending.target_player_id],
            },
        );
        // 按 player_id 记录进行中的战斗：session 掉线后仍可据此重连。
        for (player_id, character) in [
            (pending.challenger_player_id, &challenger_char),
            (pending.target_player_id, &target_char),
        ] {
            self.shared.bind_player_battle(
                player_id,
                ActivePlayerBattle {
                    battle_id,
                    battle_instance_id,
                    room_id: PVP_DUEL_ROOM_ID,
                    character_id: character.character_id,
                    class_ids: class_ids.clone(),
                },
            );
        }

        // 失败时先撤销同一实例上的房间，避免留下会话路由阻止下一次决斗。
        let mut bound_sessions = Vec::with_capacity(2);
        for session_id in [pending.challenger_session, pending.target_session] {
            if let Err(err) = self
                .bind_battle_service(session_id, battle_instance_id)
                .await
            {
                self.rollback_duel_battle(battle_id, battle_instance_id, &bound_sessions)
                    .await;
                return Err(err);
            }
            self.shared
                .bind_battle_session(session_id, battle_id, battle_instance_id);
            bound_sessions.push(session_id);
        }

        // 双方离开城镇
        for session_id in [pending.challenger_session, pending.target_session] {
            if !self.leave_town_for_session(session_id).await {
                self.rollback_duel_battle(battle_id, battle_instance_id, &bound_sessions)
                    .await;
                return Err(format!(
                    "session {} failed to leave town scene for duel",
                    session_id
                ));
            }
        }

        // 按 session 下发 DuelStartPush（各自对手信息）
        for (session_id, opponent_player_id, opponent_name) in [
            (
                pending.challenger_session,
                pending.target_player_id,
                target_char.name.clone(),
            ),
            (
                pending.target_session,
                pending.challenger_player_id,
                challenger_char.name.clone(),
            ),
        ] {
            let push = MessageType::GameDuelStartPush(DuelStartPush {
                battle_id,
                room_id: PVP_DUEL_ROOM_ID,
                opponent_player_id,
                opponent_name,
                class_ids: class_ids.clone(),
            });
            self.shared.send_msg(&push, 0, session_id);
        }

        Ok(())
    }

    async fn rollback_duel_battle(
        &self,
        battle_id: u32,
        battle_instance_id: u32,
        bound_sessions: &[u32],
    ) {
        let cancel = MessageType::BattleInternalBattleCancelReq(BattleCancelReq { battle_id });
        match self
            .shared
            .request_server(
                ServerSource::new(SERVICE_ID_BATTLE, battle_instance_id as i32),
                cancel,
            )
            .await
        {
            // 房间可能已因等待超时清理；不存在与撤销成功有相同的回滚后置条件。
            Ok(MessageType::BattleInternalBattleCancelResp(resp)) if matches!(resp.code, 0 | 1) => {
            }
            Ok(MessageType::BattleInternalBattleCancelResp(resp)) => warn!(
                "cancel duel battle failed battle={} instance={} code={}",
                battle_id, battle_instance_id, resp.code
            ),
            Ok(_) => warn!(
                "invalid battle cancel response battle={} instance={}",
                battle_id, battle_instance_id
            ),
            Err(err) => warn!(
                "cancel duel battle failed battle={} instance={}: {}",
                battle_id, battle_instance_id, err
            ),
        }

        for &session_id in bound_sessions {
            self.unbind_battle_service(session_id).await;
            self.shared.clear_battle_session(session_id);
        }
        self.shared.unregister_battle(battle_id);
    }

    /// 请求 gateway 把会话绑定到指定 battle 实例（后续 20000–29999 的客户端消息据此路由）。
    pub(super) async fn bind_battle_service(
        &self,
        session_id: u32,
        battle_instance_id: u32,
    ) -> Result<(), String> {
        let bind_resp = self
            .shared
            .request_gateway(MessageType::GatewayInternalBindServiceReq(BindServiceReq {
                session_id,
                service_id: SERVICE_ID_BATTLE,
                target_instance_id: battle_instance_id as i32,
            }))
            .await
            .map_err(|e| format!("bind battle service failed: {}", e))?;

        let code = match bind_resp {
            MessageType::GatewayInternalBindServiceResp(resp) => resp.code,
            _ => return Err("invalid bind service response".to_string()),
        };
        if code != 0 {
            return Err(format!("bind battle service rejected: code={}", code));
        }
        Ok(())
    }

    async fn unbind_battle_service(&self, session_id: u32) {
        let unbind = MessageType::GatewayInternalUnbindServiceReq(UnbindServiceReq {
            session_id,
            service_id: SERVICE_ID_BATTLE,
        });
        if let Err(err) = self.shared.request_gateway(unbind).await {
            warn!(
                "unbind battle service failed session={}: {}",
                session_id, err
            );
        }
    }

    /// 选角时账号仍在进行中的战斗里：把本 session 重新接回 battle 实例。
    ///
    /// 顺序：先 gateway 绑定（失败无副作用）→ 再通知 battle 改绑槽位（失败则回滚绑定）→ 最后记录 session 绑定。
    /// 开始参数与快照不在这里推：客户端此刻还没进入战斗界面，推送会丢；
    /// 客户端进入战斗界面后发 `BattleReadyReq`，battle 服在 Running 状态下补发 `BattleStartPush` + `BattleSnapshotPush`。
    pub(crate) async fn rejoin_active_battle(
        &self,
        account_id: i64,
        active: ActivePlayerBattle,
    ) -> RejoinOutcome {
        if let Err(err) = self
            .bind_battle_service(self.session_id, active.battle_instance_id)
            .await
        {
            warn!(
                "rejoin battle={} player={}: {}",
                active.battle_id, account_id, err
            );
            return RejoinOutcome::Unavailable;
        }

        let rejoin_req = MessageType::BattleInternalBattleRejoinReq(BattleRejoinReq {
            battle_id: active.battle_id,
            player_id: account_id,
            session_id: self.session_id,
        });
        let resp = match self
            .shared
            .request_server(
                ServerSource::new(SERVICE_ID_BATTLE, active.battle_instance_id as i32),
                rejoin_req,
            )
            .await
        {
            Ok(MessageType::BattleInternalBattleRejoinResp(resp)) => resp,
            Ok(_) => {
                warn!("unexpected battle rejoin response type");
                self.unbind_battle_service(self.session_id).await;
                return RejoinOutcome::Unavailable;
            }
            Err(err) => {
                warn!("battle rejoin request failed: {}", err);
                self.unbind_battle_service(self.session_id).await;
                return RejoinOutcome::Unavailable;
            }
        };
        if resp.code != 0 {
            warn!(
                "battle {} rejected rejoin of player {}: code={} message={}",
                active.battle_id, account_id, resp.code, resp.message
            );
            self.unbind_battle_service(self.session_id).await;
            // 战斗已不存在 / 已结束 / 玩家不在其中：记录已过期，丢弃后正常进城镇。
            self.shared
                .clear_player_battle(account_id, active.battle_id);
            return RejoinOutcome::Stale;
        }

        self.shared.bind_battle_session(
            self.session_id,
            active.battle_id,
            active.battle_instance_id,
        );
        RejoinOutcome::Rejoined(BattleRejoinInfo {
            battle_id: active.battle_id,
            room_id: active.room_id,
            class_ids: active.class_ids,
        })
    }

    fn character_for_session(
        &self,
        session_id: u32,
    ) -> Result<protocol::types::CharacterInfo, String> {
        if session_id == self.session_id {
            return self
                .selected_character()
                .ok_or_else(|| "no selected character".to_string());
        }
        self.shared
            .character_for_session(session_id)
            .ok_or_else(|| "opponent has no selected character".to_string())
    }

    async fn leave_town_for_session(&self, session_id: u32) -> bool {
        if session_id == self.session_id {
            return self.leave_town_scene(true).await;
        }
        self.shared.leave_town_for_session(session_id).await
    }

    fn duel_invite_error(code: i32, message: &str) -> DuelInviteResp {
        DuelInviteResp {
            code,
            message: message.to_string(),
        }
    }

    fn duel_respond_error(code: i32, message: &str) -> DuelRespondResp {
        DuelRespondResp {
            code,
            message: message.to_string(),
        }
    }
}

/// 全部参战者职业 id，按槽位升序（下标即 slot）。
fn class_ids_by_slot(players: &[BattlePlayerSpec]) -> Vec<i32> {
    let mut sorted: Vec<&BattlePlayerSpec> = players.iter().collect();
    sorted.sort_by_key(|p| p.slot);
    sorted.into_iter().map(|p| p.class_id).collect()
}

/// 构造 1v1 决斗的玩家描述：挑战者槽位 0（阵营 2=Our），目标槽位 1（阵营 8=Enemy）。
/// 双方必须分属互相敌对的阵营位（Our / Enemy），中立阵营的特效无法命中，战斗世界引导会拒绝。
fn build_duel_player_specs(
    tables: &GameTables,
    challenger_session: u32,
    challenger_player_id: i64,
    challenger: &CharacterInfo,
    target_session: u32,
    target_player_id: i64,
    target: &CharacterInfo,
) -> Result<Vec<BattlePlayerSpec>, String> {
    Ok(vec![
        battle_player_spec(
            tables,
            challenger_session,
            challenger_player_id,
            challenger,
            0,
            2,
        )?,
        battle_player_spec(tables, target_session, target_player_id, target, 1, 8)?,
    ])
}

pub(super) fn battle_player_spec(
    tables: &GameTables,
    session_id: u32,
    player_id: i64,
    character: &CharacterInfo,
    slot: i32,
    camp: i32,
) -> Result<BattlePlayerSpec, String> {
    if !(1..=MAX_HERO_LEVEL).contains(&character.level) {
        warn!(
            character_id = character.character_id,
            level = character.level,
            "battle player level is outside the supported range"
        );
        return Err(format!("hero level must be in 1..={MAX_HERO_LEVEL}"));
    }
    let profession = ProfessionId(character.profession_id);
    tables
        .validate_profession(CharacterClassId(character.class_id), profession)
        .map_err(|err| err.message().to_string())?;
    Ok(BattlePlayerSpec {
        session_id,
        player_id,
        character_id: character.character_id,
        name: character.name.clone(),
        class_id: character.class_id,
        slot,
        camp,
        level: character.level,
        appearance: Some(town_appearance_from_character(character)),
        profession_id: profession.0,
        hotbar: battle_hotbar(tables, profession, &character.skill_slots)?,
        click_run_mode: 0,
    })
}

/// 进战斗的装配栏：有保存记录则用保存的（空栏位不下发）；从未保存过则用职业的默认装配。
/// 保存记录里只有空栏位时也是玩家的选择，按空装配下发，不回退默认装配。
fn battle_hotbar(
    tables: &GameTables,
    profession: crate::tables::ProfessionId,
    saved: &[SkillSlotInfo],
) -> Result<Vec<SkillSlotInfo>, String> {
    if saved.is_empty() {
        return tables
            .default_hotbar(profession)
            .map(<[SkillSlotInfo]>::to_vec)
            .ok_or_else(|| format!("profession {} has no default loadout", profession.0));
    }
    Ok(saved.iter().filter(|s| s.leaf_id != 0).cloned().collect())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use backend_framework::codec::{BackendFrame, encode_frame, try_extract_frame};
    use backend_framework::service_id::SERVICE_ID_GAME;
    use backend_framework::session::BackendSession;
    use backend_framework::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};
    use bytes::BytesMut;
    use protocol::battle_internal::BattleCancelResp;
    use protocol::gateway_internal::{ForwardToServerReq, UnbindServiceResp};
    use protocol::message_map::{decode_message, encode_message};
    use sqlx::postgres::PgPoolOptions;

    use super::*;

    fn tables() -> GameTables {
        crate::tables::tests::sample_tables()
    }

    fn character(id: i64, name: &str, class_id: i32, level: i32) -> protocol::types::CharacterInfo {
        protocol::types::CharacterInfo {
            character_id: id,
            name: name.to_string(),
            class_id,
            profession_id: tables()
                .base_profession(CharacterClassId(class_id))
                .map_or(0, |id| id.0),
            level,
            ..Default::default()
        }
    }

    fn active(battle_id: u32, character_id: i64) -> ActivePlayerBattle {
        ActivePlayerBattle {
            battle_id,
            battle_instance_id: 1,
            room_id: PVP_DUEL_ROOM_ID,
            character_id,
            class_ids: vec![2, 4],
        }
    }

    fn rollback_shared() -> Arc<crate::game_shared::GameShared> {
        let shared = crate::game_shared::GameShared::new(
            PgPoolOptions::new()
                .connect_lazy("postgres://test:test@127.0.0.1/test")
                .unwrap(),
            Arc::new(tables()),
            BackendSession::new(SERVICE_ID_GAME, 1),
        );
        shared.register_battle(
            9,
            BattleRecord {
                battle_instance_id: 1,
                player_ids: vec![100, 200],
            },
        );
        shared.bind_player_battle(100, active(9, 11));
        shared.bind_player_battle(200, active(9, 22));
        shared.bind_battle_session(7, 9, 1);
        shared.bind_battle_session(8, 9, 1);
        shared
    }

    fn rpc_response(serial: i32, message: MessageType) -> BackendFrame {
        let (msg_id, payload) = encode_message(&message).unwrap();
        BackendFrame {
            cmd: BACKEND_CMD_CONTROL,
            msg_id: msg_id as u16,
            serial: -serial,
            session_id: 0,
            payload: payload.into(),
        }
    }

    #[tokio::test]
    async fn duel_rollback_cancels_owner_before_unbinding_and_clearing_records() {
        // 成功、不存在、拒绝和错误响应都必须继续清理本地状态。
        let responses = [0, 1, 2, 3, 4]
            .map(|code| MessageType::BattleInternalBattleCancelResp(BattleCancelResp { code }));
        for response in responses
            .into_iter()
            .chain([MessageType::GameDuelRespondResp(DuelRespondResp {
                code: -1,
                message: "unexpected response".to_string(),
            })])
        {
            let shared = rollback_shared();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            shared.session.set_gateway_tx(tx);
            let player = PlayerSessionDelegate::new(8, shared.clone());
            let rollback = tokio::spawn(async move {
                player.rollback_duel_battle(9, 1, &[7, 8]).await;
            });

            let frame = try_extract_frame(&mut BytesMut::from(rx.recv().await.unwrap().as_ref()))
                .unwrap()
                .unwrap();
            let MessageType::GatewayInternalForwardToServerReq(forward) =
                decode_message(frame.msg_id as u32, &frame.payload).unwrap()
            else {
                panic!("expected cancel forwarded to battle server");
            };
            assert_eq!(
                (forward.target_service_id, forward.target_instance_id),
                (SERVICE_ID_BATTLE, 1)
            );
            let cancel = try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
                .unwrap()
                .unwrap();
            assert!(matches!(
                decode_message(cancel.msg_id as u32, &cancel.payload).unwrap(),
                MessageType::BattleInternalBattleCancelReq(req) if req.battle_id == 9
            ));
            assert!(shared.session_in_battle(7) && shared.session_in_battle(8));
            assert_eq!(shared.active_battle_for_player(100), Some(active(9, 11)));
            assert!(
                rx.try_recv().is_err(),
                "local rollback waits for cancellation"
            );

            let response = rpc_response(cancel.serial, response);
            let forwarded = MessageType::GatewayInternalForwardToServerReq(ForwardToServerReq {
                target_service_id: SERVICE_ID_GAME,
                target_instance_id: 1,
                source_service_id: SERVICE_ID_BATTLE,
                source_instance_id: 1,
                payload: encode_frame(
                    BACKEND_CMD_BUSINESS,
                    response.msg_id,
                    response.serial,
                    0,
                    &response.payload,
                )
                .to_vec(),
            });
            let mut outer = rpc_response(0, forwarded);
            outer.serial = 0;
            shared.session.handle_control_frame(outer);

            for session_id in [7, 8] {
                let frame =
                    try_extract_frame(&mut BytesMut::from(rx.recv().await.unwrap().as_ref()))
                        .unwrap()
                        .unwrap();
                assert!(matches!(
                    decode_message(frame.msg_id as u32, &frame.payload).unwrap(),
                    MessageType::GatewayInternalUnbindServiceReq(req)
                        if req.session_id == session_id && req.service_id == SERVICE_ID_BATTLE
                ));
                shared.session.handle_control_frame(rpc_response(
                    frame.serial,
                    MessageType::GatewayInternalUnbindServiceResp(UnbindServiceResp {
                        session_id,
                        service_id: SERVICE_ID_BATTLE,
                        code: 0,
                        message: String::new(),
                    }),
                ));
            }
            rollback.await.unwrap();
            assert!(!shared.session_in_battle(7) && !shared.session_in_battle(8));
            assert_eq!(shared.active_battle_for_player(100), None);
            assert_eq!(shared.active_battle_for_player(200), None);
        }
    }

    #[tokio::test]
    async fn duel_rollback_continues_when_cancel_cannot_be_sent() {
        let shared = rollback_shared();
        let player = PlayerSessionDelegate::new(8, shared.clone());
        player.rollback_duel_battle(9, 1, &[7, 8]).await;
        assert!(!shared.session_in_battle(7) && !shared.session_in_battle(8));
        assert_eq!(shared.active_battle_for_player(100), None);
        assert_eq!(shared.active_battle_for_player(200), None);
    }

    #[test]
    fn select_character_without_active_battle_keeps_requested_character() {
        let (character_id, rejoin) = resolve_select_character(7, None);
        assert_eq!(character_id, 7);
        assert!(rejoin.is_none());
    }

    #[test]
    fn select_character_in_active_battle_rejoins_with_battle_character() {
        let battle = active(9, 11);
        let (character_id, rejoin) = resolve_select_character(7, Some(battle.clone()));
        assert_eq!(
            character_id, 11,
            "must select the character that is in the battle"
        );
        assert_eq!(rejoin, Some(battle));
    }

    #[test]
    fn duel_specs_carry_each_players_appearance() {
        let mut challenger = character(11, "Alice", 2, 42);
        challenger.active_pet_id = 17102;
        challenger.armament_appearance_id = 55;
        challenger.fashions.push(protocol::types::FashionInfo {
            position: 2,
            config_id: 900,
            worn: true,
            ..Default::default()
        });
        challenger.fashions.push(protocol::types::FashionInfo {
            position: 3,
            config_id: 901,
            worn: false,
            ..Default::default()
        });
        let target = character(22, "Bob", 4, 37);

        let specs =
            build_duel_player_specs(&tables(), 100, 1000, &challenger, 200, 2000, &target).unwrap();

        let a = specs[0].appearance.as_ref().expect("challenger appearance");
        assert_eq!(a.class_id, 2);
        assert_eq!(a.name, "Alice");
        assert_eq!(a.pet_id, 17102);
        assert_eq!(a.armament_id, 55);
        assert_eq!(a.fashions.len(), 1, "only worn fashions are carried");
        assert_eq!((a.fashions[0].position, a.fashions[0].config_id), (2, 900));

        let b = specs[1].appearance.as_ref().expect("target appearance");
        assert_eq!(b.class_id, 4);
        assert_eq!(b.name, "Bob");
        assert!(b.fashions.is_empty());
    }

    #[test]
    fn duel_player_specs_assign_slots_camps_and_attributes() {
        let challenger = character(11, "Alice", 2, 42);
        let target = character(22, "Bob", 4, 37);

        let specs =
            build_duel_player_specs(&tables(), 100, 1000, &challenger, 200, 2000, &target).unwrap();

        assert_eq!(specs.len(), 2);
        assert_eq!(class_ids_by_slot(&specs), vec![2, 4]);

        assert_eq!(specs[0].session_id, 100);
        assert_eq!(specs[0].player_id, 1000);
        assert_eq!(specs[0].character_id, 11);
        assert_eq!(specs[0].name, "Alice");
        assert_eq!(specs[0].class_id, 2);
        assert_eq!(specs[0].slot, 0);
        assert_eq!(specs[0].camp, 2);
        assert_ne!(specs[0].camp, specs[1].camp);
        assert_eq!(specs[0].level, 42);

        assert_eq!(specs[1].session_id, 200);
        assert_eq!(specs[1].player_id, 2000);
        assert_eq!(specs[1].character_id, 22);
        assert_eq!(specs[1].name, "Bob");
        assert_eq!(specs[1].class_id, 4);
        assert_eq!(specs[1].slot, 1);
        assert_eq!(specs[1].camp, 8);
        assert_eq!(specs[1].level, 37);
    }

    #[test]
    fn duel_specs_validate_both_players_level_boundaries() {
        let tables = tables();
        let challenger = character(11, "Alice", 2, 1);
        let target = character(22, "Bob", 4, MAX_HERO_LEVEL);
        assert!(
            build_duel_player_specs(&tables, 100, 1000, &challenger, 200, 2000, &target).is_ok()
        );
        for invalid in [i32::MIN, -1, 0, MAX_HERO_LEVEL + 1, i32::MAX] {
            let mut bad_challenger = challenger.clone();
            bad_challenger.level = invalid;
            let mut bad_target = target.clone();
            bad_target.level = invalid;
            for result in [
                build_duel_player_specs(&tables, 100, 1000, &bad_challenger, 200, 2000, &target),
                build_duel_player_specs(&tables, 100, 1000, &challenger, 200, 2000, &bad_target),
            ] {
                assert_eq!(result.unwrap_err(), "hero level must be in 1..=150");
            }
        }
    }

    fn slot(slot: i32, leaf_id: i32) -> SkillSlotInfo {
        SkillSlotInfo { slot, leaf_id }
    }

    #[test]
    fn duel_specs_use_current_profession_and_default_loadout_when_nothing_saved() {
        let challenger = character(11, "Alice", 2, 42);
        let target = character(22, "Bob", 4, 37);

        let specs =
            build_duel_player_specs(&tables(), 100, 1000, &challenger, 200, 2000, &target).unwrap();

        assert_eq!(specs[0].profession_id, 2);
        assert_eq!(specs[0].hotbar, vec![slot(2, 200)]);
        assert_eq!(specs[1].profession_id, 4);
        assert_eq!(
            specs[1].hotbar,
            vec![slot(1, 400), slot(2, 401), slot(3, 402)]
        );
    }

    #[test]
    fn duel_specs_use_saved_hotbar_without_empty_slots() {
        let mut challenger = character(11, "Alice", 1, 42);
        challenger.skill_slots = vec![slot(1, 0), slot(2, 900), slot(3, 0)];
        let mut target = character(22, "Bob", 4, 37);
        target.skill_slots = vec![slot(1, 0), slot(2, 0), slot(3, 0)];

        let specs =
            build_duel_player_specs(&tables(), 100, 1000, &challenger, 200, 2000, &target).unwrap();

        assert_eq!(specs[0].profession_id, 1);
        assert_eq!(specs[0].hotbar, vec![slot(2, 900)]);
        assert!(
            specs[1].hotbar.is_empty(),
            "an all-empty saved hotbar stays empty"
        );
    }

    #[test]
    fn duel_specs_reject_unknown_or_cross_class_professions() {
        let tables = tables();
        let mut challenger = character(11, "Alice", 1, 42);
        let target = character(22, "Bob", 4, 37);

        challenger.profession_id = 999;
        assert!(
            build_duel_player_specs(&tables, 100, 1000, &challenger, 200, 2000, &target).is_err()
        );

        challenger.profession_id = 2;
        assert!(
            build_duel_player_specs(&tables, 100, 1000, &challenger, 200, 2000, &target).is_err()
        );
    }

    #[test]
    fn duel_specs_use_configured_advanced_profession_and_its_loadout() {
        let mut challenger = character(11, "Alice", 1, 42);
        challenger.profession_id = 12;

        let specs = build_duel_player_specs(
            &tables(),
            100,
            1000,
            &challenger,
            200,
            2000,
            &character(22, "Bob", 4, 37),
        )
        .unwrap();

        assert_eq!(specs[0].profession_id, 12);
        assert_eq!(specs[0].hotbar, vec![slot(2, 1200)]);
    }

    #[test]
    fn duel_specs_reject_class_without_base_profession() {
        let challenger = character(11, "Alice", 3, 42);
        let target = character(22, "Bob", 4, 37);

        assert!(
            build_duel_player_specs(&tables(), 100, 1000, &challenger, 200, 2000, &target).is_err()
        );
    }
}
