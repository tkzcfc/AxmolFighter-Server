use std::time::Duration;

use backend_framework::rpc::RpcError;
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_TOWN;
use protocol::game::*;
use protocol::gateway_internal::{BindServiceReq, UnbindServiceReq};
use protocol::message_map::MessageType;
use protocol::town_internal::{TownEnterSceneReq, TownLeaveSceneReq, TownUpdateAppearanceReq};
use protocol::types::{CharacterInfo, DefaultSkin, TownAppearance, TownFashionItem};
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
        // 断线未结束的战斗也算在战斗中：玩家必须先重连回战斗。
        if self.shared.session_in_battle(self.session_id)
            || self.shared.active_battle_for_player(account_id).is_some()
        {
            return Self::enter_scene_error(enter_id, 405, "player is in battle");
        }

        let movement = req.movement;

        let target = self
            .shared
            .town_instance_for_session(self.session_id)
            .map(|instance_id| ServerSource::new(SERVICE_ID_TOWN, instance_id as i32))
            .unwrap_or_else(|| ServerSource::any_instance(SERVICE_ID_TOWN));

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

        let town_resp = match self.shared.request_server(target, town_req).await {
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

        let bind_resp = match self
            .shared
            .request_gateway(MessageType::GatewayInternalBindServiceReq(BindServiceReq {
                session_id: self.session_id,
                service_id: SERVICE_ID_TOWN,
                target_instance_id: town_resp.town_instance_id as i32,
            }))
            .await
        {
            Ok(MessageType::GatewayInternalBindServiceResp(resp)) => resp,
            Ok(_) => {
                warn!("unexpected town bind response type");
                self.rollback_town_enter(town_resp.town_instance_id, account_id)
                    .await;
                return Self::enter_scene_error(enter_id, -1, "invalid bind service response");
            }
            Err(RpcError::Gateway { code, message }) => {
                warn!(
                    "gateway rejected town bind request: code={} message={}",
                    code, message
                );
                self.rollback_town_enter(town_resp.town_instance_id, account_id)
                    .await;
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
                warn!("bind town service failed: {}", err);
                self.rollback_town_enter(town_resp.town_instance_id, account_id)
                    .await;
                return Self::enter_scene_error(enter_id, -1, "town server unavailable");
            }
        };

        if bind_resp.code != 0 {
            self.rollback_town_enter(town_resp.town_instance_id, account_id)
                .await;
            return Self::enter_scene_error(
                enter_id,
                bind_resp.code as i32,
                if bind_resp.message.is_empty() {
                    "town server unavailable"
                } else {
                    &bind_resp.message
                },
            );
        }

        self.shared
            .bind_town_session(self.session_id, town_resp.town_instance_id);

        EnterSceneResp {
            enter_id,
            code: 0,
            message: String::new(),
            scene: town_resp.scene,
            players: town_resp.players,
        }
    }

    /// 处理客户端离开城镇场景请求（进入本地副本等离线战斗时调用）。
    pub(crate) async fn handle_leave_scene(&self, _req: LeaveSceneReq) -> LeaveSceneResp {
        let Some(_transition) = self.shared.try_begin_transition(&[self.session_id]) else {
            return LeaveSceneResp {
                code: 409,
                message: "scene transition in progress".to_string(),
            };
        };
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

        let Some(town_instance_id) = self.shared.town_instance_for_session(self.session_id) else {
            if remove_party {
                self.shared.remove_party_member(account_id);
            }
            return true;
        };

        let leave_req = MessageType::TownInternalTownLeaveSceneReq(TownLeaveSceneReq {
            session_id: self.session_id,
            player_id: account_id,
        });

        let town_resp = match self
            .shared
            .request_server(
                ServerSource::new(SERVICE_ID_TOWN, town_instance_id as i32),
                leave_req,
            )
            .await
        {
            Ok(MessageType::TownInternalTownLeaveSceneResp(resp)) => resp,
            Ok(_) => {
                warn!("unexpected town leave scene response type");
                return false;
            }
            Err(err) => {
                warn!("town leave scene request failed: {}", err);
                return false;
            }
        };

        if town_resp.code != 0 {
            warn!(
                "town leave scene failed: code={} message={}",
                town_resp.code, town_resp.message
            );
            return false;
        }

        if remove_party {
            self.shared.remove_party_member_for_session(self.session_id);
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

        self.shared.clear_town_session(self.session_id);

        match unbind_result {
            Ok(MessageType::GatewayInternalUnbindServiceResp(resp)) if resp.code == 0 => true,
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

    async fn rollback_town_enter(&self, town_instance_id: u32, player_id: i64) {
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
            code,
            message: message.to_string(),
            scene: None,
            players: vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use backend_framework::codec::{BackendFrame, encode_frame, try_extract_frame};
    use backend_framework::service_id::SERVICE_ID_GAME;
    use backend_framework::session::BackendSession;
    use backend_framework::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};
    use bytes::BytesMut;
    use protocol::gateway_internal::{BindServiceResp, ForwardToServerReq};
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
        PlayerSessionDelegate::new(42, shared)
    }

    fn enter_request(enter_id: u64) -> EnterSceneReq {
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

    fn reply_frame(serial: i32, message: MessageType) -> BackendFrame {
        let (msg_id, payload) = encode_message(&message).unwrap();
        BackendFrame {
            cmd: BACKEND_CMD_CONTROL,
            msg_id: msg_id as u16,
            serial: -serial,
            session_id: 0,
            payload: payload.into(),
        }
    }

    fn reply_from_town(session: &BackendSession, serial: i32, message: MessageType) {
        let response = reply_frame(serial, message);
        session.handle_control_frame(reply_frame(
            0,
            MessageType::GatewayInternalForwardToServerReq(ForwardToServerReq {
                target_service_id: SERVICE_ID_GAME,
                target_instance_id: 1,
                source_service_id: SERVICE_ID_TOWN,
                source_instance_id: 7,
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
                name: "Alice".to_string(),
                class_id: 1,
                level: 10,
            },
            &crate::game_shared::PartyPresence {
                participants: vec![(100, 42)],
                town_instance_id: 7,
            },
        );
        assert!(party.is_ok());
        delegate.shared.clear_town_session(42);

        let left = delegate.leave_town_scene(true).await;

        assert!(left);
        assert_eq!(delegate.shared.party_for_player(100), None);
    }
}
