use super::*;
use std::num::NonZeroU32;
use crate::account::SelectedCharacter;
use crate::player::mainline::NpcId;
use backend_framework::codec::{encode_frame, try_extract_frame};
use backend_framework::connection_identity::ConnectionIdentityOwner;
use backend_framework::service_id::SERVICE_ID_GAME;
use backend_framework::session::BackendSession;
use backend_framework::wire::BACKEND_CMD_BUSINESS;
use bytes::{Bytes, BytesMut};
use protocol::gateway_internal::ForwardToServerReq;
use protocol::message_map::{decode_message, encode_message};
use protocol::types::{CharacterInfo, SceneInfo, TownAppearance, TownMovement, TownPlayerInfo};
use sqlx::postgres::PgPoolOptions;
use std::sync::Arc;
use tokio::sync::mpsc::{self, UnboundedReceiver};

const INSTANCE: u32 = 7;
const SID: u32 = 42;
const PID: i64 = 100;
const CHARACTER: i64 = 11;
const MAP: NonZeroU32 = NonZeroU32::new(41).unwrap();
const ENTER: NonZeroU64 = NonZeroU64::new(11).unwrap();
const SCENE: NonZeroU64 = NonZeroU64::new(501).unwrap();

fn select(shared: &GameShared) -> SelectionRef {
    shared.account.seed_selection_for_test(
        PID,
        SID,
        SelectedCharacter::for_test(CharacterInfo {
            character_id: CHARACTER,
            class_id: 1,
            profession_id: 1,
            active_pet_id: Some(0),
            current_weapon_id: Some(0),
            ..Default::default()
        }),
    );
    shared.account.ready_selection_ref_for_session(SID).unwrap()
}

fn fixture() -> (
    Arc<GameShared>,
    ConnectionIdentity,
    ConnectionIdentityOwner,
    SelectionRef,
    UnboundedReceiver<Bytes>,
) {
    let shared = GameShared::new(
        PgPoolOptions::new()
            .connect_lazy("postgres://test:test@127.0.0.1/test")
            .unwrap(),
        Arc::new(crate::tables::tests::repository_profession_tables()),
        BackendSession::new(SERVICE_ID_GAME, 1),
    );
    let (sender, receiver) = mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    shared
        .domain
        .town
        .town_service_lifecycle
        .lock()
        .unwrap()
        .record_town_instance(INSTANCE, true);
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(PID, SID);
    let selection = select(&shared);
    let (connection, owner) = ConnectionIdentity::issue_owned(SID);
    (shared, connection, owner, selection, receiver)
}

fn map_spawn(shared: &GameShared) -> StandingTownEntry {
    shared.domain.town.standing_map_spawn(SID, MAP).unwrap()
}

fn placement() -> NpcPlacement {
    NpcPlacement {
        town_id: MAP,
        slot: NonZeroU32::new(1).unwrap(),
        npc_id: NpcId(NonZeroU32::new(4).unwrap()),
    }
}

async fn next_rpc(receiver: &mut UnboundedReceiver<Bytes>) -> (i32, MessageType) {
    let data = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    let frame = try_extract_frame(&mut BytesMut::from(data.as_ref()))
        .unwrap()
        .unwrap();
    let MessageType::GatewayInternalForwardToServerReq(forward) =
        decode_message(frame.msg_id.into(), &frame.payload).unwrap()
    else {
        panic!("expected a server RPC");
    };
    assert_eq!(
        (forward.target_service_id, forward.target_instance_id),
        (SERVICE_ID_TOWN, INSTANCE as i32)
    );
    let inner = try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
        .unwrap()
        .unwrap();
    (
        -inner.serial,
        decode_message(inner.msg_id.into(), &inner.payload).unwrap(),
    )
}

fn reply(shared: &GameShared, serial: i32, instance_id: u32, message: MessageType) {
    let (id, payload) = encode_message(&message).unwrap();
    let (id, payload) = encode_message(&MessageType::GatewayInternalForwardToServerReq(
        ForwardToServerReq {
            source_service_id: SERVICE_ID_TOWN,
            source_instance_id: instance_id,
            target_service_id: SERVICE_ID_GAME,
            target_instance_id: 1,
            payload: encode_frame(BACKEND_CMD_BUSINESS, id as u16, serial, 0, &payload)
                .unwrap()
                .to_vec(),
        },
    ))
    .unwrap();
    shared
        .session
        .handle_control_frame(backend_framework::codec::BackendFrame {
            cmd: backend_framework::wire::BACKEND_CMD_CONTROL,
            msg_id: id as u16,
            serial: 0,
            session_id: 0,
            payload: payload.into(),
        });
}

