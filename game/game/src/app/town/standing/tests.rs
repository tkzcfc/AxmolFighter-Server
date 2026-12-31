use super::*;
use crate::game_shared::GameShared;
use crate::domain::party::{PartyMember, PartyPresence};
use crate::player::mainline::{NpcId, NpcPlacement};
use backend_framework::connection_identity::ConnectionIdentity;
use backend_framework::delegate::BackendDelegate;
use backend_framework::service_id::{SERVICE_ID_GAME, SERVICE_ID_TOWN};
use backend_framework::session::BackendSession;
use bytes::Bytes;
use protocol::message_map::MessageType;
use protocol::town_internal::{
    TownEnterSceneResp, TownEnterStandingSceneReq, TownEnterStandingSceneResp,
    TownNpcPresenceResp, TownNpcPresenceResult, TownScenePlayersResp,
    town_enter_standing_scene_req::Anchor,
};
use protocol::types::{CharacterInfo, TownMovement, TownPlayerInfo, TownVec3};
use sqlx::postgres::PgPoolOptions;
use std::sync::Arc;
use tokio::sync::mpsc;

use super::super::tests::{
    enter_request, next_request_to_town_instance, reply_bind, reply_frame, reply_from_town, scene,
};

const MAP: u32 = 41;
const INSTANCE: u32 = 7;
const SID: u32 = 42;
const PLAYER: i64 = 100;

mod retry;

async fn solo_fixture() -> (PlayerSessionDelegate, mpsc::UnboundedReceiver<Bytes>, TownScenePlayersResp) {
    let (player, mut receiver) = fixture();
    player.shared.on_server_online(SERVICE_ID_TOWN, INSTANCE);
    let call = player.handle_enter_scene_with_standing(request(11), true);
    let replies = async {
        let (serial, req) = spawn_request(&mut receiver).await;
        reply_from_town(&player.shared.session, serial, confirmed(req, INSTANCE).into());
        let (bind, message) = next_request_to_town_instance(&mut receiver, INSTANCE as i32).await;
        assert!(matches!(message, MessageType::GatewayInternalBindServiceReq(_)));
        reply_bind(&player, bind.serial, 0);
    };
    let (entry, ()) = tokio::join!(call, replies);
    assert_eq!(entry.code, 0);
    player.shared.create_party(
        "Solo".into(),
        PartyMember {
            player_id: PLAYER, character_id: 11, name: "Alice".into(),
            class_id: 1, profession_id: 1, level: 10, online: true,
        },
        &PartyPresence { participants: vec![(PLAYER, SID)], town_instance_id: INSTANCE },
    ).unwrap();
    let snapshot = TownScenePlayersResp {
        scene: entry.scene, players: entry.players, player_ids: vec![PLAYER],
        enter_ids: vec![12], accepted_enter_ids: vec![11],
        standing_enter_id: Some(11), scene_id: Some(1501), ..Default::default()
    };
    (player, receiver, snapshot)
}

#[tokio::test]
async fn disabled_multi_and_ordinary_reentries_do_not_establish_trusted_standing() {
    for (enabled, multi, ordinary) in [(false, false, false), (true, true, false), (true, false, true)] {
        let (player, mut receiver, mut snapshot) = solo_fixture().await;
        let shared = &player.shared;
        if ordinary {
            shared.domain.town.bind_town_session(SID, INSTANCE);
            snapshot.standing_enter_id = None;
        }
        if multi {
            let mut authority = shared.domain.party.party_authority.lock().unwrap();
            let party = authority.party_for(PLAYER).unwrap();
            let now = std::time::Instant::now();
            let other = PartyMember {
                player_id: 200, character_id: 22, ..party.members[0].clone()
            };
            authority.invite(PLAYER, 200, now).unwrap();
            authority.respond(200, PLAYER, party.party_id, true, other, now).unwrap();
        }
        let party = shared.domain.party.party_for_player(PLAYER).unwrap();
        let call = player.handle_enter_scene_with_standing(request(13), enabled);
        let replies = async {
            let serial = original_query(&mut receiver).await;
            reply_from_town(&shared.session, serial, snapshot.into());
            let (frame, message) = next_request_to_town_instance(&mut receiver, INSTANCE as i32).await;
            assert!(matches!(message, MessageType::TownInternalTownEnterSceneReq(req) if req.enter_id == 13));
            reply_from_town(&shared.session, frame.serial, TownEnterSceneResp {
                town_instance_id: INSTANCE, enter_id: 13, scene: Some(scene(MAP)),
                ..Default::default()
            }.into());
            let (bind, message) = next_request_to_town_instance(&mut receiver, INSTANCE as i32).await;
            assert!(matches!(message, MessageType::GatewayInternalBindServiceReq(_)));
            reply_bind(&player, bind.serial, 0);
        };
        assert_eq!(tokio::join!(call, replies).0.code, 0);
        assert_eq!(shared.domain.party.party_for_player(PLAYER), Some(party));
        let selection = shared.account.ready_selection_ref_for_session(SID).unwrap();
        assert!(shared.capture_standing_town_return_anchor(&player.identity, selection).is_none());
    }
}

