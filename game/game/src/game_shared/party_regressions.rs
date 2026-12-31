use backend_framework::codec::{BackendFrame, encode_frame, try_extract_frame};
use backend_framework::service_id::SERVICE_ID_GAME;
use backend_framework::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};
use bytes::BytesMut;
use protocol::gateway_internal::ForwardToServerReq;
use protocol::message_map::{decode_message, encode_message};
use protocol::town_internal::{TownLeaveSceneResp, TownScenePlayersResp};
use protocol::types::{SceneInfo, TownPlayerInfo};
use sqlx::postgres::PgPoolOptions;

use super::GameShared;
use crate::domain::battle::{ActivePlayerBattle, BattleRecord};
use crate::domain::party::{
    PartyDungeonMemberReturn, PartyDungeonMemberStatus, PartyDungeonRecord, PartyError,
    PartyMember, PartyPresence, PartySnapshot,
};
use backend_framework::delegate::BackendDelegate;
use backend_framework::service_id::{SERVICE_ID_BATTLE, SERVICE_ID_TOWN};
use backend_framework::session::BackendSession;
use protocol::message_map::MessageType;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn shared() -> Arc<GameShared> {
    GameShared::new(
        PgPoolOptions::new()
            .connect_lazy("postgres://test:test@127.0.0.1/test")
            .unwrap(),
        Arc::new(crate::tables::tests::sample_tables()),
        BackendSession::new(SERVICE_ID_GAME, 1),
    )
}

fn member(player_id: i64) -> PartyMember {
    PartyMember {
        player_id,
        character_id: player_id + 1000,
        name: format!("Member{player_id}"),
        class_id: 1,
        profession_id: 1,
        level: 10,
        online: true,
    }
}

fn add_party(shared: &GameShared) -> PartySnapshot {
    let mut authority = shared.domain.party.party_authority.lock().unwrap();
    let party = authority
        .create("Town departure".into(), member(100))
        .unwrap();
    let now = Instant::now();
    authority.invite(100, 200, now).unwrap();
    authority
        .respond(200, 100, party.party_id, true, member(200), now)
        .unwrap()
        .unwrap()
}

fn reply(shared: &GameShared, serial: i32, message: MessageType) {
    let (id, payload) = encode_message(&message).unwrap();
    let forward: MessageType = ForwardToServerReq {
        target_service_id: SERVICE_ID_GAME,
        target_instance_id: 1,
        source_service_id: SERVICE_ID_TOWN,
        source_instance_id: 3,
        payload: encode_frame(BACKEND_CMD_BUSINESS, id as u16, -serial, 0, &payload)
            .unwrap()
            .to_vec(),
    }
    .into();
    let (id, payload) = encode_message(&forward).unwrap();
    shared.session.handle_control_frame(BackendFrame {
        cmd: BACKEND_CMD_CONTROL,
        msg_id: id as u16,
        serial: 0,
        session_id: 0,
        payload: payload.into(),
    });
}

