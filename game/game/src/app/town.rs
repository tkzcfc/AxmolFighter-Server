mod reply;
mod standing;

use reply::{accepted_town_scene, enter_scene_error, town_enter_reply};
use std::time::Duration;

use backend_framework::rpc::RpcError;
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_TOWN;
use protocol::game::*;
use protocol::gateway_internal::{BindServiceReq, UnbindServiceReq};
use protocol::message_map::MessageType;
use protocol::town_internal::{TownEnterSceneReq, TownLeaveSceneReq, TownUpdateAppearanceReq};
use protocol::types::TownAppearance;
use tracing::warn;

use crate::mapping::appearance_from_character;
use crate::player::PlayerSessionDelegate;
use crate::tables::ProfessionError;

const TOWN_ROLLBACK_TIMEOUT: Duration = Duration::from_secs(3);

impl PlayerSessionDelegate {
    /// 从当前选中角色构造城镇外观。
    pub(crate) fn build_town_appearance(&self) -> Result<TownAppearance, (i32, &'static str)> {
        self.selected_character()
            .ok_or((
                ProfessionError::InvalidCurrent.code(),
                ProfessionError::InvalidCurrent.message(),
            ))
            .and_then(|character| appearance_from_character(&self.shared.tables, &character))
    }

    /// 通知 town 服：本 session 玩家外观已变化（转职 / 换装 / 切换宠物 / 切换武器）。
    pub(crate) fn notify_town_appearance(&self, expected: crate::account::SelectionRef) {
        let player_id = expected.player_id;
        let sessions = self.shared.account.account_sessions.lock().unwrap();
        if self.account_id() != Some(player_id)
            || expected.session_id != self.session_id
            || !self.identity.is_active()
            || sessions.get(&player_id) != Some(&self.session_id)
        {
            return;
        }
        let towns = self.shared.domain.town.town_sessions.lock().unwrap();
        let Some(town) = towns.get(&self.session_id) else {
            return;
        };
        let town_instance_id = town.instance_id;
        let selections = self.shared.account.selections.lock().unwrap();
        let Some((identity, value)) = selections.ready(self.session_id) else {
            return;
        };
        if identity != expected {
            return;
        }
        let appearance = match appearance_from_character(&self.shared.tables, value) {
            Ok(appearance) => appearance,
            Err(err) => {
                warn!(
                    session_id = self.session_id,
                    "invalid Town appearance: {}", err.1
                );
                return;
            }
        };
        let msg = MessageType::TownInternalTownUpdateAppearanceReq(TownUpdateAppearanceReq {
            session_id: self.session_id,
            player_id,
            appearance: Some(appearance),
        });
        if let Err(error) = self.shared.session.send_server_msg(
            ServerSource::new(SERVICE_ID_TOWN, town_instance_id as i32),
            &msg,
            0,
        ) {
            warn!(
                session_id = self.session_id,
                "Town appearance update failed: {error}"
            );
        }
    }

    pub(crate) async fn handle_enter_scene(&self, req: EnterSceneReq) -> EnterSceneResp {
        self.handle_enter_scene_with_standing(req, standing::enabled())
            .await
    }

