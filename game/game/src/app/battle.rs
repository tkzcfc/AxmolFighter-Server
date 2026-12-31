#[cfg(test)]
use crate::account::SelectedCharacter;
use protocol::battle_internal::{BattleCreateReq, BattleCreateResp, BattleMode, BattleRejoinReq};
use protocol::game::*;
use protocol::gateway_internal::BindServiceReq;
use protocol::message_map::MessageType;
use protocol::types::FrozenDuelSeat;
use std::sync::Arc;
use tracing::warn;

use crate::domain::battle::ActivePlayerBattle;
use crate::domain::duel::PendingDuel;
use crate::domain::rejoin::{RejoinOutcome, freeze_duel_seats};
use crate::game_shared::DuelRejoinDecision;
use crate::player::{PlayerSessionDelegate, SelectionPin};
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_BATTLE;

use super::battle_spec::{PROLOGUE_REQUIRED, build_duel_player_specs, prologue_pending};

/// PVP 决斗房间 id（1v1 竞技场）。
const PVP_DUEL_ROOM_ID: i32 = 30002;

impl PlayerSessionDelegate {
    // ── 决斗 ───────────────────────────────────────────────

    pub(crate) async fn handle_duel_invite(&self, req: DuelInviteReq) -> DuelInviteResp {
        let Some(account_id) = self.account_id() else {
            return Self::duel_invite_error(401, "please login first");
        };
        if self.selected_character().is_none() {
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

        let pending = PendingDuel {
            challenger_session: self.session_id,
            challenger_player_id: account_id,
            target_session,
            target_player_id: req.target_player_id,
            created_at: std::time::Instant::now(),
        };
        let character = match self.duel_characters(&pending) {
            Ok([challenger, _]) => challenger.selected,
            Err(message) => return Self::duel_invite_error(409, message),
        };
        self.shared.domain.duel.add_pending_duel(pending);

        let push = MessageType::GameDuelInvitePush(DuelInvitePush {
            from_player_id: account_id,
            from_name: character.character.name.clone(),
            from_class_id: character.character.class_id,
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
    fn recheck_duel_participants(
        &self,
        pending: &PendingDuel,
    ) -> Result<[SelectionPin; 2], &'static str> {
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
        self.duel_characters(pending)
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

        let characters = match self.recheck_duel_participants(&pending) {
            Ok(characters) => characters,
            Err(message) => {
                self.notify_duel_failed(&pending, message);
                return Self::duel_respond_error(405, message);
            }
        };

        if let Err(message) = self.start_duel_battle(&pending, characters).await {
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

    async fn prepare_duel_players(
        &self,
        pending: &PendingDuel,
        pins: &mut [SelectionPin; 2],
    ) -> Result<Vec<protocol::types::BattlePlayerSpec>, String> {
        if self.shared.mainline_authority().is_some() {
            for (slot, pin) in pins.iter_mut().enumerate() {
                let id = pin.owner;
                self.refresh_growth(pin, |latest| {
                    super::battle_spec::battle_player_spec(&self.shared.tables, id.session_id, id.player_id,
                        latest, slot as i32, [2, 8][slot]).ok()
                }).await.ok_or("duel selection or growth could not be verified")?;
            }
        }
        self.recheck_duel_participants(pending)?;
        if !self.pins_live(pins) { return Err("duel selection changed".into()); }
        build_duel_player_specs(
            &self.shared.tables,
            pending.challenger_session,
            pending.challenger_player_id,
            &pins[0].selected,
            pending.target_session,
            pending.target_player_id,
            &pins[1].selected,
        )
    }

    async fn start_duel_battle(
        &self, pending: &PendingDuel, mut pins: [SelectionPin; 2],
    ) -> Result<(), String> {
        let players = self.prepare_duel_players(pending, &mut pins).await?;
        let seats = freeze_duel_seats(&self.shared.tables, &players)?;

        let battle_id = self
            .shared
            .next_battle_id()
            .await
            .map_err(|e| format!("allocate battle id failed: {}", e))?;
        // Allocation may suspend. Recheck both marks before sending Create.
        self.recheck_duel_participants(pending)?;
        if !self.pins_live(&pins) { return Err("duel selection changed".into()); }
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

        if !self.pins_live(&pins) {
            if create_resp.battle_id == battle_id && i32::try_from(create_resp.battle_instance_id).is_ok() {
                self.shared.cancel_created_duel(battle_id, create_resp.battle_instance_id, epoch, None).await;
            }
            return Err("duel selection changed during create".into());
        }
        self.continue_duel_battle_after_create(pending, seats, battle_id, epoch, create_resp)
            .await
    }

    /// Create 已成功之后的编排：登记战斗与参战玩家、gateway 绑定、离城、推送开战。
    async fn continue_duel_battle_after_create(
        &self,
        pending: &PendingDuel,
        seats: [FrozenDuelSeat; 2],
        battle_id: u32,
        epoch: u128,
        create_resp: BattleCreateResp,
    ) -> Result<(), String> {
        let battle_instance_id = create_resp.battle_instance_id;

        if create_resp.battle_id != battle_id || i32::try_from(battle_instance_id).is_err() {
            return Err("invalid duel create identity".into());
        }
        let class_ids: Vec<_> = seats.iter().map(|seat| seat.class_id).collect();
        let opponents = [1, 0].map(|slot| {
            let seat = &seats[slot];
            (
                seat.player_id,
                seat.appearance
                    .as_ref()
                    .expect("validated duel appearance")
                    .name
                    .clone(),
            )
        });
        let players = seats.map(|seat| ActivePlayerBattle {
            battle_id,
            battle_instance_id,
            room_id: PVP_DUEL_ROOM_ID,
            character_id: seat.character_id,
            duel_seat: Some(seat),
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
        let pushes = opponents.map(|(opponent_player_id, opponent_name)| {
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

    /// Gateway、Battle 依次确认。最后由选角同步提交绑定本地路由、角色与队籍。
    /// 客户端进入战斗后仍需 BattleReadyReq，恢复时由 Battle 下发同场开局与快照。
    pub(crate) async fn rejoin_active_battle(
        &self,
        account_id: i64,
        active: ActivePlayerBattle,
    ) -> RejoinOutcome {
        if !self.identity.is_active() || self.account_id() != Some(account_id) {
            return RejoinOutcome::Unavailable;
        }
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

        if !self.identity.is_active() || !self.shared.duel_attempt_is_current(&attempt) {
            self.shared.unbind_duel_attempt(&attempt).await;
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
                self.shared.unbind_duel_attempt(&attempt).await;
                return RejoinOutcome::Unavailable;
            }
            Err(err) => {
                warn!("battle rejoin request failed: {}", err);
                self.shared.unbind_duel_attempt(&attempt).await;
                return RejoinOutcome::Unavailable;
            }
        };

        match self.shared.commit_duel_rejoin_reply(&attempt, resp.code) {
            DuelRejoinDecision::Restore => RejoinOutcome::Rejoined(attempt),
            DuelRejoinDecision::ReleaseThisPlayer | DuelRejoinDecision::AlreadyCleared => {
                if self.shared.unbind_duel_attempt(&attempt).await {
                    RejoinOutcome::Stale
                } else {
                    RejoinOutcome::Unavailable
                }
            }
            DuelRejoinDecision::KeepUnavailable => {
                warn!(
                    "duel rejoin unavailable battle={} player={} code={}",
                    active.battle_id, account_id, resp.code
                );
                self.shared.unbind_duel_attempt(&attempt).await;
                RejoinOutcome::Unavailable
            }
        }
    }

    fn duel_characters(
        &self,
        pending: &PendingDuel,
    ) -> Result<[SelectionPin; 2], &'static str> {
        if !self.identity.is_active() {
            return Err("duel selection changed");
        }
        let sessions = self.shared.account.account_sessions.lock().unwrap();
        let selections = self.shared.account.selections.lock().unwrap();
        let seat = |player, session| {
            let (id, selected) = selections.ready(session).ok_or("no selected character")?;
            if sessions.get(&player) != Some(&session) || id.player_id != player {
                return Err("duel selection changed");
            }
            if prologue_pending(selected) {
                return Err(PROLOGUE_REQUIRED);
            }
            Ok(SelectionPin { owner: id, selected: Arc::clone(selected) })
        };
        Ok([
            seat(pending.challenger_player_id, pending.challenger_session)?,
            seat(pending.target_player_id, pending.target_session)?,
        ])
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
