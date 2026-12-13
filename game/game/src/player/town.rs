use std::time::Duration;

use backend_framework::rpc::RpcError;
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_TOWN;
use protocol::game::*;
use protocol::gateway_internal::{BindServiceReq, UnbindServiceReq};
use protocol::message_map::MessageType;
use protocol::town_internal::{
    TownEnterSceneReq, TownLeaveSceneReq, TownScenePlayersResp, TownUpdateAppearanceReq,
};
use protocol::types::{CharacterInfo, DefaultSkin, SceneInfo, TownAppearance, TownFashionItem};
use tracing::warn;

use crate::player::PlayerSessionDelegate;

const TOWN_ROLLBACK_TIMEOUT: Duration = Duration::from_secs(3);

/// 从角色信息构造对外展示的外观（城镇与联网战斗共用，战斗里只用于表现层）。
pub(crate) fn town_appearance_from_character(character: &CharacterInfo) -> TownAppearance {
    let fashions = character
        .fashions
        .iter()
        .filter(|f| f.worn)
        .map(|f| TownFashionItem {
            position: f.position,
            config_id: f.config_id,
        })
        .collect();
    let base_skins = character
        .default_skins
        .iter()
        .map(|s| DefaultSkin {
            position: s.position,
            res_fashion_id: s.res_fashion_id,
        })
        .collect();
    TownAppearance {
        class_id: character.class_id,
        name: character.name.clone(),
        level: character.level,
        fashions,
        pet_id: character.active_pet_id,
        base_skins,
        armament_id: character.armament_appearance_id,
    }
}

impl PlayerSessionDelegate {
    /// 从当前选中角色构造城镇外观。
    pub(crate) fn build_town_appearance(&self) -> TownAppearance {
        self.selected_character()
            .map(|character| town_appearance_from_character(&character))
            .unwrap_or_default()
    }

    /// 通知 town 服：本 session 玩家外观已变化（换装 / 切换宠物 / 切换武装）。
    pub(crate) fn notify_town_appearance(&self) {
        let Some(player_id) = self.account_id() else {
            return;
        };
        let Some(town_instance_id) = self.shared.town_instance_for_session(self.session_id) else {
            return;
        };
        let msg = MessageType::TownInternalTownUpdateAppearanceReq(TownUpdateAppearanceReq {
            session_id: self.session_id,
            player_id,
            appearance: Some(self.build_town_appearance()),
        });
        self.shared
            .session
            .send_server_msg(
                ServerSource::new(SERVICE_ID_TOWN, town_instance_id as i32),
                &msg,
                0,
            )
            .ok();
    }