fn enter_response(req: &TownEnterStandingSceneReq) -> TownEnterStandingSceneResp {
    TownEnterStandingSceneResp {
        scene_id: Some(SCENE.get()),
        entry: Some(TownEnterSceneResp {
            town_instance_id: INSTANCE,
            enter_id: req.enter_id,
            scene: Some(SceneInfo {
                r#type: SceneEnterType::Map as i32,
                map_id: req.map_id,
                owner_uid: 0,
            }),
            players: vec![TownPlayerInfo {
                player_id: req.player_id,
                appearance: req.appearance.clone(),
                movement: Some(TownMovement {
                    pos: Some(Default::default()),
                    vel: Some(Default::default()),
                    ..Default::default()
                }),
                motion_seq: 1,
            }],
            ..Default::default()
        }),
    }
}

fn ack() -> BindServiceResp {
    BindServiceResp {
        session_id: SID,
        service_id: SERVICE_ID_TOWN,
        instance_id: INSTANCE,
        ..Default::default()
    }
}

fn eligible() -> TownNpcPresenceResp {
    TownNpcPresenceResp {
        result: TownNpcPresenceResult::Eligible as i32,
        scene_id: Some(SCENE.get()),
        accepted_enter_id: ENTER.get(),
    }
}

async fn confirm(
    shared: &GameShared,
    connection: &ConnectionIdentity,
    selection: SelectionRef,
    receiver: &mut UnboundedReceiver<Bytes>,
) -> ConfirmedStandingTownEntry {
    let rpc = shared.enter_standing_town(connection, selection, ENTER, map_spawn(shared), None);
    let respond = async {
        let (serial, req) = next_rpc(receiver).await;
        let MessageType::TownInternalTownEnterStandingSceneReq(req) = req else {
            panic!("missing standing RPC")
        };
        assert_eq!(
            (req.session_id, req.player_id, req.enter_id, req.map_id),
            (SID, PID, ENTER.get(), MAP.get())
        );
        assert!(matches!(req.anchor, Some(Anchor::MapSpawn(_))));
        reply(shared, serial, INSTANCE, enter_response(&req).into());
    };
    tokio::join!(rpc, respond).0.unwrap()
}