#[tokio::test]
async fn solo_reentry_rejects_consumed_ids_and_unproven_original_presence_before_spawn() {
    let (player, mut receiver, snapshot) = solo_fixture().await;
    for (id, scene_id, standing_id) in [
        (11, Some(1501), Some(11)),
        (12, Some(1501), Some(11)),
        (13, Some(1502), Some(11)),
        (13, Some(1501), Some(12)),
        (13, Some(1501), None),
    ] {
        let call = player.handle_enter_scene_with_standing(request(id), true);
        let replies = async {
            let serial = original_query(&mut receiver).await;
            let mut original = snapshot.clone();
            original.scene_id = scene_id;
            original.standing_enter_id = standing_id;
            reply_from_town(&player.shared.session, serial, original.into());
        };
        let (response, ()) = tokio::join!(call, replies);
        assert_eq!((response.code, response.enter_id), (409, id));
        assert!(receiver.try_recv().is_err());
    }
}

#[tokio::test]
async fn solo_reentry_rechecks_party_at_presence_spawn_and_gateway_boundaries() {
    #[derive(Clone, Copy, PartialEq)]
    enum Change { Presence, Spawn, Bind, Scene }
    for change in [Change::Presence, Change::Spawn, Change::Bind, Change::Scene] {
        let (player, mut receiver, snapshot) = solo_fixture().await;
        let shared = &player.shared;
        let old = shared.domain.party.party_for_player(PLAYER).unwrap();
        let replace = || {
            let mut authority = shared.domain.party.party_authority.lock().unwrap();
            authority.remove_member(PLAYER).unwrap();
            let next = authority.create(old.name.clone(), old.members[0].clone()).unwrap();
            assert_ne!(next.party_id, old.party_id);
        };
        let call = player.handle_enter_scene_with_standing(request(13), true);
        let replies = async {
            let serial = original_query(&mut receiver).await;
            if change == Change::Presence { replace(); }
            reply_from_town(&shared.session, serial, snapshot.into());
            if change == Change::Presence { return; }
            let (serial, req) = spawn_request(&mut receiver).await;
            let mut response = confirmed(req, INSTANCE);
            if change == Change::Spawn { replace(); }
            if change == Change::Scene { response.scene_id = Some(1502); }
            reply_from_town(&shared.session, serial, response.into());
            if change == Change::Bind {
                let (frame, message) = next_request_to_town_instance(&mut receiver, INSTANCE as i32).await;
                assert!(matches!(message, MessageType::GatewayInternalBindServiceReq(_)));
                replace();
                reply_bind(&player, frame.serial, 0);
            }
        };
        let (resp, ()) = tokio::join!(call, replies);
        assert_eq!(resp.code, 409);
        let current = shared.domain.party.party_for_player(PLAYER).unwrap();
        assert_eq!(current == old, change == Change::Scene);
        let selection = shared.account.ready_selection_ref_for_session(SID).unwrap();
        let anchor = shared.capture_standing_town_return_anchor(&player.identity, selection);
        // Before 61016 the old entry remains untouched; afterwards its proof is stale.
        assert_eq!(anchor.map(|a| a.binding().accepted_enter_id.get()),
            (change == Change::Presence).then_some(11));
        assert!(receiver.try_recv().is_err());
    }
}