    async fn handle_enter_scene_with_standing(
        &self,
        req: EnterSceneReq,
        standing_enabled: bool,
    ) -> EnterSceneResp {
        let enter_id = req.enter_id;
        if enter_id == 0 {
            return enter_scene_error(enter_id, 400, "enter_id must be greater than 0");
        }
        let Some(account_id) = self.account_id() else {
            return enter_scene_error(enter_id, 401, "please login first");
        };
        if self.selected_character().is_none() {
            return enter_scene_error(enter_id, 402, "please select character first");
        }

        // 进城镇与进战斗互斥：切换期间（含决斗开战编排）不接受另一次切换。
        let Some(_transition) = self.shared.account.try_begin_transition(&[self.session_id]) else {
            return enter_scene_error(enter_id, 409, "scene transition in progress");
        };
        if self.account_id() != Some(account_id) || !self.live_on_this_session(account_id) {
            return enter_scene_error(enter_id, 401, "session is no longer active");
        }
        // 断线未结束的战斗也算在战斗中：玩家必须先重连回战斗。
        if self.shared.domain.battle.session_in_battle(self.session_id)
            || self
                .shared
                .domain
                .battle
                .active_battle_for_player(account_id)
                .is_some()
        {
            return enter_scene_error(enter_id, 405, "player is in battle");
        }

        let original_party = self.shared.domain.party.party_for_player(account_id);
        let spawn_map = standing_enabled
            .then(|| standing::mainline_spawn_map(&req, || self.shared.tables.mainline()))
            .flatten();
        let town_epoch = self.shared.domain.town.town_service_epoch();
        let original_state = self.shared.domain.town.town_sessions.lock().unwrap()
            .get(&self.session_id).copied();
        // A pending solo attempt cannot become an ungrouped spawn or a
        // client-position re-entry merely because the roster changed.
        if standing_enabled && let Some(pending) = original_state.and_then(|s| s.pending_spawn())
            && (spawn_map != Some(pending.map_id)
                || original_party.as_ref().is_none_or(|party| party.members.len() != 1))
        {
            return enter_scene_error(enter_id, 409, "pending Town spawn context changed");
        }
        if let Some(map_id) = spawn_map && original_party.is_none() {
            return self
                .enter_mainline_town_spawn(account_id, enter_id, map_id, None, &_transition)
                .await;
        }
        let movement = req.movement;

        let original_instance = original_state.map(|state| state.instance_id);
        let validate_entry = || {
            self.validate_town_transition(account_id, town_epoch)?;
            if self
                .shared
                .domain
                .town
                .town_instance_for_session(self.session_id)
                != original_instance
            {
                return Err((409, "town binding changed during scene transition"));
            }
            Ok(())
        };
        let target = original_instance
            .map(|instance_id| ServerSource::new(SERVICE_ID_TOWN, instance_id as i32))
            .unwrap_or_else(|| ServerSource::any_instance(SERVICE_ID_TOWN));

        let original_scene = if original_party.is_some() {
            match original_instance {
                Some(instance) => {
                    let solo = spawn_map.zip(original_party.as_ref())
                        .filter(|(_, party)| party.members.len() == 1);
                    let selection = solo.and_then(|_| {
                        self.shared.account.ready_selection_ref_for_session(self.session_id)
                    });
                    let snapshot = self
                        .shared
                        .query_town_presence(self.session_id, account_id, instance)
                        .await;
                    if let Err((code, message)) = validate_entry() {
                        return enter_scene_error(enter_id, code, message);
                    }
                    match snapshot {
                        Ok(snapshot)
                            if matches!(
                                accepted_town_scene(&snapshot, account_id),
                                Ok(Some(_))
                            ) =>
                        {
                            // Only a verified same-scene solo re-entry may bypass normal
                            // scene-change reconciliation. Never copy the previous position.
                            if let Some((map, party)) = solo
                                && let Some(state) = original_state
                                && (state.has_standing() || state.pending_spawn().is_some()
                                    || snapshot.standing_enter_id.is_some())
                            {
                                let Some(selection) = selection else {
                                    return enter_scene_error(enter_id, 409, "Town selection changed");
                                };
                                if state.pending_spawn().is_some()
                                    || state.standing(selection, town_epoch).is_none_or(|b| b.map_id == map)
                                {
                                    return self.enter_mainline_town_spawn(
                                        account_id, enter_id, map,
                                        Some((party.clone(), state, selection, snapshot)), &_transition,
                                    ).await;
                                }
                                // A different destination still uses ordinary scene-change
                                // reconciliation, but only from a verified original scene.
                                if !matches!(self.shared.freeze_solo_standing_return(
                                    &self.identity, selection, instance, &snapshot,
                                ), Ok(Some(_))) {
                                    return enter_scene_error(enter_id, 409, "Town presence changed");
                                }
                            }
                            snapshot.scene.map(|scene| (instance, scene))
                        }
                        _ => {
                            return enter_scene_error(
                                enter_id,
                                409,
                                "party Town presence unavailable",
                            );
                        }
                    }
                }
                // 组队成员异常断线后新会话没有 Town 绑定。没有绑定不等于权威的场景变化，
                // 按普通进镇处理并保留离线席位；有绑定时仍先查原场景再决定是否退队。
                None => None,
            }
        } else {
            None
        };
        if let Err((code, message)) = validate_entry() {
            return enter_scene_error(enter_id, code, message);
        }

        let appearance = match self.build_town_appearance() {
            Ok(appearance) => appearance,
            Err(err) => return enter_scene_error(enter_id, err.0, err.1),
        };
        let town_req = MessageType::TownInternalTownEnterSceneReq(TownEnterSceneReq {
            enter_id,
            session_id: self.session_id,
            player_id: account_id,
            r#type: req.r#type,
            map_id: req.map_id,
            owner_uid: req.owner_uid,
            movement,
            appearance: Some(appearance),
        });

        let town_result = self.shared.request_server(target, town_req).await;
        if let Err((code, message)) = validate_entry() {
            return enter_scene_error(enter_id, code, message);
        }
        if let Some((instance, original)) = &original_scene {
            let changed_scene = match &town_result {
                Ok(MessageType::TownInternalTownEnterSceneResp(resp))
                    if resp.code == 0 && resp.enter_id == enter_id && resp.scene.is_some() =>
                {
                    resp.town_instance_id != *instance || resp.scene.as_ref() != Some(original)
                }
                _ => {
                    // 丢失回复不能说明是否移动；只用 Town 当前已接受的存在状态判断。
                    let snapshot = self
                        .shared
                        .query_town_presence(self.session_id, account_id, *instance)
                        .await;
                    if let Err((code, message)) = validate_entry() {
                        return enter_scene_error(enter_id, code, message);
                    }
                    snapshot.ok().is_some_and(|snapshot| {
                        accepted_town_scene(&snapshot, account_id)
                            .is_ok_and(|scene| scene != Some(original))
                    })
                }
            };
            if changed_scene
                && self
                    .shared
                    .domain
                    .party
                    .party_for_player(account_id)
                    .as_ref()
                    .map(|party| party.party_id)
                    == original_party.as_ref().map(|party| party.party_id)
            {
                self.shared.remove_party_member_for_session(self.session_id);
            }
        }
        let town_resp = match town_enter_reply(enter_id, town_result) {
            Ok(resp) => resp,
            Err(error) => return error,
        };

        let bind_result = self
            .shared
            .request_gateway(MessageType::GatewayInternalBindServiceReq(BindServiceReq {
                session_id: self.session_id,
                service_id: SERVICE_ID_TOWN,
                target_instance_id: town_resp.town_instance_id as i32,
            }))
            .await;
        if let Err((code, message)) = validate_entry() {
            return enter_scene_error(enter_id, code, message);
        }
        let bind_error = match bind_result {
            Ok(MessageType::GatewayInternalBindServiceResp(resp))
                if resp.code == 0
                    && resp.session_id == self.session_id
                    && resp.service_id == SERVICE_ID_TOWN
                    && resp.instance_id == town_resp.town_instance_id =>
            {
                #[cfg(test)]
                tests::offline_before_enter_commit(&self.shared, resp.instance_id);
                if let Err((code, message)) = self.commit_town_enter(
                    account_id,
                    town_epoch,
                    original_instance,
                    town_resp.town_instance_id,
                ) {
                    return enter_scene_error(enter_id, code, message);
                }
                return EnterSceneResp {
                    enter_id,
                    code: 0,
                    message: String::new(),
                    scene: town_resp.scene,
                    players: town_resp.players,
                };
            }
            Ok(MessageType::GatewayInternalBindServiceResp(resp)) => enter_scene_error(
                enter_id,
                resp.code as i32,
                if !resp.message.is_empty() {
                    &resp.message
                } else if resp.code == 0 {
                    "invalid town bind response"
                } else {
                    "town server unavailable"
                },
            ),
            Ok(_) => {
                warn!("unexpected town bind response type");
                enter_scene_error(enter_id, -1, "invalid bind service response")
            }
            Err(RpcError::Gateway { code, message }) => {
                warn!(
                    "gateway rejected town bind request: code={} message={}",
                    code, message
                );
                enter_scene_error(
                    enter_id,
                    code as i32,
                    if message.is_empty() {
                        "town server unavailable"
                    } else {
                        &message
                    },
                )
            }
            Err(err) => {
                warn!("bind town service failed: {}", err);
                enter_scene_error(enter_id, -1, "town server unavailable")
            }
        };
        self.rollback_town_enter(town_resp.town_instance_id, account_id, original_instance)
            .await;
        bind_error
    }