#[test]
fn standing_ack_requires_both_layers_and_exact_own_snapshot() {
    let req = TownEnterStandingSceneReq {
        player_id: PID,
        enter_id: ENTER.get(),
        map_id: MAP.get(),
        appearance: Some(TownAppearance {
            current_weapon_id: Some(0),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(
        standing_entry_reply(enter_response(&req), INSTANCE, &req)
            .unwrap()
            .0,
        SCENE
    );
    let cases: [fn(&mut TownEnterStandingSceneResp); 10] = [
        |r| r.entry = None,
        |r| r.scene_id = None,
        |r| r.scene_id = Some(0),
        |r| r.entry.as_mut().unwrap().enter_id += 1,
        |r| r.entry.as_mut().unwrap().town_instance_id += 1,
        |r| r.entry.as_mut().unwrap().scene.as_mut().unwrap().map_id += 1,
        |r| r.entry.as_mut().unwrap().players[0].player_id += 1,
        |r| {
            r.entry.as_mut().unwrap().players[0]
                .movement
                .as_mut()
                .unwrap()
                .pos = None
        },
        |r| r.entry.as_mut().unwrap().players[0].appearance = None,
        |r| {
            let players = &mut r.entry.as_mut().unwrap().players;
            players.push(players[0].clone());
        },
    ];
    for change in cases {
        let mut resp = enter_response(&req);
        change(&mut resp);
        assert!(standing_entry_reply(resp, INSTANCE, &req).is_err());
    }
    assert!(concrete_town_target(u32::MAX).is_err());
}

#[tokio::test]
async fn standing_commit_requires_gateway_ack_and_new_generation_drops_old_proof() {
    let (shared, connection, _owner, selection, mut receiver) = fixture();
    let confirmed = confirm(&shared, &connection, selection, &mut receiver).await;
    assert!(
        confirmed.entry().players[0]
            .movement
            .as_ref()
            .unwrap()
            .pos
            .is_some()
    );
    let town = &shared.domain.town;
    assert!(!town.session_in_town(SID));
    assert!(
        shared
            .commit_standing_town_entry(
                confirmed,
                &BindServiceResp {
                    session_id: SID + 1,
                    ..ack()
                }
            )
            .is_none()
    );
    assert!(!town.session_in_town(SID));
    let confirmed = confirm(&shared, &connection, selection, &mut receiver).await;
    assert!(
        shared
            .commit_standing_town_entry(confirmed, &ack())
            .is_some()
    );
    assert!(
        shared
            .capture_standing_town_return_anchor(&connection, selection)
            .is_some()
    );

    let query = shared.query_town_npc_contact(&connection, selection, placement(), ENTER);
    let respond = async {
        let (serial, message) = next_rpc(&mut receiver).await;
        let MessageType::TownInternalTownNpcPresenceReq(req) = message else {
            panic!("missing NPC RPC")
        };
        assert_eq!(
            (
                req.session_id,
                req.player_id,
                req.accepted_enter_id,
                req.map_id,
                req.slot,
                req.npc_id
            ),
            (SID, PID, ENTER.get(), MAP.get(), 1, 4)
        );
        assert_eq!((req.half_x_px, req.half_z_px), (100, 40));
        reply(&shared, serial, INSTANCE, eligible().into());
    };
    let proof = tokio::join!(query, respond).0.unwrap().unwrap();
    town.bind_town_session(SID, INSTANCE);
    assert!(shared.consume_town_npc_contact(proof).is_none());
    assert!(
        shared
            .capture_standing_town_return_anchor(&connection, selection)
            .is_none()
    );
    assert!(
        shared
            .query_town_npc_contact(&connection, selection, placement(), ENTER)
            .await
            .unwrap()
            .is_none()
    );
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn wrong_source_wrong_result_and_late_eligibility_do_not_grant_proof() {
    let (shared, connection, owner, selection, mut receiver) = fixture();
    let confirmed = confirm(&shared, &connection, selection, &mut receiver).await;
    assert!(
        shared
            .commit_standing_town_entry(confirmed, &ack())
            .is_some()
    );
    let stale_enter = NonZeroU64::new(ENTER.get() + 1).unwrap();
    assert!(shared.query_town_npc_contact(&connection, selection, placement(), stale_enter)
        .await.unwrap().is_none());
    let wrong_map = NpcPlacement { town_id: NonZeroU32::new(MAP.get() + 1).unwrap(), ..placement() };
    assert!(shared.query_town_npc_contact(&connection, selection, wrong_map, ENTER)
        .await.unwrap().is_none());
    assert!(receiver.try_recv().is_err());
    for invalid in [
        TownNpcPresenceResp {
            result: 0,
            ..eligible()
        },
        TownNpcPresenceResp {
            result: i32::MAX,
            ..eligible()
        },
        TownNpcPresenceResp {
            scene_id: None,
            ..eligible()
        },
        TownNpcPresenceResp {
            scene_id: Some(SCENE.get() + 1),
            ..eligible()
        },
        TownNpcPresenceResp {
            accepted_enter_id: ENTER.get() + 1,
            ..eligible()
        },
        TownNpcPresenceResp {
            result: TownNpcPresenceResult::OutOfRange as i32,
            scene_id: None,
            ..eligible()
        },
        TownNpcPresenceResp {
            result: TownNpcPresenceResult::OutOfRange as i32,
            scene_id: Some(SCENE.get() + 1),
            ..eligible()
        },
    ] {
        let query = shared.query_town_npc_contact(&connection, selection, placement(), ENTER);
        let respond = async {
            let (serial, _) = next_rpc(&mut receiver).await;
            reply(&shared, serial, INSTANCE + 1, eligible().into());
            reply(&shared, serial, INSTANCE, invalid.into());
        };
        assert!(tokio::join!(query, respond).0.unwrap().is_none());
    }
    let query = shared.query_town_npc_contact(&connection, selection, placement(), ENTER);
    let respond = async {
        let (serial, _) = next_rpc(&mut receiver).await;
        reply(&shared, serial, INSTANCE, eligible().into());
    };
    let check = tokio::join!(query, respond).0.unwrap().unwrap();
    let (presence, proof, binding) = shared.consume_town_npc_contact(check).unwrap();
    assert!(proof.is_some());
    assert!(binding.is_current(&shared));
    assert_eq!((presence.scene_id, presence.enter_id), (SCENE.get(), ENTER));

    let query = shared.query_town_npc_contact(&connection, selection, placement(), ENTER);
    let respond = async {
        let (serial, _) = next_rpc(&mut receiver).await;
        owner.revoke();
        reply(&shared, serial, INSTANCE, eligible().into());
    };
    assert!(tokio::join!(query, respond).0.unwrap().is_none());
    assert!(!binding.is_current(&shared));

    let (connection, _owner) = ConnectionIdentity::issue_owned(SID);
    let query = shared.query_town_npc_contact(&connection, selection, placement(), ENTER);
    let respond = async {
        let (serial, _) = next_rpc(&mut receiver).await;
        assert_ne!(select(&shared), selection); // Same character, new selection revision.
        reply(&shared, serial, INSTANCE, eligible().into());
    };
    assert!(tokio::join!(query, respond).0.unwrap().is_none());
}

#[tokio::test]
async fn scene_bound_negative_is_distinct_from_unknown_and_loses_authority_on_offline() {
    let (shared, connection, _owner, selection, mut receiver) = fixture();
    let confirmed = confirm(&shared, &connection, selection, &mut receiver).await;
    assert!(shared.commit_standing_town_entry(confirmed, &ack()).is_some());

    // Contract fixture only: current Town does not send the scene on negatives.
    let query = shared.query_town_npc_contact(&connection, selection, placement(), ENTER);
    let respond = async {
        let (serial, _) = next_rpc(&mut receiver).await;
        reply(&shared, serial, INSTANCE, TownNpcPresenceResp {
            result: TownNpcPresenceResult::OutOfRange as i32,
            ..eligible()
        }.into());
    };
    let check = tokio::join!(query, respond).0.unwrap().unwrap();
    assert!(!check.is_eligible());
    let (presence, proof, binding) = shared.consume_town_npc_contact(check).unwrap();
    assert_eq!((presence.scene_id, presence.enter_id), (SCENE.get(), ENTER));
    assert!(proof.is_none());
    assert!(binding.is_current(&shared));
    let query = shared.query_town_npc_contact(&connection, selection, placement(), ENTER);
    let respond = async {
        let (serial, _) = next_rpc(&mut receiver).await;
        shared.handle_town_server_offline(INSTANCE);
        reply(&shared, serial, INSTANCE, eligible().into());
    };
    assert!(tokio::join!(query, respond).0.unwrap().is_none());
    assert!(!binding.is_current(&shared));
}

#[tokio::test]
async fn solo_freeze_requires_matching_local_and_remote_standing_evidence() {
    let (shared, connection, _owner, selection, mut receiver) = fixture();
    let confirmed = confirm(&shared, &connection, selection, &mut receiver).await;
    let mut snapshot = TownScenePlayersResp {
        scene: confirmed.entry().scene.clone(),
        players: confirmed.entry().players.clone(),
        player_ids: vec![PID],
        enter_ids: vec![ENTER.get() + 1],
        accepted_enter_ids: vec![ENTER.get()],
        scene_id: Some(SCENE.get()),
        standing_enter_id: Some(ENTER.get()),
        ..Default::default()
    };
    shared.commit_standing_town_entry(confirmed, &ack()).unwrap();
    let freeze = |s: &TownScenePlayersResp| {
        shared.freeze_solo_standing_return(&connection, selection, INSTANCE, s)
    };
    let original = freeze(&snapshot).unwrap().unwrap().binding();
    assert_eq!(original.accepted_enter_id, ENTER);
    snapshot.scene_id = Some(SCENE.get() + 1);
    assert!(freeze(&snapshot).is_err());
    snapshot.scene_id = Some(SCENE.get());
    snapshot.standing_enter_id = None;
    assert!(freeze(&snapshot).is_err());
    shared.domain.town.bind_town_session(SID, INSTANCE);
    assert_eq!(freeze(&snapshot), Ok(None));
    snapshot.standing_enter_id = Some(ENTER.get());
    assert!(freeze(&snapshot).is_err());
}

#[tokio::test]
async fn departed_anchor_is_exact_and_restart_invalidates_confirmed_return() {
    let (shared, connection, _owner, selection, mut receiver) = fixture();
    let confirmed = confirm(&shared, &connection, selection, &mut receiver).await;
    assert!(
        shared
            .commit_standing_town_entry(confirmed, &ack())
            .is_some()
    );
    let anchor = shared
        .capture_standing_town_return_anchor(&connection, selection)
        .unwrap();
    let enter_id = NonZeroU64::new(ENTER.get() + 1).unwrap();
    assert!(
        shared
            .enter_standing_town(
                &connection,
                selection,
                enter_id,
                StandingTownEntry::Return(anchor),
                None,
            )
            .await
            .is_err()
    );
    assert!(receiver.try_recv().is_err());
    shared.domain.town.clear_town_session(SID);
    let rpc = shared.enter_standing_town(
        &connection,
        selection,
        enter_id,
        StandingTownEntry::Return(anchor),
        None,
    );
    let respond = async {
        let (serial, req) = next_rpc(&mut receiver).await;
        let MessageType::TownInternalTownEnterStandingSceneReq(req) = req else {
            panic!("missing return RPC")
        };
        assert_eq!((req.map_id, req.enter_id), (MAP.get(), enter_id.get()));
        assert!(matches!(req.anchor, Some(Anchor::DepartedEnterId(id)) if id == ENTER.get()));
        reply(&shared, serial, INSTANCE, enter_response(&req).into());
    };
    let confirmed = tokio::join!(rpc, respond).0.unwrap();
    shared.handle_town_server_offline(INSTANCE);
    shared
        .domain
        .town
        .town_service_lifecycle
        .lock()
        .unwrap()
        .record_town_instance(INSTANCE, true);
    assert!(!shared.standing_town_entry_is_current(&confirmed));
    assert!(
        shared
            .commit_standing_town_entry(confirmed, &ack())
            .is_none()
    );
    assert!(!shared.domain.town.session_in_town(SID));
}