async fn original_query(receiver: &mut mpsc::UnboundedReceiver<Bytes>) -> i32 {
    let (frame, message) = next_request_to_town_instance(receiver, INSTANCE as i32).await;
    let MessageType::TownInternalTownScenePlayersReq(req) = message else {
        panic!("expected original Town presence query");
    };
    assert_eq!((req.session_id, req.player_id), (SID, PLAYER));
    frame.serial
}

#[tokio::test]
async fn solo_same_town_reentry_replaces_the_npc_and_departure_binding() {
    let (player, mut receiver, mut snapshot) = solo_fixture().await;
    let shared = &player.shared;
    let party = shared.domain.party.party_for_player(PLAYER).unwrap();
    let selection = shared.account.ready_selection_ref_for_session(SID).unwrap();
    let mut req = request(13);
    req.movement = Some(TownMovement {
        pos: Some(TownVec3 { x: 524, y: 0, z: 236 }), ..Default::default()
    });
    let call = player.handle_enter_scene_with_standing(req, true);
    let replies = async {
        let serial = original_query(&mut receiver).await;
        reply_from_town(&shared.session, serial, snapshot.clone().into());
        let (serial, req) = spawn_request(&mut receiver).await;
        assert_eq!(req.enter_id, 13);
        assert!(shared.capture_standing_town_return_anchor(&player.identity, selection).is_none());
        reply_from_town(&shared.session, serial, confirmed(req, INSTANCE).into());
        let (bind, message) = next_request_to_town_instance(&mut receiver, INSTANCE as i32).await;
        assert!(matches!(message, MessageType::GatewayInternalBindServiceReq(_)));
        assert!(shared.capture_standing_town_return_anchor(&player.identity, selection).is_none());
        reply_bind(&player, bind.serial, 0);
    };
    let (resp, ()) = tokio::join!(call, replies);
    assert_eq!((resp.code, resp.enter_id), (0, 13));
    assert_eq!(resp.players[0].movement.as_ref().unwrap().pos.as_ref().unwrap().x, -7789);
    assert_eq!(shared.domain.party.party_for_player(PLAYER), Some(party));
    assert!(shared.freeze_solo_standing_return(&player.identity, selection, INSTANCE, &snapshot).is_err());
    snapshot.players = resp.players;
    snapshot.enter_ids = vec![13];
    snapshot.accepted_enter_ids = vec![13];
    snapshot.standing_enter_id = Some(13);
    let anchor = shared.freeze_solo_standing_return(&player.identity, selection, INSTANCE, &snapshot)
        .unwrap().unwrap();
    assert_eq!(anchor.binding().accepted_enter_id.get(), 13);
    let placement = NpcPlacement {
        town_id: NonZeroU32::new(MAP).unwrap(), slot: NonZeroU32::new(1).unwrap(),
        npc_id: NpcId(NonZeroU32::new(4).unwrap()),
    };
    let contact = |id| shared.query_town_npc_contact(
        &player.identity, selection, placement, NonZeroU64::new(id).unwrap(),
    );
    assert!(contact(11).await.unwrap().is_none());
    assert!(receiver.try_recv().is_err());
    let reply = async {
        let (frame, message) = next_request_to_town_instance(&mut receiver, INSTANCE as i32).await;
        let MessageType::TownInternalTownNpcPresenceReq(req) = message else {
            panic!("expected fresh NPC check");
        };
        assert_eq!((req.map_id, req.npc_id, req.accepted_enter_id), (MAP, 4, 13));
        reply_from_town(&shared.session, frame.serial, TownNpcPresenceResp {
            result: TownNpcPresenceResult::Eligible as i32,
            scene_id: Some(1501), accepted_enter_id: 13,
        }.into());
    };
    let check = tokio::join!(contact(13), reply).0.unwrap().unwrap();
    assert!(shared.consume_town_npc_contact(check).unwrap().1.is_some());
}

