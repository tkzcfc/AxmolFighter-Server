use backend_framework::codec::{BackendFrame, encode_frame, try_extract_frame};
use backend_framework::connection_identity::ConnectionIdentity;
use backend_framework::delegate::BackendDelegate;
use backend_framework::service_id::SERVICE_ID_GAME;
use backend_framework::session::BackendSession;
use backend_framework::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};
use bytes::BytesMut;
use protocol::gateway_internal::{BindServiceResp, ForwardToServerReq, UnbindServiceResp};
use protocol::message_map::{decode_message, encode_message};
use protocol::town_internal::{TownEnterSceneResp, TownLeaveSceneResp, TownScenePlayersResp};
use protocol::types::{
    CharacterInfo, SceneEnterType, SceneInfo, TownMovement, TownPlayerInfo, TownVec3,
};
use sqlx::postgres::PgPoolOptions;

use super::*;
use crate::game_shared::GameShared;

fn town_character() -> CharacterInfo {
    CharacterInfo {
        current_weapon_id: Some(0),
        class_id: 1,
        profession_id: 1,
        ..Default::default()
    }
}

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
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(100, 42);
    let (identity, owner) = ConnectionIdentity::issue_owned(42);
    let player = PlayerSessionDelegate::new(42, shared, identity);
    player.bind_fixture_identity(owner);
    player
}

tokio::task_local! {
    static OFFLINE_BEFORE_ENTER_COMMIT: bool;
}