    pub(crate) async fn handle_enter_scene(&self, req: EnterSceneReq) -> EnterSceneResp {
        let enter_id = req.enter_id;
        if enter_id == 0 {
            return Self::enter_scene_error(enter_id, 400, "enter_id must be greater than 0");
        }
        let Some(account_id) = self.account_id() else {
            return Self::enter_scene_error(enter_id, 401, "please login first");
        };
        if self.selected_character().is_none() {
            return Self::enter_scene_error(enter_id, 402, "please select character first");
        }

        // 进城镇与进战斗互斥：切换期间（含决斗开战编排）不接受另一次切换。
        let Some(_transition) = self.shared.try_begin_transition(&[self.session_id]) else {
            return Self::enter_scene_error(enter_id, 409, "scene transition in progress");
        };
        if self.account_id() != Some(account_id) || !self.live_on_this_session(account_id) {
            return Self::enter_scene_error(enter_id, 401, "session is no longer active");
        }
        // 断线未结束的战斗也算在战斗中：玩家必须先重连回战斗。
        if self.shared.session_in_battle(self.session_id)
            || self.shared.active_battle_for_player(account_id).is_some()
        {
            return Self::enter_scene_error(enter_id, 405, "player is in battle");
        }

        let movement = req.movement;

        let town_epoch = self.shared.town_service_epoch();
        let original_instance = self.shared.town_instance_for_session(self.session_id);
        let validate_entry = || {
            self.validate_town_transition(account_id, town_epoch)?;
            if self.shared.town_instance_for_session(self.session_id) != original_instance {
                return Err((409, "town binding changed during scene transition"));
            }
            Ok(())
        };
        let target = original_instance
            .map(|instance_id| ServerSource::new(SERVICE_ID_TOWN, instance_id as i32))
            .unwrap_or_else(|| ServerSource::any_instance(SERVICE_ID_TOWN));

        let original_party = self.shared.party_for_player(account_id);
        let original_scene = if original_party.is_some() {
            match original_instance {
                Some(instance) => {
                    let snapshot = self
                        .shared
                        .query_town_presence(self.session_id, account_id, instance)
                        .await;
                    if let Err((code, message)) = validate_entry() {
                        return Self::enter_scene_error(enter_id, code, message);
                    }
                    match snapshot {
                        Ok(snapshot)
                            if matches!(accepted_town_scene(&snapshot, account_id), Ok(Some(_))) =>
                        {
                            snapshot.scene.map(|scene| (instance, scene))
                        }
                        _ => {
                            return Self::enter_scene_error(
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
            return Self::enter_scene_error(enter_id, code, message);
        }

        let town_req = MessageType::TownInternalTownEnterSceneReq(TownEnterSceneReq {
            enter_id,
            session_id: self.session_id,
            player_id: account_id,
            r#type: req.r#type,
            map_id: req.map_id,
            owner_uid: req.owner_uid,
            movement,
            appearance: Some(self.build_town_appearance()),
        });

        let town_result = self.shared.request_server(target, town_req).await;
        if let Err((code, message)) = validate_entry() {
            return Self::enter_scene_error(enter_id, code, message);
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
                        return Self::enter_scene_error(enter_id, code, message);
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
                    .party_for_player(account_id)
                    .as_ref()
                    .map(|party| party.party_id)
                    == original_party.as_ref().map(|party| party.party_id)
            {
                self.shared.remove_party_member_for_session(self.session_id);
            }
        }
        let town_resp = match town_result {
            Ok(MessageType::TownInternalTownEnterSceneResp(resp)) => resp,
            Ok(_) => {
                warn!("unexpected town enter scene response type");
                return Self::enter_scene_error(enter_id, -1, "invalid town response");
            }
            Err(RpcError::Gateway { code, message }) => {
                warn!(
                    "gateway rejected town enter scene request: code={} message={}",
                    code, message
                );
                return Self::enter_scene_error(
                    enter_id,
                    code as i32,
                    if message.is_empty() {
                        "town server unavailable"
                    } else {
                        &message
                    },
                );
            }
            Err(err) => {
                warn!("town enter scene request failed: {}", err);
                return Self::enter_scene_error(enter_id, -1, "town server unavailable");
            }
        };

        if town_resp.enter_id != enter_id {
            warn!(
                "town enter response id mismatch: expected={} received={}",
                enter_id, town_resp.enter_id
            );
            return Self::enter_scene_error(enter_id, -1, "town enter response id mismatch");
        }
        if town_resp.code != 0 {
            return EnterSceneResp {
                enter_id,
                code: town_resp.code,
                message: town_resp.message,
                scene: None,
                players: vec![],
            };
        }
        if town_resp.scene.is_none() {
            return Self::enter_scene_error(enter_id, -1, "invalid town enter scene response");
        }

        let bind_result = self
            .shared
            .request_gateway(MessageType::GatewayInternalBindServiceReq(BindServiceReq {
                session_id: self.session_id,
                service_id: SERVICE_ID_TOWN,
                target_instance_id: town_resp.town_instance_id as i32,
            }))
            .await;
        if let Err((code, message)) = validate_entry() {
            return Self::enter_scene_error(enter_id, code, message);
        }
        let bind_error = match bind_result {
            Ok(MessageType::GatewayInternalBindServiceResp(resp))
                if resp.code == 0
                    && resp.session_id == self.session_id
                    && resp.service_id == SERVICE_ID_TOWN
                    && resp.instance_id == town_resp.town_instance_id =>
            {
                self.shared
                    .bind_town_session(self.session_id, town_resp.town_instance_id);
                return EnterSceneResp {
                    enter_id,
                    code: 0,
                    message: String::new(),
                    scene: town_resp.scene,
                    players: town_resp.players,
                };
            }
            Ok(MessageType::GatewayInternalBindServiceResp(resp)) => Self::enter_scene_error(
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
                Self::enter_scene_error(enter_id, -1, "invalid bind service response")
            }
            Err(RpcError::Gateway { code, message }) => {
                warn!(
                    "gateway rejected town bind request: code={} message={}",
                    code, message
                );
                Self::enter_scene_error(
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
                Self::enter_scene_error(enter_id, -1, "town server unavailable")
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
        let Some(_transition) = self.shared.try_begin_transition(&[self.session_id]) else {
            return LeaveSceneResp {
                code: 409,
                message: "scene transition in progress".to_string(),
            };
        };
        if self.account_id() != Some(account_id)
            || self.shared.session_for_player(account_id) != Some(self.session_id)
        {
            return LeaveSceneResp {
                code: 401,
                message: "session is no longer active".to_string(),
            };
        }
        if self.shared.session_in_battle(self.session_id)
            || self.shared.active_battle_for_player(account_id).is_some()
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
        if self.shared.session_for_player(account_id) != Some(self.session_id) {
            return false;
        }

        let had_town_binding = self
            .shared
            .town_instance_for_session(self.session_id)
            .is_some();
        let town_epoch = self.shared.town_service_epoch();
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
                .town_instance_for_session(self.session_id)
                .is_none();
        }
        if self
            .shared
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

    fn validate_town_transition(
        &self,
        account_id: i64,
        town_epoch: u128,
    ) -> Result<(), (i32, &'static str)> {
        if self.account_id() != Some(account_id) || !self.live_on_this_session(account_id) {
            return Err((401, "session is no longer active"));
        }
        if self.shared.town_service_epoch() != town_epoch {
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

    fn enter_scene_error(enter_id: u64, code: i32, message: &str) -> EnterSceneResp {
        EnterSceneResp {
            enter_id,
            code: if code == 0 { -1 } else { code },
            message: message.to_string(),
            scene: None,
            players: vec![],
        }
    }
}

fn accepted_town_scene(
    snapshot: &TownScenePlayersResp,
    player_id: i64,
) -> Result<Option<&SceneInfo>, ()> {
    if snapshot.code != 0
        || snapshot.player_ids.len() != snapshot.enter_ids.len()
        || snapshot.player_ids.len() != snapshot.accepted_enter_ids.len()
    {
        return Err(());
    }
    let mut indices = snapshot
        .player_ids
        .iter()
        .enumerate()
        .filter_map(|(index, id)| (*id == player_id).then_some(index));
    let Some(index) = indices.next() else {
        return Err(());
    };
    if indices.next().is_some() {
        return Err(());
    }
    let accepted_id = snapshot.accepted_enter_ids[index];
    if accepted_id > snapshot.enter_ids[index] || (accepted_id == 0) != snapshot.scene.is_none() {
        return Err(());
    }
    if snapshot.scene.is_some() {
        if snapshot.players.len() != snapshot.player_ids.len()
            || snapshot
                .players
                .iter()
                .zip(&snapshot.player_ids)
                .any(|(player, id)| player.player_id != *id)
        {
            return Err(());
        }
    } else if snapshot.player_ids != [player_id] || !snapshot.players.is_empty() {
        return Err(());
    }
    Ok(snapshot.scene.as_ref())
}

#[cfg(test)]
mod reentry_tests;

#[cfg(test)]
mod tests {
    use backend_framework::connection_identity::ConnectionIdentity;
    use backend_framework::codec::{BackendFrame, encode_frame, try_extract_frame};
    use backend_framework::delegate::BackendDelegate;
    use backend_framework::service_id::SERVICE_ID_GAME;
    use backend_framework::session::BackendSession;
    use backend_framework::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};
    use bytes::BytesMut;
    use protocol::gateway_internal::{BindServiceResp, ForwardToServerReq, UnbindServiceResp};
    use protocol::message_map::{decode_message, encode_message};
    use protocol::town_internal::{TownEnterSceneResp, TownLeaveSceneResp};
    use protocol::types::{SceneEnterType, SceneInfo, TownMovement, TownPlayerInfo, TownVec3};
    use sqlx::postgres::PgPoolOptions;

    use super::*;
    use crate::game_shared::GameShared;

    fn test_delegate() -> PlayerSessionDelegate {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://test:test@127.0.0.1/test")
            .unwrap();
        let session = BackendSession::new(SERVICE_ID_GAME, 1);
        let shared = GameShared::new(
            pool,
            std::sync::Arc::new(crate::tables::tests::sample_tables()),
            session,
        );
        shared.account_sessions.lock().unwrap().insert(100, 42);
        let (identity, owner) = ConnectionIdentity::issue_owned(42);
        let player = PlayerSessionDelegate::new(42, shared, identity);
        player.bind_fixture_identity(owner);
        player
    }

    fn create_test_party(
        shared: &GameShared,
        session_id: u32,
    ) -> crate::game_shared::PartySnapshot {
        shared.bind_town_session(session_id, 7);
        shared
            .create_party(
                "Party".to_string(),
                crate::game_shared::PartyMember {
                    player_id: 100,
                    character_id: 11,
                    name: "Alice".to_string(),
                    class_id: 1,
                    profession_id: 0,
                    level: 10,
                    online: true,
                },
                &crate::game_shared::PartyPresence {
                    participants: vec![(100, session_id)],
                    town_instance_id: 7,
                },
            )
            .unwrap()
    }

    pub(super) fn grouped_delegate() -> std::sync::Arc<PlayerSessionDelegate> {
        let delegate = std::sync::Arc::new(test_delegate());
        *delegate.account_id.lock().unwrap() = Some(100);
        *delegate.selected_character.lock().unwrap() = Some(CharacterInfo {
            character_id: 11,
            ..Default::default()
        });
        create_test_party(&delegate.shared, 42);
        delegate
    }

    pub(super) fn scene(map_id: u32) -> SceneInfo {
        SceneInfo {
            r#type: SceneEnterType::Map as i32,
            map_id,
            owner_uid: 0,
        }
    }

    pub(super) fn presence(
        scene: Option<SceneInfo>,
        latest: u64,
        accepted: u64,
    ) -> TownScenePlayersResp {
        TownScenePlayersResp {
            code: 0,
            player_ids: vec![100],
            players: if scene.is_some() {
                vec![TownPlayerInfo {
                    player_id: 100,
                    ..Default::default()
                }]
            } else {
                vec![]
            },
            scene,
            enter_ids: vec![latest],
            accepted_enter_ids: vec![accepted],
            ..Default::default()
        }
    }

    async fn next_request(
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<bytes::Bytes>,
    ) -> (BackendFrame, MessageType) {
        next_request_to_town_instance(receiver, 7).await
    }

    pub(super) async fn next_request_to_town_instance(
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<bytes::Bytes>,
        town_instance_id: i32,
    ) -> (BackendFrame, MessageType) {
        loop {
            let data = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .expect("request timed out")
                .expect("gateway closed");
            let frame = try_extract_frame(&mut BytesMut::from(data.as_ref()))
                .unwrap()
                .unwrap();
            let message = decode_message(u32::from(frame.msg_id), &frame.payload).unwrap();
            match message {
                MessageType::GamePartyStatePush(_) => continue,
                MessageType::GatewayInternalForwardToServerReq(forward) => {
                    assert_eq!(forward.target_service_id, SERVICE_ID_TOWN);
                    assert_eq!(forward.target_instance_id, town_instance_id);
                    let inner = try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
                        .unwrap()
                        .unwrap();
                    let message = decode_message(u32::from(inner.msg_id), &inner.payload).unwrap();
                    return (inner, message);
                }
                message => return (frame, message),
            }
        }
    }

    pub(super) async fn reply_original_presence(
        delegate: &PlayerSessionDelegate,
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<bytes::Bytes>,
    ) {
        let (query, message) = next_request(receiver).await;
        let MessageType::TownInternalTownScenePlayersReq(request) = message else {
            panic!("expected original Town presence query");
        };
        assert_eq!((request.session_id, request.player_id), (42, 100));
        reply_from_town(
            &delegate.shared.session,
            query.serial,
            presence(Some(scene(1001)), 1, 1).into(),
        );
    }

    fn reply_enter(delegate: &PlayerSessionDelegate, serial: i32, map_id: u32) {
        reply_enter_on_instance(delegate, serial, map_id, 7);
    }

    fn reply_enter_on_instance(
        delegate: &PlayerSessionDelegate,
        serial: i32,
        map_id: u32,
        town_instance_id: u32,
    ) {
        reply_from_town(
            &delegate.shared.session,
            serial,
            TownEnterSceneResp {
                enter_id: 11,
                town_instance_id,
                scene: Some(scene(map_id)),
                ..Default::default()
            }
            .into(),
        );
    }

    pub(super) fn reply_bind(delegate: &PlayerSessionDelegate, serial: i32, code: u32) {
        reply_bind_on_instance(delegate, serial, code, 7);
    }

    fn reply_bind_on_instance(
        delegate: &PlayerSessionDelegate,
        serial: i32,
        code: u32,
        town_instance_id: u32,
    ) {
        delegate.shared.session.handle_control_frame(reply_frame(
            serial,
            BindServiceResp {
                session_id: 42,
                service_id: SERVICE_ID_TOWN,
                instance_id: town_instance_id,
                code,
                ..Default::default()
            }
            .into(),
        ));
    }

    fn replace_session_party(
        delegate: &PlayerSessionDelegate,
    ) -> crate::game_shared::PartySnapshot {
        delegate
            .shared
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 99);
        delegate.shared.remove_party_member(100);
        create_test_party(&delegate.shared, 99)
    }

    pub(super) fn assert_no_more_requests(
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<bytes::Bytes>,
    ) {
        while let Ok(data) = receiver.try_recv() {
            let frame = try_extract_frame(&mut BytesMut::from(data.as_ref()))
                .unwrap()
                .unwrap();
            assert!(
                matches!(
                    decode_message(u32::from(frame.msg_id), &frame.payload).unwrap(),
                    MessageType::GamePartyStatePush(_)
                ),
                "unexpected additional RPC"
            );
        }
    }

    pub(super) fn enter_request(enter_id: u64) -> EnterSceneReq {
        EnterSceneReq {
            enter_id,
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

    pub(super) fn reply_frame(serial: i32, message: MessageType) -> BackendFrame {
        let (msg_id, payload) = encode_message(&message).unwrap();
        BackendFrame {
            cmd: BACKEND_CMD_CONTROL,
            msg_id: msg_id as u16,
            serial: -serial,
            session_id: 0,
            payload: payload.into(),
        }
    }

    pub(super) fn reply_from_town(session: &BackendSession, serial: i32, message: MessageType) {
        reply_from_town_instance(session, serial, message, 7);
    }

    fn reply_from_town_instance(
        session: &BackendSession,
        serial: i32,
        message: MessageType,
        town_instance_id: u32,
    ) {
        let response = reply_frame(serial, message);
        session.handle_control_frame(reply_frame(
            0,
            MessageType::GatewayInternalForwardToServerReq(ForwardToServerReq {
                target_service_id: SERVICE_ID_GAME,
                target_instance_id: 1,
                source_service_id: SERVICE_ID_TOWN,
                source_instance_id: town_instance_id,
                payload: encode_frame(
                    BACKEND_CMD_BUSINESS,
                    response.msg_id,
                    response.serial,
                    0,
                    &response.payload,
                )
                .to_vec(),
            }),
        ));
    }

    #[tokio::test]
    async fn enter_scene_forwards_ids_through_success_errors_and_gateway_binding() {
        // 成功、town 拒绝、旧请求拒绝、错误编号和绑定失败均回传原请求编号。
        for (enter_id, town_code, response_id, bind_code) in [
            (11, 0, 11, 0),
            (12, 400, 12, 0),
            (13, 409, 13, 0),
            (14, 0, 13, 0),
            (15, 0, 15, 403),
        ] {
            let delegate = std::sync::Arc::new(test_delegate());
            *delegate.account_id.lock().unwrap() = Some(100);
            *delegate.selected_character.lock().unwrap() = Some(CharacterInfo::default());
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            delegate.shared.session.set_gateway_tx(sender);
            let request = enter_request(enter_id);
            let handle = {
                let delegate = delegate.clone();
                let request = request.clone();
                tokio::spawn(async move { delegate.handle_enter_scene(request).await })
            };
            let data = receiver.recv().await.unwrap();
            let frame = try_extract_frame(&mut BytesMut::from(data.as_ref()))
                .unwrap()
                .unwrap();
            let MessageType::GatewayInternalForwardToServerReq(forward) =
                decode_message(u32::from(frame.msg_id), &frame.payload).unwrap()
            else {
                panic!("expected forwarded town enter request");
            };
            assert_eq!(forward.target_service_id, SERVICE_ID_TOWN);
            let inner = try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
                .unwrap()
                .unwrap();
            let MessageType::TownInternalTownEnterSceneReq(town_request) =
                decode_message(u32::from(inner.msg_id), &inner.payload).unwrap()
            else {
                panic!("expected town enter request");
            };
            assert_eq!(
                (
                    town_request.enter_id,
                    town_request.session_id,
                    town_request.player_id
                ),
                (enter_id, 42, 100)
            );
            assert_eq!(town_request.movement, request.movement);
            assert_eq!(town_request.map_id, request.map_id);
            let snapshot = TownEnterSceneResp {
                enter_id: response_id,
                code: town_code,
                message: if town_code == 0 {
                    String::new()
                } else {
                    "rejected enter attempt".to_string()
                },
                town_instance_id: 7,
                scene: Some(SceneInfo {
                    r#type: SceneEnterType::Map as i32,
                    map_id: 1001,
                    owner_uid: 0,
                }),
                players: vec![TownPlayerInfo {
                    player_id: 100,
                    movement: request.movement.clone(),
                    ..Default::default()
                }],
            };
            reply_from_town(
                &delegate.shared.session,
                inner.serial,
                snapshot.clone().into(),
            );
            let expected_code = if response_id != enter_id {
                -1
            } else if town_code != 0 {
                town_code
            } else {
                bind_code
            };
            if response_id == enter_id && town_code == 0 {
                let data = receiver.recv().await.unwrap();
                let bind = try_extract_frame(&mut BytesMut::from(data.as_ref()))
                    .unwrap()
                    .unwrap();
                let MessageType::GatewayInternalBindServiceReq(req) =
                    decode_message(u32::from(bind.msg_id), &bind.payload).unwrap()
                else {
                    panic!("expected gateway town bind");
                };
                assert_eq!(
                    (req.session_id, req.service_id, req.target_instance_id),
                    (42, SERVICE_ID_TOWN, 7)
                );
                assert!(
                    !handle.is_finished(),
                    "entry response must wait for gateway binding"
                );
                // 会话邮箱顺序 await；即使直接并发调用，切换锁也阻止另一次绑定越过。
                let concurrent = delegate
                    .handle_enter_scene(enter_request(enter_id + 100))
                    .await;
                assert_eq!(
                    (concurrent.code, concurrent.enter_id),
                    (409, enter_id + 100)
                );
                delegate.shared.session.handle_control_frame(reply_frame(
                    bind.serial,
                    MessageType::GatewayInternalBindServiceResp(BindServiceResp {
                        session_id: 42,
                        service_id: SERVICE_ID_TOWN,
                        instance_id: 7,
                        code: bind_code as u32,
                        message: "bind result".to_string(),
                    }),
                ));
                if bind_code != 0 {
                    let data = receiver.recv().await.unwrap();
                    let rollback = try_extract_frame(&mut BytesMut::from(data.as_ref()))
                        .unwrap()
                        .unwrap();
                    let MessageType::GatewayInternalForwardToServerReq(forward) =
                        decode_message(u32::from(rollback.msg_id), &rollback.payload).unwrap()
                    else {
                        panic!("expected town rollback");
                    };
                    let leave = try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
                        .unwrap()
                        .unwrap();
                    assert!(matches!(
                        decode_message(u32::from(leave.msg_id), &leave.payload).unwrap(),
                        MessageType::TownInternalTownLeaveSceneReq(_)
                    ));
                    reply_from_town(
                        &delegate.shared.session,
                        leave.serial,
                        TownLeaveSceneResp::default().into(),
                    );
                }
            }
            let result = handle.await.unwrap();
            assert_eq!((result.code, result.enter_id), (expected_code, enter_id));
            if expected_code == 0 {
                assert_eq!(result.scene, snapshot.scene);
                assert_eq!(result.players, snapshot.players);
                assert_eq!(delegate.shared.town_instance_for_session(42), Some(7));
            } else {
                assert!(result.scene.is_none() && result.players.is_empty());
                assert_eq!(delegate.shared.town_instance_for_session(42), None);
            }
            assert!(
                receiver.try_recv().is_err(),
                "unexpected additional bind or rollback"
            );
        }
    }

    #[tokio::test]
    async fn enter_scene_rejects_zero_and_echoes_ids_for_local_and_transport_errors() {
        let delegate = test_delegate();
        let zero = delegate.handle_enter_scene(enter_request(0)).await;
        assert_eq!((zero.code, zero.enter_id), (400, 0));
        *delegate.account_id.lock().unwrap() = Some(100);
        let no_character = delegate.handle_enter_scene(enter_request(9)).await;
        assert_eq!((no_character.code, no_character.enter_id), (402, 9));
        *delegate.selected_character.lock().unwrap() = Some(CharacterInfo::default());
        let disconnected = delegate.handle_enter_scene(enter_request(10)).await;
        assert_eq!((disconnected.code, disconnected.enter_id), (-1, 10));
    }

    #[tokio::test]
    async fn enter_scene_requires_login() {
        let delegate = test_delegate();
        let resp = delegate.handle_enter_scene(enter_request(1)).await;

        assert_eq!(resp.code, 401);
        assert_eq!(resp.enter_id, 1);
        assert!(resp.players.is_empty());
    }

    #[tokio::test]
    async fn enter_scene_rejected_while_in_battle() {
        let delegate = test_delegate();
        *delegate.account_id.lock().unwrap() = Some(100);
        *delegate.selected_character.lock().unwrap() = Some(CharacterInfo::default());
        delegate.shared.bind_battle_session(42, 5, 1);

        let resp = delegate.handle_enter_scene(enter_request(2)).await;
        assert_eq!(resp.code, 405);
        assert_eq!(resp.enter_id, 2);
    }

    #[tokio::test]
    async fn enter_scene_rejected_while_disconnected_battle_pending() {
        let delegate = test_delegate();
        *delegate.account_id.lock().unwrap() = Some(100);
        *delegate.selected_character.lock().unwrap() = Some(CharacterInfo::default());
        delegate.shared.bind_player_battle(
            100,
            crate::game_shared::ActivePlayerBattle {
                battle_id: 5,
                battle_instance_id: 1,
                room_id: 30002,
                character_id: 1,
                class_ids: vec![],
            },
        );

        let resp = delegate.handle_enter_scene(enter_request(3)).await;
        assert_eq!(resp.code, 405);
        assert_eq!(resp.enter_id, 3);
    }

    #[tokio::test]
    async fn enter_scene_rejected_during_transition() {
        let delegate = test_delegate();
        *delegate.account_id.lock().unwrap() = Some(100);
        *delegate.selected_character.lock().unwrap() = Some(CharacterInfo::default());
        let _guard = delegate.shared.try_begin_transition(&[42]).unwrap();

        let resp = delegate.handle_enter_scene(enter_request(4)).await;
        assert_eq!(resp.code, 409);
        assert_eq!(resp.enter_id, 4);
    }

    #[tokio::test]
    async fn leave_town_scene_without_town_binding_is_success() {
        let delegate = test_delegate();
        *delegate.account_id.lock().unwrap() = Some(100);

        let left = delegate.leave_town_scene(false).await;

        assert!(left);
    }

    #[tokio::test]
    async fn leave_town_removes_party_even_without_town_binding() {
        let delegate = test_delegate();
        *delegate.account_id.lock().unwrap() = Some(100);
        delegate
            .shared
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 42);
        delegate.shared.bind_town_session(42, 7);
        let party = delegate.shared.create_party(
            "Party".to_string(),
            crate::game_shared::PartyMember {
                player_id: 100,
                character_id: 11,
                name: "Alice".to_string(),
                class_id: 1,
                profession_id: 0,
                level: 10,
                online: true,
            },
            &crate::game_shared::PartyPresence {
                participants: vec![(100, 42)],
                town_instance_id: 7,
            },
        );
        assert!(party.is_ok());
        delegate.shared.clear_town_session(42);

        let response = delegate.handle_leave_scene(LeaveSceneReq {}).await;

        assert_eq!(response.code, 0);
        assert_eq!(delegate.shared.party_for_player(100), None);
    }

    #[tokio::test]
    async fn grouped_reentry_uses_accepted_scene_instead_of_requested_scene() {
        for (requested_map, accepted_map, removed) in [(2002, 1001, false), (1001, 2002, true)] {
            let delegate = grouped_delegate();
            let party = delegate.shared.party_for_player(100).unwrap();
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            delegate.shared.session.set_gateway_tx(sender);
            let running = delegate.clone();
            let task = tokio::spawn(async move {
                let mut request = enter_request(11);
                request.map_id = requested_map;
                running.handle_enter_scene(request).await
            });
            reply_original_presence(&delegate, &mut receiver).await;
            let (enter, message) = next_request(&mut receiver).await;
            assert!(matches!(
                message,
                MessageType::TownInternalTownEnterSceneReq(_)
            ));
            reply_enter(&delegate, enter.serial, accepted_map);
            let (bind, message) = next_request(&mut receiver).await;
            assert!(matches!(
                message,
                MessageType::GatewayInternalBindServiceReq(_)
            ));
            reply_bind(&delegate, bind.serial, 0);
            let response = task.await.unwrap();
            assert_eq!(response.code, 0);
            assert_eq!(response.scene, Some(scene(accepted_map)));
            assert_eq!(
                delegate.shared.party_for_player(100),
                (!removed).then_some(party)
            );
            assert_no_more_requests(&mut receiver);
        }
    }

    #[tokio::test]
    async fn grouped_reentry_to_another_town_instance_removes_party_after_acceptance() {
        let delegate = grouped_delegate();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        delegate.shared.session.set_gateway_tx(sender);
        let running = delegate.clone();
        let task = tokio::spawn(async move { running.handle_enter_scene(enter_request(11)).await });

        reply_original_presence(&delegate, &mut receiver).await;
        let (enter, message) = next_request(&mut receiver).await;
        assert!(matches!(
            message,
            MessageType::TownInternalTownEnterSceneReq(_)
        ));
        reply_enter_on_instance(&delegate, enter.serial, 1001, 8);
        let (bind, message) = next_request(&mut receiver).await;
        let MessageType::GatewayInternalBindServiceReq(request) = message else {
            panic!("expected gateway bind for replacement Town instance");
        };
        assert_eq!(request.target_instance_id, 8);
        reply_bind_on_instance(&delegate, bind.serial, 0, 8);

        let response = task.await.unwrap();
        assert_eq!(response.code, 0);
        assert_eq!(delegate.shared.party_for_player(100), None);
        assert_eq!(delegate.shared.town_instance_for_session(42), Some(8));
    }

    #[tokio::test]
    async fn mismatched_bind_response_does_not_commit_town_binding() {
        let delegate = grouped_delegate();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        delegate.shared.session.set_gateway_tx(sender);
        let running = delegate.clone();
        let task = tokio::spawn(async move { running.handle_enter_scene(enter_request(11)).await });

        reply_original_presence(&delegate, &mut receiver).await;
        let (enter, message) = next_request(&mut receiver).await;
        assert!(matches!(
            message,
            MessageType::TownInternalTownEnterSceneReq(_)
        ));
        reply_enter_on_instance(&delegate, enter.serial, 1001, 8);
        let (bind, message) = next_request(&mut receiver).await;
        assert!(matches!(
            message,
            MessageType::GatewayInternalBindServiceReq(_)
        ));
        reply_bind_on_instance(&delegate, bind.serial, 0, 7);

        let (rollback, message) = next_request_to_town_instance(&mut receiver, 8).await;
        assert!(matches!(
            message,
            MessageType::TownInternalTownLeaveSceneReq(_)
        ));
        reply_from_town_instance(
            &delegate.shared.session,
            rollback.serial,
            TownLeaveSceneResp::default().into(),
            8,
        );
        let response = task.await.unwrap();
        assert_eq!(response.code, -1);
        assert_eq!(delegate.shared.town_instance_for_session(42), Some(7));
    }

    #[tokio::test]
    async fn grouped_lost_enter_reply_reconciles_only_authoritative_accepted_presence() {
        let mut foreign_player = presence(Some(scene(2002)), 11, 11);
        foreign_player.player_ids = vec![200];
        let mut malformed = presence(Some(scene(2002)), 11, 11);
        malformed.accepted_enter_ids.clear();
        let mut wrong_player_info = presence(Some(scene(2002)), 11, 11);
        wrong_player_info.players[0].player_id = 200;
        let mut malformed_absence = presence(None, 11, 0);
        malformed_absence.player_ids.push(200);
        malformed_absence.enter_ids.push(11);
        malformed_absence.accepted_enter_ids.push(0);
        let mut unavailable = presence(None, 11, 0);
        unavailable.code = 503;
        for (snapshot, removed) in [
            (presence(Some(scene(2002)), 11, 11), true),
            (presence(Some(scene(1001)), 11, 11), false),
            (presence(Some(scene(1001)), 11, 1), false),
            (presence(None, 11, 0), true),
            (presence(Some(scene(2002)), 11, 0), false),
            (foreign_player, false),
            (malformed, false),
            (wrong_player_info, false),
            (malformed_absence, false),
            (unavailable, false),
        ] {
            let delegate = grouped_delegate();
            let party = delegate.shared.party_for_player(100).unwrap();
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            delegate.shared.session.set_gateway_tx(sender.clone());
            let running = delegate.clone();
            let task =
                tokio::spawn(async move { running.handle_enter_scene(enter_request(11)).await });
            reply_original_presence(&delegate, &mut receiver).await;
            let (_, message) = next_request(&mut receiver).await;
            assert!(matches!(
                message,
                MessageType::TownInternalTownEnterSceneReq(_)
            ));
            // Cancel the correlated reply while keeping the mock transport available for reconciliation.
            delegate.shared.session.clear_gateway_tx();
            delegate.shared.session.set_gateway_tx(sender);
            let (query, message) = next_request(&mut receiver).await;
            assert!(matches!(
                message,
                MessageType::TownInternalTownScenePlayersReq(_)
            ));
            reply_from_town(&delegate.shared.session, query.serial, snapshot.into());
            let response = task.await.unwrap();
            assert_eq!((response.code, response.enter_id), (-1, 11));
            assert_eq!(
                delegate.shared.party_for_player(100),
                (!removed).then_some(party)
            );
            assert_eq!(delegate.shared.town_instance_for_session(42), Some(7));
            assert_no_more_requests(&mut receiver);
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum EnterWait {
        OriginalPresence,
        Enter,
        Reconciliation,
        Bind,
    }

    #[tokio::test]
    async fn stale_enter_replies_cannot_remove_or_rebind_replacement_sessions_and_parties() {
        for (wait, bind_code) in [
            (EnterWait::OriginalPresence, 0),
            (EnterWait::Enter, 0),
            (EnterWait::Reconciliation, 0),
            (EnterWait::Bind, 0),
            (EnterWait::Bind, 403),
        ] {
            for replaced in [false, true] {
                let delegate = grouped_delegate();
                let original_party = delegate.shared.party_for_player(100).unwrap();
                let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
                delegate.shared.session.set_gateway_tx(sender.clone());
                let running = delegate.clone();
                let task =
                    tokio::spawn(
                        async move { running.handle_enter_scene(enter_request(11)).await },
                    );
                let (pending, _) = if wait == EnterWait::OriginalPresence {
                    next_request(&mut receiver).await
                } else {
                    reply_original_presence(&delegate, &mut receiver).await;
                    let (enter, message) = next_request(&mut receiver).await;
                    assert!(matches!(
                        message,
                        MessageType::TownInternalTownEnterSceneReq(_)
                    ));
                    match wait {
                        EnterWait::Enter => (enter, message),
                        EnterWait::Reconciliation => {
                            delegate.shared.session.clear_gateway_tx();
                            delegate.shared.session.set_gateway_tx(sender);
                            let (query, message) = next_request(&mut receiver).await;
                            assert!(matches!(
                                message,
                                MessageType::TownInternalTownScenePlayersReq(_)
                            ));
                            (query, message)
                        }
                        EnterWait::Bind => {
                            reply_enter(&delegate, enter.serial, 1001);
                            let (bind, message) = next_request(&mut receiver).await;
                            assert!(matches!(
                                message,
                                MessageType::GatewayInternalBindServiceReq(_)
                            ));
                            (bind, message)
                        }
                        EnterWait::OriginalPresence => unreachable!(),
                    }
                };
                let expected_party = if replaced {
                    replace_session_party(&delegate)
                } else {
                    delegate.shared.on_server_online(SERVICE_ID_TOWN, 7);
                    original_party
                };
                match wait {
                    EnterWait::OriginalPresence | EnterWait::Reconciliation => {
                        reply_from_town(
                            &delegate.shared.session,
                            pending.serial,
                            presence(Some(scene(2002)), 11, 11).into(),
                        );
                    }
                    EnterWait::Enter => reply_enter(&delegate, pending.serial, 2002),
                    EnterWait::Bind => reply_bind(&delegate, pending.serial, bind_code),
                }
                let response = task.await.unwrap();
                assert_eq!(response.code, if replaced { 401 } else { 409 });
                assert_eq!(delegate.shared.party_for_player(100), Some(expected_party));
                assert_eq!(
                    delegate
                        .shared
                        .town_instance_for_session(if replaced { 99 } else { 42 }),
                    Some(7)
                );
                assert_no_more_requests(&mut receiver);
            }
        }
    }

    #[tokio::test]
    async fn ordinary_leave_rejects_both_battle_indices_before_absent_town_party_cleanup() {
        for session_battle in [false, true] {
            let delegate = grouped_delegate();
            let party = delegate.shared.party_for_player(100).unwrap();
            delegate
                .shared
                .set_party_dungeon(party.party_id, 100, true)
                .unwrap();
            let party = delegate.shared.party_for_player(100).unwrap();
            delegate.shared.clear_town_session(42);
            if session_battle {
                delegate.shared.bind_battle_session(42, 5, 1);
            } else {
                delegate.shared.bind_player_battle(
                    100,
                    crate::game_shared::ActivePlayerBattle {
                        battle_id: 5,
                        battle_instance_id: 1,
                        room_id: 20017,
                        character_id: 11,
                        class_ids: vec![1],
                    },
                );
            }
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            delegate.shared.session.set_gateway_tx(sender);
            assert_eq!(
                delegate.handle_leave_scene(LeaveSceneReq {}).await.code,
                405
            );
            assert_eq!(delegate.shared.party_for_player(100), Some(party));
            assert_no_more_requests(&mut receiver);
        }
    }

    #[tokio::test]
    async fn leave_without_town_requires_current_login_and_preserves_coordinated_membership() {
        let delegate = grouped_delegate();
        let party = delegate.shared.party_for_player(100).unwrap();
        delegate.shared.clear_town_session(42);
        assert!(delegate.leave_town_scene(false).await);
        assert_eq!(delegate.shared.party_for_player(100), Some(party.clone()));
        let replacement = replace_session_party(&delegate);
        assert_eq!(
            delegate.handle_leave_scene(LeaveSceneReq {}).await.code,
            401
        );
        assert!(!delegate.leave_town_scene(true).await);
        assert_eq!(
            delegate.shared.party_for_player(100),
            Some(replacement.clone())
        );
        *delegate.account_id.lock().unwrap() = None;
        assert_eq!(
            delegate.handle_leave_scene(LeaveSceneReq {}).await.code,
            401
        );
        assert_eq!(delegate.shared.party_for_player(100), Some(replacement));
    }

    #[tokio::test]
    async fn leave_delegates_one_rpc_and_reconciles_a_lost_reply_before_gateway_unbinding() {
        for remove_party in [false, true] {
            for lost_reply in [false, true] {
                let delegate = grouped_delegate();
                let party = delegate.shared.party_for_player(100).unwrap();
                let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
                delegate.shared.session.set_gateway_tx(sender.clone());
                let running = delegate.clone();
                let task =
                    tokio::spawn(async move { running.leave_town_scene(remove_party).await });
                let (leave, message) = next_request(&mut receiver).await;
                assert!(matches!(
                    message,
                    MessageType::TownInternalTownLeaveSceneReq(_)
                ));
                if lost_reply {
                    delegate.shared.session.clear_gateway_tx();
                    delegate.shared.session.set_gateway_tx(sender);
                    let (query, message) = next_request(&mut receiver).await;
                    assert!(matches!(
                        message,
                        MessageType::TownInternalTownScenePlayersReq(_)
                    ));
                    reply_from_town(
                        &delegate.shared.session,
                        query.serial,
                        presence(None, 1, 0).into(),
                    );
                } else {
                    reply_from_town(
                        &delegate.shared.session,
                        leave.serial,
                        TownLeaveSceneResp::default().into(),
                    );
                }
                let (unbind, message) = next_request(&mut receiver).await;
                let MessageType::GatewayInternalUnbindServiceReq(request) = message else {
                    panic!("expected Town gateway unbind");
                };
                assert_eq!(
                    (request.session_id, request.service_id),
                    (42, SERVICE_ID_TOWN)
                );
                delegate.shared.session.handle_control_frame(reply_frame(
                    unbind.serial,
                    UnbindServiceResp {
                        session_id: 42,
                        service_id: SERVICE_ID_TOWN,
                        code: 0,
                        ..Default::default()
                    }
                    .into(),
                ));
                assert!(task.await.unwrap());
                assert_eq!(delegate.shared.town_instance_for_session(42), None);
                assert_eq!(
                    delegate.shared.party_for_player(100),
                    (!remove_party).then_some(party)
                );
                assert_no_more_requests(&mut receiver);
            }
        }
    }

    #[tokio::test]
    async fn stale_leave_reply_preserves_replacement_party_and_town_binding() {
        for replaced in [false, true] {
            let delegate = grouped_delegate();
            let party = delegate.shared.party_for_player(100).unwrap();
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            delegate.shared.session.set_gateway_tx(sender);
            let running = delegate.clone();
            let task = tokio::spawn(async move { running.leave_town_scene(true).await });
            let (leave, message) = next_request(&mut receiver).await;
            assert!(matches!(
                message,
                MessageType::TownInternalTownLeaveSceneReq(_)
            ));
            let expected_party = if replaced {
                replace_session_party(&delegate)
            } else {
                delegate.shared.on_server_online(SERVICE_ID_TOWN, 7);
                party
            };
            reply_from_town(
                &delegate.shared.session,
                leave.serial,
                TownLeaveSceneResp::default().into(),
            );
            assert!(!task.await.unwrap());
            assert_eq!(delegate.shared.party_for_player(100), Some(expected_party));
            assert_eq!(
                delegate
                    .shared
                    .town_instance_for_session(if replaced { 99 } else { 42 }),
                Some(7)
            );
            assert_no_more_requests(&mut receiver);
        }
    }

    #[tokio::test]
    async fn lost_leave_reply_with_player_still_present_preserves_membership_and_gateway_route() {
        let delegate = grouped_delegate();
        let party = delegate.shared.party_for_player(100).unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        delegate.shared.session.set_gateway_tx(sender.clone());
        let running = delegate.clone();
        let task = tokio::spawn(async move { running.handle_leave_scene(LeaveSceneReq {}).await });
        let (_, message) = next_request(&mut receiver).await;
        assert!(matches!(
            message,
            MessageType::TownInternalTownLeaveSceneReq(_)
        ));
        delegate.shared.session.clear_gateway_tx();
        delegate.shared.session.set_gateway_tx(sender);
        let (query, message) = next_request(&mut receiver).await;
        assert!(matches!(
            message,
            MessageType::TownInternalTownScenePlayersReq(_)
        ));
        reply_from_town(
            &delegate.shared.session,
            query.serial,
            presence(Some(scene(1001)), 1, 1).into(),
        );
        assert_eq!(task.await.unwrap().code, -1);
        assert_eq!(delegate.shared.party_for_player(100), Some(party));
        assert_eq!(delegate.shared.town_instance_for_session(42), Some(7));
        assert_no_more_requests(&mut receiver);
    }

    #[tokio::test]
    async fn late_unbind_reply_does_not_clear_a_new_town_binding_or_replacement_party() {
        for replaced in [false, true] {
            let delegate = grouped_delegate();
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            delegate.shared.session.set_gateway_tx(sender);
            let running = delegate.clone();
            let task = tokio::spawn(async move { running.leave_town_scene(true).await });
            let (leave, message) = next_request(&mut receiver).await;
            assert!(matches!(
                message,
                MessageType::TownInternalTownLeaveSceneReq(_)
            ));
            reply_from_town(
                &delegate.shared.session,
                leave.serial,
                TownLeaveSceneResp::default().into(),
            );
            let (unbind, message) = next_request(&mut receiver).await;
            assert!(matches!(
                message,
                MessageType::GatewayInternalUnbindServiceReq(_)
            ));
            assert_eq!(delegate.shared.party_for_player(100), None);
            let session_id = if replaced {
                delegate
                    .shared
                    .account_sessions
                    .lock()
                    .unwrap()
                    .insert(100, 99);
                99
            } else {
                delegate.shared.on_server_online(SERVICE_ID_TOWN, 7);
                42
            };
            let replacement = create_test_party(&delegate.shared, session_id);
            delegate.shared.session.handle_control_frame(reply_frame(
                unbind.serial,
                UnbindServiceResp {
                    session_id: 42,
                    service_id: SERVICE_ID_TOWN,
                    ..Default::default()
                }
                .into(),
            ));
            assert!(!task.await.unwrap());
            assert_eq!(delegate.shared.party_for_player(100), Some(replacement));
            assert_eq!(
                delegate.shared.town_instance_for_session(session_id),
                Some(7)
            );
            assert_no_more_requests(&mut receiver);
        }
    }
}