fn fixture() -> (PlayerSessionDelegate, mpsc::UnboundedReceiver<Bytes>) {
    let session = BackendSession::new(SERVICE_ID_GAME, 1);
    let (sender, receiver) = mpsc::unbounded_channel();
    session.set_gateway_tx(sender);
    let shared = GameShared::new(
        PgPoolOptions::new()
            .connect_lazy("postgres://test:test@127.0.0.1/test")
            .unwrap(),
        Arc::new(crate::tables::tests::repository_profession_tables()),
        session,
    );
    let (identity, owner) = ConnectionIdentity::issue_owned(SID);
    let player = PlayerSessionDelegate::new(SID, shared, identity);
    player.bind_fixture_identity(owner);
    *player.account_id.lock().unwrap() = Some(PLAYER);
    player
        .shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(PLAYER, SID);
    player.shared.account.seed_selection_for_test(
        PLAYER,
        SID,
        crate::account::SelectedCharacter::for_test(CharacterInfo {
            character_id: 11,
            class_id: 1,
            profession_id: 1,
            active_pet_id: Some(0),
            current_weapon_id: Some(0),
            ..Default::default()
        }),
    );
    (player, receiver)
}

fn request(enter_id: u64) -> EnterSceneReq {
    EnterSceneReq {
        map_id: MAP,
        ..enter_request(enter_id)
    }
}

fn confirmed(req: TownEnterStandingSceneReq, instance_id: u32) -> TownEnterStandingSceneResp {
    TownEnterStandingSceneResp {
        scene_id: Some(1501),
        entry: Some(TownEnterSceneResp {
            town_instance_id: instance_id,
            enter_id: req.enter_id,
            scene: Some(scene(req.map_id)),
            players: vec![TownPlayerInfo {
                player_id: req.player_id,
                appearance: req.appearance,
                movement: Some(TownMovement {
                    pos: Some(TownVec3 {
                        x: -7789,
                        y: 0,
                        z: -9000,
                    }),
                    vel: Some(Default::default()),
                    ..Default::default()
                }),
                motion_seq: 1,
            }],
            ..Default::default()
        }),
    }
}

async fn spawn_request(
    receiver: &mut mpsc::UnboundedReceiver<Bytes>,
) -> (i32, TownEnterStandingSceneReq) {
    let (frame, message) = next_request_to_town_instance(receiver, INSTANCE as i32).await;
    let MessageType::TownInternalTownEnterStandingSceneReq(req) = message else {
        panic!("expected 61016")
    };
    assert_eq!(
        (req.session_id, req.player_id, req.map_id),
        (SID, PLAYER, MAP)
    );
    assert!(matches!(req.anchor, Some(Anchor::MapSpawn(_))));
    (frame.serial, req)
}

#[test]
fn selector_only_uses_configured_public_npc_maps() {
    let tables = crate::tables::tests::repository_profession_tables();
    let rules = || tables.mainline();
    assert_eq!(mainline_spawn_map(&request(1), rules).unwrap().get(), MAP);
    for req in [
        EnterSceneReq {
            map_id: 42,
            ..request(1)
        },
        EnterSceneReq {
            owner_uid: 5,
            ..request(1)
        },
        EnterSceneReq {
            r#type: SceneEnterType::Home as i32,
            ..request(1)
        },
        EnterSceneReq {
            map_id: 0,
            ..request(1)
        },
    ] {
        assert!(mainline_spawn_map(&req, rules).is_none());
    }
}

#[tokio::test]
async fn enabled_standing_entry_selects_registered_town_and_returns_actual_own_spawn() {
    let (player, mut receiver) = fixture();
    player.shared.on_server_online(SERVICE_ID_TOWN, INSTANCE);
    let call = player.handle_enter_scene_with_standing(request(11), true);
    let replies = async {
        let (serial, req) = spawn_request(&mut receiver).await;
        assert!(player.shared.account.try_begin_transition(&[SID]).is_none());
        reply_from_town(
            &player.shared.session,
            serial,
            confirmed(req, INSTANCE).into(),
        );
        let (bind, message) = next_request_to_town_instance(&mut receiver, INSTANCE as i32).await;
        assert!(
            matches!(message, MessageType::GatewayInternalBindServiceReq(req)
            if (req.session_id, req.service_id, req.target_instance_id) == (SID, SERVICE_ID_TOWN, INSTANCE as i32))
        );
        assert!(!player.shared.domain.town.session_in_town(SID));
        reply_bind(&player, bind.serial, 0);
    };
    let (resp, ()) = tokio::join!(call, replies);
    assert_eq!((resp.code, resp.enter_id), (0, 11));
    assert_eq!(
        resp.players[0]
            .movement
            .as_ref()
            .unwrap()
            .pos
            .as_ref()
            .unwrap()
            .x,
        -7789
    );
    let selection = player
        .shared
        .account
        .ready_selection_ref_for_session(SID)
        .unwrap();
    assert!(
        player
            .shared
            .capture_standing_town_return_anchor(&player.identity, selection)
            .is_some()
    );
}