pub(super) fn offline_before_enter_commit(shared: &GameShared, instance: u32) {
    if let Ok(restart) = OFFLINE_BEFORE_ENTER_COMMIT.try_with(|restart| *restart) {
        shared.handle_town_server_offline(instance);
        if restart {
            shared.on_server_online(SERVICE_ID_TOWN, instance);
        }
        assert!(shared.domain.town.town_sessions.lock().unwrap().is_empty());
        assert!(
            shared
                .domain
                .town
                .town_instance_sessions
                .lock()
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn ordinary_enter_commit_rejects_offline_even_after_same_instance_restart() {
    for existing in [false, true] {
        for restart in [false, true] {
            let delegate = test_delegate();
            *delegate.account_id.lock().unwrap() = Some(100);
            *delegate.selected_character.lock().unwrap() = Some(town_character());
            let shared = &delegate.shared;
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            shared.session.set_gateway_tx(sender);
            let town = &shared.domain.town;
            shared.on_server_online(SERVICE_ID_TOWN, 7);
            if existing {
                town.bind_town_session(42, 7);
            }
            let epoch = town.town_service_epoch();
            let enter = OFFLINE_BEFORE_ENTER_COMMIT
                .scope(restart, delegate.handle_enter_scene(enter_request(11)));
            let replies = async {
                let (enter, message) =
                    next_request_to_town_instance(&mut receiver, if existing { 7 } else { -1 })
                        .await;
                assert!(
                    matches!(message, MessageType::TownInternalTownEnterSceneReq(req)
                    if (req.enter_id, req.session_id, req.player_id) == (11, 42, 100))
                );
                reply_enter(&delegate, enter.serial, 1001);
                let (bind, message) = next_request(&mut receiver).await;
                assert!(
                    matches!(message, MessageType::GatewayInternalBindServiceReq(req)
                    if (req.session_id, req.service_id, req.target_instance_id) == (42, SERVICE_ID_TOWN, 7))
                );
                reply_bind(&delegate, bind.serial, 0);
            };
            let (result, ()) = tokio::join!(enter, replies);
            assert_eq!(
                (result.enter_id, result.code, result.message.as_str()),
                (11, 409, "town service changed during scene transition"),
                "existing={existing} restart={restart}"
            );
            assert_eq!(town.town_service_epoch(), epoch + 1 + u128::from(restart));
            assert_eq!(
                town.town_service_lifecycle.lock().unwrap().instances[&7],
                restart
            );
            assert!(town.town_sessions.lock().unwrap().is_empty());
            assert!(town.town_instance_sessions.lock().unwrap().is_empty());
        }
    }
}

fn create_test_party(shared: &GameShared, session_id: u32) -> crate::domain::party::PartySnapshot {
    shared.domain.town.bind_town_session(session_id, 7);
    shared
        .create_party(
            "Party".to_string(),
            crate::domain::party::PartyMember {
                player_id: 100,
                character_id: 11,
                name: "Alice".to_string(),
                class_id: 1,
                profession_id: 0,
                level: 10,
                online: true,
            },
            &crate::domain::party::PartyPresence {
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
        current_weapon_id: Some(0),
        character_id: 11,
        class_id: 1,
        profession_id: 1,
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
                appearance: Some(protocol::types::TownAppearance {
                    current_weapon_id: Some(0),
                    ..Default::default()
                }),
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

fn replace_session_party(delegate: &PlayerSessionDelegate) -> crate::domain::party::PartySnapshot {
    delegate
        .shared
        .account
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
        *delegate.selected_character.lock().unwrap() = Some(town_character());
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
                appearance: town_request.appearance.clone(),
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
            assert_eq!(
                delegate.shared.domain.town.town_instance_for_session(42),
                Some(7)
            );
        } else {
            assert!(result.scene.is_none() && result.players.is_empty());
            assert_eq!(
                delegate.shared.domain.town.town_instance_for_session(42),
                None
            );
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
    *delegate.selected_character.lock().unwrap() = Some(town_character());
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
    *delegate.selected_character.lock().unwrap() = Some(town_character());
    delegate.shared.domain.battle.bind_battle_session(42, 5, 1);

    let resp = delegate.handle_enter_scene(enter_request(2)).await;
    assert_eq!(resp.code, 405);
    assert_eq!(resp.enter_id, 2);
}

#[tokio::test]
async fn enter_scene_rejected_while_disconnected_battle_pending() {
    let delegate = test_delegate();
    *delegate.account_id.lock().unwrap() = Some(100);
    *delegate.selected_character.lock().unwrap() = Some(town_character());
    delegate.shared.domain.battle.bind_player_battle(
        100,
        crate::domain::battle::ActivePlayerBattle {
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
    *delegate.selected_character.lock().unwrap() = Some(town_character());
    let _guard = delegate.shared.account.try_begin_transition(&[42]).unwrap();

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
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(100, 42);
    delegate.shared.domain.town.bind_town_session(42, 7);
    let party = delegate.shared.create_party(
        "Party".to_string(),
        crate::domain::party::PartyMember {
            player_id: 100,
            character_id: 11,
            name: "Alice".to_string(),
            class_id: 1,
            profession_id: 0,
            level: 10,
            online: true,
        },
        &crate::domain::party::PartyPresence {
            participants: vec![(100, 42)],
            town_instance_id: 7,
        },
    );
    assert!(party.is_ok());
    delegate.shared.domain.town.clear_town_session(42);

    let response = delegate.handle_leave_scene(LeaveSceneReq {}).await;

    assert_eq!(response.code, 0);
    assert_eq!(delegate.shared.domain.party.party_for_player(100), None);
}

#[tokio::test]
async fn grouped_reentry_uses_accepted_scene_instead_of_requested_scene() {
    for (requested_map, accepted_map, removed) in [(2002, 1001, false), (1001, 2002, true)] {
        let delegate = grouped_delegate();
        let party = delegate.shared.domain.party.party_for_player(100).unwrap();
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
            delegate.shared.domain.party.party_for_player(100),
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
    assert_eq!(delegate.shared.domain.party.party_for_player(100), None);
    assert_eq!(
        delegate.shared.domain.town.town_instance_for_session(42),
        Some(8)
    );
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
    assert_eq!(
        delegate.shared.domain.town.town_instance_for_session(42),
        Some(7)
    );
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
        let party = delegate.shared.domain.party.party_for_player(100).unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        delegate.shared.session.set_gateway_tx(sender.clone());
        let running = delegate.clone();
        let task = tokio::spawn(async move { running.handle_enter_scene(enter_request(11)).await });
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
            delegate.shared.domain.party.party_for_player(100),
            (!removed).then_some(party)
        );
        assert_eq!(
            delegate.shared.domain.town.town_instance_for_session(42),
            Some(7)
        );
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
            let original_party = delegate.shared.domain.party.party_for_player(100).unwrap();
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            delegate.shared.session.set_gateway_tx(sender.clone());
            let running = delegate.clone();
            let task =
                tokio::spawn(async move { running.handle_enter_scene(enter_request(11)).await });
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
            assert_eq!(
                delegate.shared.domain.party.party_for_player(100),
                Some(expected_party)
            );
            assert_eq!(
                delegate
                    .shared
                    .domain
                    .town
                    .town_instance_for_session(if replaced { 99 } else { 42 }),
                Some(7)
            );
            assert_no_more_requests(&mut receiver);
        }
    }
}

#[tokio::test]
async fn same_instance_rebind_during_enter_still_allows_party_removal_and_bind() {
    characterize_same_instance_rebind(EnterWait::Enter, 0).await;
}

#[tokio::test]
async fn same_instance_rebind_during_bind_is_replaced_on_success_or_cleared_on_rollback() {
    for code in [0, 403] {
        characterize_same_instance_rebind(EnterWait::Bind, code).await;
    }
}

async fn characterize_same_instance_rebind(wait: EnterWait, bind_code: u32) {
    let delegate = grouped_delegate();
    let shared = &delegate.shared;
    let town = &shared.domain.town;
    let binding = || town.town_sessions.lock().unwrap()[&42];
    let original = binding();
    let epoch = town.town_service_epoch();
    let party = shared.domain.party.party_for_player(100).unwrap();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    let running = delegate.clone();
    let task = tokio::spawn(async move { running.handle_enter_scene(enter_request(11)).await });
    reply_original_presence(&delegate, &mut receiver).await;
    let (enter, message) = next_request(&mut receiver).await;
    let MessageType::TownInternalTownEnterSceneReq(req) = message else {
        panic!("expected Town enter");
    };
    assert_eq!((req.session_id, req.player_id, req.enter_id), (42, 100, 11));

    // Inject a local write while the ordinary transition guard is still held.
    let rebind = || {
        assert!(shared.account.try_begin_transition(&[42]).is_none());
        assert!(delegate.live_on_this_session(100));
        assert_eq!(
            shared.domain.party.party_for_player(100).as_ref(),
            Some(&party)
        );
        assert!(binding() == original);
        town.bind_town_session(42, 7);
        let rebound = binding();
        assert_eq!((original.instance_id, rebound.instance_id), (7, 7));
        assert!(rebound != original);
        assert_eq!(town.town_service_epoch(), epoch);
        rebound
    };
    let (accepted_map, before_reply) = match wait {
        EnterWait::Enter => (2002, rebind()),
        EnterWait::Bind => (1001, original),
        _ => unreachable!(),
    };
    reply_enter(&delegate, enter.serial, accepted_map);
    let (bind, message) = next_request(&mut receiver).await;
    let MessageType::GatewayInternalBindServiceReq(req) = message else {
        panic!("expected gateway Town bind");
    };
    assert_eq!(
        (req.session_id, req.service_id, req.target_instance_id),
        (42, SERVICE_ID_TOWN, 7)
    );
    assert!(binding() == before_reply);
    let rebound = if wait == EnterWait::Bind {
        rebind()
    } else {
        before_reply
    };
    let expected_party = (wait == EnterWait::Bind).then_some(party);
    assert_eq!(shared.domain.party.party_for_player(100), expected_party);
    reply_bind(&delegate, bind.serial, bind_code);
    if bind_code == 403 {
        let (leave, message) = next_request(&mut receiver).await;
        let MessageType::TownInternalTownLeaveSceneReq(req) = message else {
            panic!("expected Town rollback");
        };
        assert_eq!((req.session_id, req.player_id), (42, 100));
        assert!(binding() == rebound);
        reply_from_town(
            &shared.session,
            leave.serial,
            TownLeaveSceneResp::default().into(),
        );
    }
    let response = task.await.unwrap();
    assert_eq!((response.enter_id, response.code), (11, bind_code as i32));
    assert!(response.players.is_empty());
    if bind_code == 0 {
        assert!(response.message.is_empty());
        assert_eq!(response.scene, Some(scene(accepted_map)));
        let committed = binding();
        assert_eq!(committed.instance_id, 7);
        assert!(committed != rebound && committed != original);
        assert_eq!(
            town.town_instance_sessions.lock().unwrap()[&7],
            std::collections::HashSet::from([42])
        );
    } else {
        assert_eq!(response.message, "town server unavailable");
        assert!(response.scene.is_none());
        assert!(!town.session_in_town(42));
        assert!(!town.town_instance_sessions.lock().unwrap().contains_key(&7));
    }
    assert_eq!(town.town_service_epoch(), epoch);
    assert!(delegate.live_on_this_session(100));
    assert_eq!(shared.domain.party.party_for_player(100), expected_party);
    assert_no_more_requests(&mut receiver);
}

#[tokio::test]
async fn ordinary_leave_rejects_both_battle_indices_before_absent_town_party_cleanup() {
    for session_battle in [false, true] {
        let delegate = grouped_delegate();
        let party = delegate.shared.domain.party.party_for_player(100).unwrap();
        delegate
            .shared
            .set_party_dungeon(party.party_id, 100, true)
            .unwrap();
        let party = delegate.shared.domain.party.party_for_player(100).unwrap();
        delegate.shared.domain.town.clear_town_session(42);
        if session_battle {
            delegate.shared.domain.battle.bind_battle_session(42, 5, 1);
        } else {
            delegate.shared.domain.battle.bind_player_battle(
                100,
                crate::domain::battle::ActivePlayerBattle {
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
        assert_eq!(
            delegate.shared.domain.party.party_for_player(100),
            Some(party)
        );
        assert_no_more_requests(&mut receiver);
    }
}

#[tokio::test]
async fn leave_without_town_requires_current_login_and_preserves_coordinated_membership() {
    let delegate = grouped_delegate();
    let party = delegate.shared.domain.party.party_for_player(100).unwrap();
    delegate.shared.domain.town.clear_town_session(42);
    assert!(delegate.leave_town_scene(false).await);
    assert_eq!(
        delegate.shared.domain.party.party_for_player(100),
        Some(party.clone())
    );
    let replacement = replace_session_party(&delegate);
    assert_eq!(
        delegate.handle_leave_scene(LeaveSceneReq {}).await.code,
        401
    );
    assert!(!delegate.leave_town_scene(true).await);
    assert_eq!(
        delegate.shared.domain.party.party_for_player(100),
        Some(replacement.clone())
    );
    *delegate.account_id.lock().unwrap() = None;
    assert_eq!(
        delegate.handle_leave_scene(LeaveSceneReq {}).await.code,
        401
    );
    assert_eq!(
        delegate.shared.domain.party.party_for_player(100),
        Some(replacement)
    );
}

#[tokio::test]
async fn leave_delegates_one_rpc_and_reconciles_a_lost_reply_before_gateway_unbinding() {
    for remove_party in [false, true] {
        for lost_reply in [false, true] {
            let delegate = grouped_delegate();
            let party = delegate.shared.domain.party.party_for_player(100).unwrap();
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            delegate.shared.session.set_gateway_tx(sender.clone());
            let running = delegate.clone();
            let task = tokio::spawn(async move { running.leave_town_scene(remove_party).await });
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
            assert_eq!(
                delegate.shared.domain.town.town_instance_for_session(42),
                None
            );
            assert_eq!(
                delegate.shared.domain.party.party_for_player(100),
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
        let party = delegate.shared.domain.party.party_for_player(100).unwrap();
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
        assert_eq!(
            delegate.shared.domain.party.party_for_player(100),
            Some(expected_party)
        );
        assert_eq!(
            delegate
                .shared
                .domain
                .town
                .town_instance_for_session(if replaced { 99 } else { 42 }),
            Some(7)
        );
        assert_no_more_requests(&mut receiver);
    }
}

#[tokio::test]
async fn lost_leave_reply_with_player_still_present_preserves_membership_and_gateway_route() {
    let delegate = grouped_delegate();
    let party = delegate.shared.domain.party.party_for_player(100).unwrap();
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
    assert_eq!(
        delegate.shared.domain.party.party_for_player(100),
        Some(party)
    );
    assert_eq!(
        delegate.shared.domain.town.town_instance_for_session(42),
        Some(7)
    );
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
        assert_eq!(delegate.shared.domain.party.party_for_player(100), None);
        let session_id = if replaced {
            delegate
                .shared
                .account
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
        assert_eq!(
            delegate.shared.domain.party.party_for_player(100),
            Some(replacement)
        );
        assert_eq!(
            delegate
                .shared
                .domain
                .town
                .town_instance_for_session(session_id),
            Some(7)
        );
        assert_no_more_requests(&mut receiver);
    }
}