    /// 处理客户端离开城镇场景请求（进入本地副本等离线战斗时调用）。
    pub(crate) async fn handle_leave_scene(&self, _req: LeaveSceneReq) -> LeaveSceneResp {
        let Some(account_id) = self.account_id() else {
            return LeaveSceneResp {
                code: 401,
                message: "please login first".to_string(),
            };
        };
        let Some(_transition) = self.shared.account.try_begin_transition(&[self.session_id]) else {
            return LeaveSceneResp {
                code: 409,
                message: "scene transition in progress".to_string(),
            };
        };
        if self.account_id() != Some(account_id)
            || self.shared.account.session_for_player(account_id) != Some(self.session_id)
        {
            return LeaveSceneResp {
                code: 401,
                message: "session is no longer active".to_string(),
            };
        }
        if self.shared.domain.battle.session_in_battle(self.session_id)
            || self
                .shared
                .domain
                .battle
                .active_battle_for_player(account_id)
                .is_some()
        {
            return LeaveSceneResp {
                code: 405,
                message: "player is in battle".to_string(),
            };
        }
        if self.leave_town_scene(true).await {
            LeaveSceneResp {
                code: 0,
                message: String::new(),
            }
        } else {
            LeaveSceneResp {
                code: -1,
                message: "failed to leave town scene".to_string(),
            }
        }
    }

