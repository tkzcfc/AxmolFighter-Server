use protocol::battle_internal::{BattleCreateReq, BattleCreateResp, BattleMode, BattleRejoinReq};
use protocol::game::*;
use protocol::gateway_internal::{BindServiceReq, UnbindServiceReq};
use protocol::message_map::MessageType;
use protocol::types::CharacterInfo;
use tracing::warn;

use crate::domain::battle::ActivePlayerBattle;
use crate::domain::duel::PendingDuel;
use crate::domain::rejoin::RejoinOutcome;
use crate::game_shared::DuelRejoinDecision;
use crate::player::PlayerSessionDelegate;
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_BATTLE;

use super::battle_spec::{build_duel_player_specs, class_ids_by_slot};

/// PVP 决斗房间 id（1v1 竞技场）。
const PVP_DUEL_ROOM_ID: i32 = 30002;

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

        let target_session = self.shared.account.session_for_player(req.target_player_id);
        let Some(target_session) = target_session else {
            return Self::duel_invite_error(404, "target player not online");
        };

        // 进行中的战斗按 player_id 保留：开战绑定窗口内尚无 session 路由，但已不可再邀。
        if self.shared.domain.battle.session_in_battle(self.session_id)
            || self.shared.domain.battle.session_in_battle(target_session)
            || self
                .shared
                .domain
                .battle
                .active_battle_for_player(account_id)
                .is_some()
            || self
                .shared
                .domain
                .battle
                .active_battle_for_player(req.target_player_id)
                .is_some()
        {
            return Self::duel_invite_error(405, "player already in battle");
        }
        if !self.shared.domain.town.session_in_town(self.session_id)
            || !self.shared.domain.town.session_in_town(target_session)
        {
            return Self::duel_invite_error(406, "both players must be in town");
        }
        self.expire_pending_duels();
        if self
            .shared
            .domain
            .duel
            .has_pending_duel_from(self.session_id)
        {
            return Self::duel_invite_error(407, "you already have a pending duel invite");
        }

        self.shared.domain.duel.add_pending_duel(PendingDuel {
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
        for expired in self
            .shared
            .domain
            .duel
            .take_expired_duels(std::time::Instant::now())
        {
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
        if self
            .shared
            .account
            .session_for_player(pending.challenger_player_id)
            != Some(pending.challenger_session)
        {
            return Err("challenger is no longer online");
        }
        for (session_id, player_id) in [
            (pending.challenger_session, pending.challenger_player_id),
            (pending.target_session, pending.target_player_id),
        ] {
            if self.shared.domain.battle.session_in_battle(session_id)
                || self
                    .shared
                    .domain
                    .battle
                    .active_battle_for_player(player_id)
                    .is_some()
            {
                return Err("player already in battle");
            }
            if !self.shared.domain.town.session_in_town(session_id) {
                return Err("both players must be in town");
            }
        }
        Ok(())
    }

    pub(crate) async fn handle_duel_respond(&self, req: DuelRespondReq) -> DuelRespondResp {
        self.expire_pending_duels();
        let Some(pending) = self
            .shared
            .domain
            .duel
            .find_pending_duel_for_target(self.session_id)
        else {
            return Self::duel_respond_error(404, "no pending duel invite");
        };

        self.shared
            .domain
            .duel
            .remove_pending_duel(pending.challenger_session);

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
            .account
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

        let epoch = self.shared.domain.battle.battle_enrollment_epoch();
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

        self.continue_duel_battle_after_create(
            pending,
            &challenger_char,
            &target_char,
            class_ids,
            battle_id,
            epoch,
            create_resp,
        )
        .await
    }

    /// Create 已成功之后的编排：登记战斗与参战玩家、gateway 绑定、离城、推送开战。
    async fn continue_duel_battle_after_create(
        &self,
        pending: &PendingDuel,
        challenger_char: &CharacterInfo,
        target_char: &CharacterInfo,
        class_ids: Vec<i32>,
        battle_id: u32,
        epoch: u128,
        create_resp: BattleCreateResp,
    ) -> Result<(), String> {
        let battle_instance_id = create_resp.battle_instance_id;

        if create_resp.battle_id != battle_id || i32::try_from(battle_instance_id).is_err() {
            return Err("invalid duel create identity".into());
        }
        let players = [challenger_char, target_char].map(|character| ActivePlayerBattle {
            battle_id,
            battle_instance_id,
            room_id: PVP_DUEL_ROOM_ID,
            character_id: character.character_id,
            class_ids: class_ids.clone(),
        });
        let Some(start) = self.shared.prepare_duel(epoch, pending, players) else {
            self.shared
                .cancel_created_duel(battle_id, battle_instance_id, epoch, None)
                .await;
            return Err("duel participants or instance changed during create".into());
        };

        // 失败时先撤销同一实例上的房间，避免留下会话路由阻止下一次决斗。
        let sessions = [pending.challenger_session, pending.target_session];
        for (slot, session_id) in sessions.into_iter().enumerate() {
            if let Err(err) = self
                .bind_battle_service(session_id, battle_instance_id)
                .await
            {
                start.rollback(Some(slot)).await;
                return Err(err);
            }
            if !start.commit_bind(slot) {
                start.rollback(Some(slot)).await;
                return Err("duel ownership changed during bind".into());
            }
        }

        // 双方离开城镇
        for session_id in sessions {
            if !self.leave_town_for_session(session_id).await {
                start.rollback(None).await;
                return Err(format!(
                    "session {} failed to leave town scene for duel",
                    session_id
                ));
            }
        }

        // 按 session 下发 DuelStartPush（各自对手信息）
        let pushes = [
            (pending.target_player_id, target_char.name.clone()),
            (pending.challenger_player_id, challenger_char.name.clone()),
        ]
        .map(|(opponent_player_id, opponent_name)| {
            MessageType::GameDuelStartPush(DuelStartPush {
                battle_id,
                room_id: PVP_DUEL_ROOM_ID,
                opponent_player_id,
                opponent_name,
                class_ids: class_ids.clone(),
            })
        });
        if !start.publish(pushes) {
            start.rollback(None).await;
            return Err("duel ownership changed before start".into());
        }

        Ok(())
    }

    /// 请求 gateway 把会话绑定到指定 battle 实例（后续 20000–29999 的客户端消息据此路由）。
    async fn bind_battle_service(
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

        match bind_resp {
            MessageType::GatewayInternalBindServiceResp(resp) if resp.code != 0 => {
                Err(format!("bind battle service rejected: code={}", resp.code))
            }
            MessageType::GatewayInternalBindServiceResp(resp)
                if resp.session_id == session_id
                    && resp.service_id == SERVICE_ID_BATTLE
                    && resp.instance_id == battle_instance_id =>
            {
                Ok(())
            }
            MessageType::GatewayInternalBindServiceResp(_) => {
                Err("bind battle service echo mismatch".to_string())
            }
            _ => Err("invalid bind service response".to_string()),
        }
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

    /// Gateway Unbind 没有 battle_id。仅在调用当下本 session 没有本地 battle 路由时，
    /// 才撤本次重连尝试留下的 Gateway 绑定。检查与 RPC 之间不是跨 await 原子：
    /// 路由仍可能在 await 中变化；本调用不扩展解绑协议。
    async fn unbind_rejoin_gateway_if_unrouted(&self) {
        if self.shared.domain.battle.session_in_battle(self.session_id) {
            return;
        }
        self.unbind_battle_service(self.session_id).await;
    }

    /// 选角时账号仍在进行中的战斗里：把本 session 重新接回 battle 实例。
    ///
    /// 顺序：先记下精确归属 → gateway 绑定（失败无本地副作用）→ 再通知 battle 改绑槽位 →
    /// 回复后在同一锁边界核对仍是同一 live 账号/玩家记录/BattleRecord 再绑定或只清本玩家。
    /// 开始参数与快照不在这里推：客户端此刻还没进入战斗界面，推送会丢；
    /// 客户端进入战斗界面后发 `BattleReadyReq`，battle 服在 Running 状态下补发 `BattleStartPush` + `BattleSnapshotPush`。
    pub(crate) async fn rejoin_active_battle(
        &self,
        account_id: i64,
        active: ActivePlayerBattle,
    ) -> RejoinOutcome {
        let Some(attempt) =
            self.shared
                .capture_duel_rejoin_attempt(account_id, self.session_id, &active)
        else {
            return if self
                .shared
                .domain
                .battle
                .active_battle_for_player(account_id)
                .is_none()
                && self.shared.account.session_for_player(account_id) == Some(self.session_id)
            {
                RejoinOutcome::Stale
            } else {
                RejoinOutcome::Unavailable
            };
        };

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
                self.unbind_rejoin_gateway_if_unrouted().await;
                return RejoinOutcome::Unavailable;
            }
            Err(err) => {
                warn!("battle rejoin request failed: {}", err);
                self.unbind_rejoin_gateway_if_unrouted().await;
                return RejoinOutcome::Unavailable;
            }
        };

        let decision = match resp.code {
            0 | 1 | 2 | 3 => self.shared.commit_duel_rejoin_reply(&attempt, resp.code),
            4 | 5 => {
                warn!(
                    "battle {} rejected rejoin of player {}: code={} message={}",
                    active.battle_id, account_id, resp.code, resp.message
                );
                DuelRejoinDecision::KeepUnavailable
            }
            code => {
                warn!(
                    "battle {} rejected rejoin of player {}: code={} message={}",
                    active.battle_id, account_id, code, resp.message
                );
                DuelRejoinDecision::KeepUnavailable
            }
        };

        match decision {
            DuelRejoinDecision::Restore => RejoinOutcome::Rejoined(BattleRejoinInfo {
                battle_id: active.battle_id,
                room_id: active.room_id,
                class_ids: active.class_ids,
            }),
            DuelRejoinDecision::ReleaseThisPlayer => {
                self.unbind_rejoin_gateway_if_unrouted().await;
                RejoinOutcome::Stale
            }
            DuelRejoinDecision::AlreadyCleared => {
                self.unbind_rejoin_gateway_if_unrouted().await;
                RejoinOutcome::Stale
            }
            DuelRejoinDecision::KeepUnavailable => {
                self.unbind_rejoin_gateway_if_unrouted().await;
                RejoinOutcome::Unavailable
            }
        }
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
            .account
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

#[cfg(test)]
mod tests;