#[tokio::test]
async fn ordinary_party_query_requests_the_full_scene() {
    let shared = shared();
    shared.domain.town.bind_town_session(7, 3);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    let caller = shared.clone();
    let task = tokio::spawn(async move { caller.town_scene_players(7, 100).await });
    let bytes = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    let frame = try_extract_frame(&mut BytesMut::from(bytes.as_ref()))
        .unwrap()
        .unwrap();
    let MessageType::GatewayInternalForwardToServerReq(forward) =
        decode_message(frame.msg_id as u32, &frame.payload).unwrap()
    else {
        panic!("expected Town RPC")
    };
    let inner = try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
        .unwrap()
        .unwrap();
    let MessageType::TownInternalTownScenePlayersReq(req) =
        decode_message(inner.msg_id as u32, &inner.payload).unwrap()
    else {
        panic!("expected scene query")
    };
    assert!(!req.subscribed_only);
    reply(
        &shared,
        inner.serial,
        TownScenePlayersResp::default().into(),
    );
    task.await.unwrap().unwrap();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeaveEvidence {
    Absent,
    StillPresent,
    Empty,
    WrongPlayer,
    MissingAttempt,
    AcceptedEntry,
    UnexpectedPlayers,
    ReplacedLogin,
    ReboundSameTown,
    RestartedTown,
    ConfirmedRebound,
}

async fn lost_leave_response(evidence: LeaveEvidence, remove_party: bool) {
    let shared = shared();
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .extend([(100, 7), (200, 8)]);
    shared.domain.town.bind_town_session(7, 3);
    shared.domain.town.bind_town_session(8, 3);
    let town = &shared.domain.town;
    let original = town.town_sessions.lock().unwrap().clone();
    let party = add_party(&shared);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    let running = shared.clone();
    let mut task = tokio::spawn(async move {
        let _guard = running.account.try_begin_transition(&[7]).unwrap();
        running
            .leave_town_session_timeout(7, remove_party, Duration::from_millis(30))
            .await
    });
    let mut leaves = 0;
    let mut queries = 0;
    let mut expected_party = party.clone();
    let result = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let data = tokio::select! {
                biased;
                data = receiver.recv() => data.unwrap(),
                result = &mut task => break result.unwrap(),
            };
            let frame = try_extract_frame(&mut BytesMut::from(data.as_ref()))
                .unwrap()
                .unwrap();
            let message = decode_message(frame.msg_id as u32, &frame.payload).unwrap();
            let MessageType::GatewayInternalForwardToServerReq(forward) = message else {
                assert!(matches!(
                    message,
                    MessageType::GamePartyStatePush(_) | MessageType::GameTownServerOfflinePush(_)
                ));
                continue;
            };
            assert_eq!(
                (forward.target_service_id, forward.target_instance_id),
                (SERVICE_ID_TOWN, 3)
            );
            let inner = try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
                .unwrap()
                .unwrap();
            let message = decode_message(inner.msg_id as u32, &inner.payload).unwrap();
            assert!(shared.account.try_begin_transition(&[7]).is_none());
            assert_eq!(
                shared.domain.party.party_for_player(100),
                Some(expected_party.clone())
            );
            assert_eq!(shared.domain.town.town_instance_for_session(7), Some(3));
            match message {
                MessageType::TownInternalTownLeaveSceneReq(req) => {
                    assert_eq!((req.player_id, req.session_id), (100, 7));
                    leaves += 1;
                    if evidence == LeaveEvidence::ConfirmedRebound {
                        shared.domain.town.bind_town_session(7, 3);
                        reply(
                            &shared,
                            inner.serial,
                            TownLeaveSceneResp {
                                code: 0,
                                message: String::new(),
                            }
                            .into(),
                        );
                    }
                    // Otherwise Town committed the leave but its response was lost.
                }
                MessageType::TownInternalTownScenePlayersReq(req) => {
                    assert!(!req.subscribed_only);
                    assert_eq!((req.player_id, req.session_id), (100, 7));
                    queries += 1;
                    let mut snapshot = TownScenePlayersResp {
                        player_ids: vec![100],
                        enter_ids: vec![11],
                        accepted_enter_ids: vec![0],
                        ..Default::default()
                    };
                    match evidence {
                        LeaveEvidence::StillPresent => {
                            snapshot.scene = Some(SceneInfo::default());
                            snapshot.accepted_enter_ids = vec![11];
                        }
                        LeaveEvidence::Empty => snapshot = TownScenePlayersResp::default(),
                        LeaveEvidence::WrongPlayer => snapshot.player_ids = vec![200],
                        LeaveEvidence::MissingAttempt => snapshot.enter_ids.clear(),
                        LeaveEvidence::AcceptedEntry => snapshot.accepted_enter_ids = vec![11],
                        LeaveEvidence::UnexpectedPlayers => {
                            snapshot.players = vec![TownPlayerInfo {
                                player_id: 100,
                                ..Default::default()
                            }]
                        }
                        LeaveEvidence::ReplacedLogin => {
                            shared.on_session_offline(7);
                            shared
                                .account
                                .account_sessions
                                .lock()
                                .unwrap()
                                .insert(100, 9);
                            shared.domain.town.bind_town_session(9, 3);
                            expected_party = shared
                                .domain
                                .party
                                .party_for_player(100)
                                .expect("replacement login retains the offline party slot");
                        }
                        LeaveEvidence::ReboundSameTown => {
                            shared.domain.town.bind_town_session(7, 3)
                        }
                        LeaveEvidence::RestartedTown => {
                            shared.on_server_offline(SERVICE_ID_TOWN, 3);
                            shared.on_server_online(SERVICE_ID_TOWN, 3);
                            shared.domain.town.bind_town_session(7, 3);
                            shared.domain.town.bind_town_session(8, 3);
                            expected_party = shared
                                .domain
                                .party
                                .party_for_player(100)
                                .expect("Town restart retains party membership");
                        }
                        LeaveEvidence::Absent => {}
                        LeaveEvidence::ConfirmedRebound => unreachable!(),
                    }
                    reply(&shared, inner.serial, snapshot.into());
                }
                _ => panic!("unexpected Town leave request"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(leaves, 1);
    assert_eq!(
        queries,
        usize::from(evidence != LeaveEvidence::ConfirmedRebound)
    );
    assert!(shared.account.try_begin_transition(&[7]).is_some());
    if evidence == LeaveEvidence::Absent {
        assert!(result);
        assert_eq!(shared.domain.town.town_instance_for_session(7), None);
        assert!(*town.town_sessions.lock().unwrap() == HashMap::from([(8, original[&8])]));
        assert_eq!(
            *town.town_instance_sessions.lock().unwrap(),
            HashMap::from([(3, HashSet::from([8]))])
        );
        if remove_party {
            assert!(shared.domain.party.party_for_player(100).is_none());
            let remaining = shared.domain.party.party_for_player(200).unwrap();
            assert_eq!(remaining.leader_player_id, 200);
            assert_eq!(remaining.members.len(), 1);
        } else {
            assert_eq!(shared.domain.party.party_for_player(100), Some(party));
        }
        town.clear_town_session(8);
        assert!(town.town_sessions.lock().unwrap().is_empty());
        assert!(town.town_instance_sessions.lock().unwrap().is_empty());
    } else {
        assert!(
            !result,
            "untrusted evidence committed a leave: {evidence:?}"
        );
        assert_eq!(
            shared.domain.party.party_for_player(100),
            Some(expected_party)
        );
        assert_eq!(shared.domain.town.town_instance_for_session(7), Some(3));
        if matches!(
            evidence,
            LeaveEvidence::ReboundSameTown | LeaveEvidence::ConfirmedRebound
        ) {
            let towns = town.town_sessions.lock().unwrap();
            assert_eq!(towns.len(), 2);
            assert!(towns[&7] != original[&7]);
            assert!(towns[&8] == original[&8]);
            assert_eq!(
                *town.town_instance_sessions.lock().unwrap(),
                HashMap::from([(3, HashSet::from([7, 8]))])
            );
        }
        if evidence == LeaveEvidence::ReplacedLogin {
            assert_eq!(shared.domain.town.town_instance_for_session(9), Some(3));
            assert_eq!(shared.account.session_for_player(100), Some(9));
        }
    }
}

#[tokio::test]
async fn lost_town_leave_response_reconciles_ordinary_and_duel_departure() {
    lost_leave_response(LeaveEvidence::Absent, true).await;
}

#[tokio::test]
async fn lost_party_dungeon_leave_response_retains_membership() {
    lost_leave_response(LeaveEvidence::Absent, false).await;
}

#[tokio::test]
async fn lost_town_leave_response_requires_exact_absence_metadata() {
    for evidence in [
        LeaveEvidence::StillPresent,
        LeaveEvidence::Empty,
        LeaveEvidence::WrongPlayer,
        LeaveEvidence::MissingAttempt,
        LeaveEvidence::AcceptedEntry,
        LeaveEvidence::UnexpectedPlayers,
    ] {
        lost_leave_response(evidence, true).await;
    }
}

#[tokio::test]
async fn town_leave_evidence_cannot_remove_replacement_login_binding_or_generation() {
    for evidence in [
        LeaveEvidence::ReplacedLogin,
        LeaveEvidence::ReboundSameTown,
        LeaveEvidence::RestartedTown,
        LeaveEvidence::ConfirmedRebound,
    ] {
        lost_leave_response(evidence, true).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn battle_offline_and_party_enrollment_have_one_atomic_order() {
    let shared = shared();
    let party = add_party(&shared);
    for battle_id in 1..=16 {
        let reservation = shared.set_party_dungeon(party.party_id, 100, true).unwrap();
        let id = reservation.reservation_id.unwrap();
        shared.on_server_online(SERVICE_ID_BATTLE, 4);
        let epoch = shared.domain.battle.battle_enrollment_epoch();
        let barrier = std::sync::Barrier::new(2);
        let runtime = tokio::runtime::Handle::current();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                shared.enroll_party_dungeon(
                    epoch,
                    PartyDungeonRecord {
                        reservation_id: id,
                        battle_id,
                        battle_instance_id: 4,
                        copy_id: 17,
                        room_id: 20017,
                        party_dungeon_id: battle_id as u64,
                        members: vec![],
                    },
                );
            });
            scope.spawn(|| {
                let _runtime = runtime.enter();
                barrier.wait();
                shared.on_server_offline(SERVICE_ID_BATTLE, 4);
            });
        });
        assert!(
            !shared
                .domain
                .battle
                .active_battles
                .lock()
                .unwrap()
                .contains_key(&battle_id)
        );
        tokio::time::timeout(Duration::from_secs(1), async {
            while shared.domain.party.party_dungeon(battle_id).is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // If offline won before enrollment there was no recovery owner.
        if shared
            .domain
            .party
            .inspect_party(party.party_id)
            .unwrap()
            .in_dungeon()
        {
            shared.release_party_reservation(id).unwrap();
        }
    }
}

#[tokio::test]
async fn join_commit_rejects_old_revision_even_when_captain_returns_to_original_player() {
    let shared = shared();
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .extend([(100, 7), (200, 8), (300, 9)]);
    for session_id in [7, 8, 9] {
        shared.domain.town.bind_town_session(session_id, 3);
    }
    let party = add_party(&shared);
    let presence = PartyPresence {
        participants: vec![(100, 7), (200, 8), (300, 9)],
        town_instance_id: 3,
    };
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    let transferred = shared
        .transfer_party_captain(7, &party, 100, 200, &presence)
        .unwrap();
    let current = shared
        .transfer_party_captain(8, &transferred, 200, 100, &presence)
        .unwrap();
    assert_eq!(party.leader_player_id, current.leader_player_id);
    assert!(party.revision < current.revision);
    while receiver.try_recv().is_ok() {}
    assert_eq!(
        shared.request_party_join(&party, member(300), &presence, Instant::now()),
        Err(PartyError::PartyChanged)
    );
    assert!(receiver.try_recv().is_err());
    assert!(
        shared
            .domain
            .party
            .party_join_request_for(party.party_id, 300, Instant::now())
            .is_none()
    );
    let request = shared
        .request_party_join(&current, member(300), &presence, Instant::now())
        .unwrap();
    let data = receiver.try_recv().unwrap();
    let frame = try_extract_frame(&mut BytesMut::from(data.as_ref()))
        .unwrap()
        .unwrap();
    assert_eq!(frame.session_id, 7);
    let MessageType::GamePartyJoinRequestPush(push) =
        decode_message(frame.msg_id as u32, &frame.payload).unwrap()
    else {
        panic!("expected current captain's join notification");
    };
    assert_eq!(push.request_id, request.request_id);
    assert!(push.remaining_ms > 0 && push.remaining_ms <= 30_000);
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn all_online_members_disconnecting_dissolves_party_without_expiring_occupied_slots() {
    let shared = shared();
    add_party(&shared);
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .extend([(100, 7), (200, 8)]);
    shared.on_session_offline(7);
    let held = shared.domain.party.party_for_player(100).unwrap();
    assert_eq!(held.members.len(), 2);
    assert_eq!(held.leader_player_id, 200);
    shared.on_session_offline(8);
    assert!(shared.domain.party.party_for_player(100).is_none());
    assert!(shared.domain.party.party_for_player(200).is_none());
    assert!(shared.domain.party.browse_parties().is_empty());
}

#[tokio::test]
async fn captain_can_kick_offline_slot_during_dungeon_without_mutating_frozen_result_roster() {
    let shared = shared();
    let party = add_party(&shared);
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .extend([(100, 7), (200, 8)]);
    let party = shared.set_party_dungeon(party.party_id, 100, true).unwrap();
    shared
        .domain
        .party
        .register_party_dungeon(PartyDungeonRecord {
            reservation_id: party.reservation_id.unwrap(),
            battle_id: 71,
            battle_instance_id: 4,
            copy_id: 17,
            room_id: 20017,
            party_dungeon_id: 902,
            members: vec![
                PartyDungeonMemberReturn {
                    player_id: 100,
                    session_id: 7,
                    town_instance_id: 3,
                    enter_id: 1,
                    return_enter_id: 2,
                    standing_return: None,
                    scene: SceneInfo::default(),
                    movement: Default::default(),
                },
                PartyDungeonMemberReturn {
                    player_id: 200,
                    session_id: 8,
                    town_instance_id: 3,
                    enter_id: 1,
                    return_enter_id: 2,
                    standing_return: None,
                    scene: SceneInfo::default(),
                    movement: Default::default(),
                },
            ],
        })
        .unwrap();
    shared.on_session_offline(8);
    let offline = shared.domain.party.party_for_player(100).unwrap();
    assert!(offline.in_dungeon());
    assert_eq!(offline.leader_player_id, 100);
    assert!(!offline.members[1].online);
    assert_eq!(
        shared.domain.party.party_dungeon(71).unwrap().members.len(),
        2
    );
    let remaining = shared
        .kick_offline_party_member(7, &offline, 100, 200)
        .unwrap()
        .unwrap();
    assert!(remaining.in_dungeon());
    assert_eq!(
        remaining
            .members
            .iter()
            .map(|member| member.player_id)
            .collect::<Vec<_>>(),
        vec![100]
    );
    let frozen = shared.domain.party.party_dungeon(71).unwrap();
    assert_eq!(
        frozen
            .members
            .iter()
            .map(|member| member.player_id)
            .collect::<Vec<_>>(),
        vec![100, 200]
    );
    assert!(
        shared
            .domain
            .party
            .party_has_offline_member(remaining.party_id)
            == false
    );
}

fn reserved_party_run(shared: &GameShared) -> (PartySnapshot, PartyDungeonRecord) {
    let party = add_party(shared);
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .extend([(100, 7), (200, 8)]);
    let party = shared.set_party_dungeon(party.party_id, 100, true).unwrap();
    let record = PartyDungeonRecord {
        reservation_id: party.reservation_id.unwrap(),
        battle_id: 71,
        battle_instance_id: 4,
        copy_id: 17,
        room_id: 20017,
        party_dungeon_id: 902,
        members: vec![
            PartyDungeonMemberReturn {
                player_id: 100,
                session_id: 7,
                town_instance_id: 3,
                enter_id: 1,
                return_enter_id: 2,
                standing_return: None,
                scene: SceneInfo::default(),
                movement: Default::default(),
            },
            PartyDungeonMemberReturn {
                player_id: 200,
                session_id: 8,
                town_instance_id: 3,
                enter_id: 1,
                return_enter_id: 2,
                standing_return: None,
                scene: SceneInfo::default(),
                movement: Default::default(),
            },
        ],
    };
    (party, record)
}

#[tokio::test]
async fn party_bind_requires_an_attempt_and_the_exact_route_prefix() {
    let shared = shared();
    let (party, record) = reserved_party_run(&shared);
    for (member, seat) in party.members.iter().zip(&record.members) {
        shared.account.seed_selection_for_test(
            member.player_id,
            seat.session_id,
            crate::account::SelectedCharacter::for_test(protocol::types::CharacterInfo {
                character_id: member.character_id,
                class_id: member.class_id,
                ..Default::default()
            }),
        );
    }
    let battle = &shared.domain.battle;
    assert!(shared.enroll_party_dungeon(battle.battle_enrollment_epoch(), record.clone()));
    assert!(shared.commit_party_entry_players(&party, &record));
    let bind = |slot| shared.commit_party_entry_route(&party, &record, slot);
    assert!(shared.try_mark_party_battle_route_attempt(&record, 7));
    assert!(bind(0));
    assert!(!bind(0));
    // The prefix is valid, but only the captain has a recorded attempt.
    assert!(!bind(1));
    assert!(battle.session_battle_matches(7, 71, 4));
    assert!(!battle.session_in_battle(8));
    assert_eq!(
        *battle.battle_instance_sessions.lock().unwrap(),
        HashMap::from([(4, HashSet::from([7]))])
    );
    assert!(shared.try_mark_party_battle_route_attempt(&record, 8));
    battle.bind_battle_session(7, 71, 5);
    assert!(!bind(1));
    assert!(battle.session_battle_matches(7, 71, 5));
    battle.bind_battle_session(7, 71, 4);
    assert!(bind(1));
    assert_eq!(battle.battle_sessions.lock().unwrap().len(), 2);
    assert!(battle.session_battle_matches(7, 71, 4));
    assert!(battle.session_battle_matches(8, 71, 4));
    assert_eq!(
        *battle.battle_instance_sessions.lock().unwrap(),
        HashMap::from([(4, HashSet::from([7, 8]))])
    );
}

#[tokio::test]
async fn obsolete_group_return_cannot_release_a_new_reservation_for_the_same_captain() {
    let shared = shared();
    let (party, old) = reserved_party_run(&shared);
    shared
        .domain
        .party
        .register_party_dungeon(old.clone())
        .unwrap();
    shared
        .release_party_reservation(old.reservation_id)
        .unwrap();
    let newer = shared.set_party_dungeon(party.party_id, 100, true).unwrap();
    assert_ne!(newer.reservation_id, Some(old.reservation_id));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(tx);
    shared.return_party_dungeon(old, &[]).await;
    assert_eq!(
        shared.domain.party.inspect_party(party.party_id),
        Some(newer)
    );
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn explicit_leave_claims_one_exact_party_dungeon_member_and_is_single_owner() {
    let shared = shared();
    let (_, record) = reserved_party_run(&shared);
    shared.domain.battle.register_battle(
        record.battle_id,
        BattleRecord {
            battle_instance_id: record.battle_instance_id,
            player_ids: vec![100, 200],
        },
    );
    for (player_id, session_id) in [(100, 7), (200, 8)] {
        shared.domain.battle.bind_battle_session(
            session_id,
            record.battle_id,
            record.battle_instance_id,
        );
        shared.domain.battle.bind_player_battle(
            player_id,
            ActivePlayerBattle {
                duel_seat: None,
                battle_id: record.battle_id,
                battle_instance_id: record.battle_instance_id,
                room_id: record.room_id,
                character_id: player_id + 1000,
                class_ids: vec![1, 2],
            },
        );
        shared.domain.town.clear_town_session(session_id);
    }
    shared
        .domain
        .party
        .register_party_dungeon(record.clone())
        .unwrap();
    use crate::domain::party::PartyDeparture;
    use protocol::types::PartyDepartureIntent::WithdrawDungeon;
    let op = PartyDeparture {
        run: &record,
        player_id: 100,
        session_id: 7,
        intent: WithdrawDungeon,
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(tx);
    let bytes = tokio::select! {
        result = shared.request_party_departure(&op, Duration::from_secs(1)) => panic!("early completion: {result:?}"),
        bytes = rx.recv() => bytes.unwrap(),
    };
    let frame = try_extract_frame(&mut BytesMut::from(bytes.as_ref()))
        .unwrap()
        .unwrap();
    let MessageType::GatewayInternalForwardToServerReq(forward) =
        decode_message(frame.msg_id as u32, &frame.payload).unwrap()
    else {
        panic!("expected Battle RPC")
    };
    let inner = try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
        .unwrap()
        .unwrap();
    let MessageType::BattleInternalBattleRemovePartyMemberReq(req) =
        decode_message(inner.msg_id as u32, &inner.payload).unwrap()
    else {
        panic!("expected member removal")
    };
    assert_eq!(req.battle_id, record.battle_id);
    assert_eq!(req.player_id, 100);
    assert_eq!(
        shared.domain.party.party_dungeon_member_status(71, 7),
        PartyDungeonMemberStatus::Removing(WithdrawDungeon)
    );
    assert_eq!(
        shared
            .request_party_departure(&op, Duration::from_secs(1))
            .await,
        Err(PartyError::PartyChanged)
    );
    let mut stale = record.clone();
    stale.party_dungeon_id = 901;
    let wrong = PartyDeparture { run: &stale, ..op };
    assert_eq!(
        shared.finish_party_departure(&wrong, Some(0)),
        Err(PartyError::PartyChanged)
    );
    assert_eq!(shared.finish_party_departure(&op, Some(0)), Ok(true));
    assert_eq!(
        shared.domain.party.party_dungeon_member_status(71, 7),
        PartyDungeonMemberStatus::Returning
    );
    assert_eq!(
        shared.finish_party_departure(&wrong, Some(0)),
        Err(PartyError::PartyChanged)
    );
    assert_eq!(
        shared.finish_party_departure(&op, Some(0)),
        Err(PartyError::PartyChanged)
    );
    assert_eq!(
        shared.domain.party.party_dungeon(71).unwrap().members.len(),
        2
    );
}

#[tokio::test]
async fn offline_slot_blocks_reservation_until_manual_removal_or_reconnect() {
    for reconnect in [false, true] {
        let shared = shared();
        let party = add_party(&shared);
        shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .extend([(100, 7), (200, 8)]);
        shared.domain.town.bind_town_session(7, 3);
        shared.domain.town.bind_town_session(8, 3);
        shared.on_session_offline(8);

        let retained = shared.domain.party.party_for_player(100).unwrap();
        assert!(
            shared
                .domain
                .party
                .party_has_offline_member(retained.party_id)
        );
        let online_presence = PartyPresence {
            participants: vec![(100, 7)],
            town_instance_id: 3,
        };
        assert_eq!(
            shared.reserve_party_dungeon(&retained, &online_presence),
            Err(PartyError::PartyChanged)
        );

        let (eligible_party, presence) = if reconnect {
            shared
                .account
                .account_sessions
                .lock()
                .unwrap()
                .insert(200, 9);
            shared.domain.town.bind_town_session(9, 3);
            let party = shared
                .confirm_party_member_session(200, 9, 1200)
                .unwrap()
                .unwrap();
            (
                party,
                PartyPresence {
                    participants: vec![(100, 7), (200, 9)],
                    town_instance_id: 3,
                },
            )
        } else {
            let party = shared
                .kick_offline_party_member(7, &retained, 100, 200)
                .unwrap()
                .unwrap();
            (party, online_presence)
        };
        assert_eq!(eligible_party.leader_player_id, 100);
        assert!(!shared.domain.party.party_has_offline_member(party.party_id));
        let reservation = shared
            .reserve_party_dungeon(&eligible_party, &presence)
            .unwrap();
        assert!(reservation.in_dungeon());
        assert_eq!(
            reservation
                .members
                .iter()
                .map(|member| member.player_id)
                .collect::<Vec<_>>(),
            if reconnect { vec![100, 200] } else { vec![100] }
        );
    }
}