    pub(crate) async fn leave_town_scene(&self, remove_party: bool) -> bool {
        let Some(account_id) = self.account_id() else {
            return false;
        };
        if self.shared.account.session_for_player(account_id) != Some(self.session_id) {
            return false;
        }

        let had_town_binding = self
            .shared
            .domain
            .town
            .town_instance_for_session(self.session_id)
            .is_some();
        let town_epoch = self.shared.domain.town.town_service_epoch();
        if !self
            .shared
            .leave_town_session(self.session_id, remove_party)
            .await
            || self
                .validate_town_transition(account_id, town_epoch)
                .is_err()
        {
            return false;
        }
        if !had_town_binding {
            return self
                .shared
                .domain
                .town
                .town_instance_for_session(self.session_id)
                .is_none();
        }
        if self
            .shared
            .domain
            .town
            .town_instance_for_session(self.session_id)
            .is_some()
        {
            return false;
        }

        let unbind_result = self
            .shared
            .request_gateway(MessageType::GatewayInternalUnbindServiceReq(
                UnbindServiceReq {
                    session_id: self.session_id,
                    service_id: SERVICE_ID_TOWN,
                },
            ))
            .await;

        if self
            .validate_town_transition(account_id, town_epoch)
            .is_err()
            || self
                .shared
                .domain
                .town
                .town_instance_for_session(self.session_id)
                .is_some()
        {
            return false;
        }

        match unbind_result {
            Ok(MessageType::GatewayInternalUnbindServiceResp(resp))
                if resp.code == 0
                    && resp.session_id == self.session_id
                    && resp.service_id == SERVICE_ID_TOWN =>
            {
                true
            }
            Ok(MessageType::GatewayInternalUnbindServiceResp(resp)) => {
                warn!(
                    "unbind town service failed: code={} message={}",
                    resp.code, resp.message
                );
                false
            }
            Ok(_) => {
                warn!("unexpected unbind town service response type");
                false
            }
            Err(err) => {
                warn!("unbind town service failed: {}", err);
                false
            }
        }
    }

    fn commit_town_enter(
        &self,
        account_id: i64,
        town_epoch: u128,
        original_instance: Option<u32>,
        instance: u32,
    ) -> Result<(), (i32, &'static str)> {
        // Offline must either invalidate this Enter or remove its committed route.
        let town = &self.shared.domain.town;
        let lifecycle = town.town_service_lifecycle.lock().unwrap();
        let sessions = self.shared.account.account_sessions.lock().unwrap();
        let mut towns = town.town_sessions.lock().unwrap();
        if self.account_id() != Some(account_id)
            || !self.identity.is_active()
            || sessions.get(&account_id) != Some(&self.session_id)
        {
            return Err((401, "session is no longer active"));
        }
        if lifecycle.epoch != town_epoch {
            return Err((409, "town service changed during scene transition"));
        }
        // Ordinary re-entry permits a new binding generation on the same instance.
        if towns.get(&self.session_id).map(|state| state.instance_id) != original_instance {
            return Err((409, "town binding changed during scene transition"));
        }
        town.bind_town_locked(&mut towns, self.session_id, instance);
        Ok(())
    }

    fn validate_town_transition(
        &self,
        account_id: i64,
        town_epoch: u128,
    ) -> Result<(), (i32, &'static str)> {
        if self.account_id() != Some(account_id) || !self.live_on_this_session(account_id) {
            return Err((401, "session is no longer active"));
        }
        if self.shared.domain.town.town_service_epoch() != town_epoch {
            return Err((409, "town service changed during scene transition"));
        }
        Ok(())
    }

    async fn rollback_town_enter(
        &self,
        town_instance_id: u32,
        player_id: i64,
        original_instance: Option<u32>,
    ) {
        // 同实例重入已替换原在场。按离场证据和绑定代次清理旧路由，退队仍由接受场景决定。
        if original_instance == Some(town_instance_id) {
            if !self.shared.leave_town_session(self.session_id, false).await {
                warn!(
                    "could not confirm town reentry rollback for session {}",
                    self.session_id
                );
            }
            return;
        }
        // 首次进入或跨实例时，接受本次进入的 Town 没有对应的本地绑定。
        let msg = MessageType::TownInternalTownLeaveSceneReq(TownLeaveSceneReq {
            session_id: self.session_id,
            player_id,
        });
        let result = self
            .shared
            .request_server_timeout(
                ServerSource::new(SERVICE_ID_TOWN, town_instance_id as i32),
                msg,
                TOWN_ROLLBACK_TIMEOUT,
            )
            .await;
        if let Err(err) = result {
            warn!("rollback town enter failed: {}", err);
        }
    }
}

#[cfg(test)]
mod reentry_tests;

#[cfg(test)]
mod tests;