#[tokio::test]
async fn wrong_town_metadata_and_lost_entry_reply_never_bind_or_fall_back() {
    for lose_reply in [false, true] {
        let (player, mut receiver) = fixture();
        player.shared.on_server_online(SERVICE_ID_TOWN, INSTANCE);
        let call = player.handle_enter_scene_with_standing(request(11), true);
        let replies = async {
            let (serial, req) = spawn_request(&mut receiver).await;
            if lose_reply {
                // Drop the pending RPC without delivering 61017. Reattach the
                // outbound channel to catch fallback attempts on the same request.
                player.shared.session.clear_gateway_tx();
                let (sender, replacement) = mpsc::unbounded_channel();
                player.shared.session.set_gateway_tx(sender);
                receiver = replacement;
            } else {
                reply_from_town(
                    &player.shared.session,
                    serial,
                    confirmed(req, INSTANCE + 1).into(),
                );
            }
        };
        let (resp, ()) = tokio::join!(call, replies);
        assert_ne!(resp.code, 0);
        assert!(!player.shared.domain.town.session_in_town(SID));
        assert!(receiver.try_recv().is_err());
    }
}

#[tokio::test]
async fn no_unique_registered_target_requires_an_existing_concrete_binding() {
    let (player, mut receiver) = fixture();
    let first = player
        .handle_enter_scene_with_standing(request(11), true)
        .await;
    assert_eq!(first.code, 503);
    player.shared.on_server_online(SERVICE_ID_TOWN, INSTANCE);
    player
        .shared
        .on_server_online(SERVICE_ID_TOWN, INSTANCE + 1);
    let ambiguous = player
        .handle_enter_scene_with_standing(request(12), true)
        .await;
    assert_eq!(ambiguous.code, 503);
    assert!(receiver.try_recv().is_err());

    player.shared.domain.town.bind_town_session(SID, INSTANCE);
    let call = player.handle_enter_scene_with_standing(request(13), true);
    let replies = async {
        let (serial, req) = spawn_request(&mut receiver).await;
        assert_eq!(req.enter_id, 13);
        reply_from_town(
            &player.shared.session,
            serial,
            confirmed(req, INSTANCE).into(),
        );
        let (bind, message) = next_request_to_town_instance(&mut receiver, INSTANCE as i32).await;
        assert!(matches!(
            message,
            MessageType::GatewayInternalBindServiceReq(_)
        ));
        reply_bind(&player, bind.serial, 0);
    };
    let (resp, ()) = tokio::join!(call, replies);
    assert_eq!(resp.code, 0);
}

#[tokio::test]
async fn wrong_gateway_ack_never_commits_a_route() {
    let (player, mut receiver) = fixture();
    player.shared.on_server_online(SERVICE_ID_TOWN, INSTANCE);
    let call = player.handle_enter_scene_with_standing(request(11), true);
    let replies = async {
        let (serial, req) = spawn_request(&mut receiver).await;
        reply_from_town(
            &player.shared.session,
            serial,
            confirmed(req, INSTANCE).into(),
        );
        let (bind, message) = next_request_to_town_instance(&mut receiver, INSTANCE as i32).await;
        assert!(matches!(
            message,
            MessageType::GatewayInternalBindServiceReq(_)
        ));
        player.shared.session.handle_control_frame(reply_frame(
            bind.serial,
            MessageType::GatewayInternalBindServiceResp(
                protocol::gateway_internal::BindServiceResp {
                    session_id: SID,
                    service_id: SERVICE_ID_TOWN,
                    instance_id: INSTANCE + 1,
                    ..Default::default()
                },
            ),
        ));
    };
    let (resp, ()) = tokio::join!(call, replies);
    assert_ne!(resp.code, 0);
    assert!(!player.shared.domain.town.session_in_town(SID));
    assert!(receiver.try_recv().is_err());
}
