use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use backend_framework::codec::{BackendFrame, encode_frame, try_extract_frame};
use backend_framework::connection_identity::ConnectionIdentity;
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::{SERVICE_ID_BATTLE, SERVICE_ID_GAME, SERVICE_ID_TOWN};
use backend_framework::session::BackendSession;
use backend_framework::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};
use bytes::BytesMut;
use protocol::battle_internal::{BattleCreateResp, BattleMode, BattleResultReq, PveResult};
use protocol::game::PartyEnterDungeonReq;
use protocol::gateway_internal::{BindServiceResp, ForwardToServerReq, UnbindServiceResp};
use protocol::message_map::{MessageType, decode_message, encode_message};
use protocol::town_internal::{TownEnterSceneResp, TownScenePlayersResp};
use protocol::types::{BattlePlayerResult, BattlePlayerSpec, CharacterInfo, SceneInfo};
use sqlx::postgres::PgPoolOptions;

use super::super::mapping::party_member;
use crate::domain::party::{
    PartyDungeonMemberReturn, PartyDungeonRecord, PartyError, PartySnapshot,
};
use crate::game_shared::GameShared;
use crate::player::PlayerSessionDelegate;

fn reserved_pair() -> (Arc<GameShared>, PartySnapshot) {
    let shared = GameShared::new(
        PgPoolOptions::new()
            .connect_lazy("postgres://test:test@127.0.0.1/test")
            .unwrap(),
        Arc::new(crate::tables::tests::sample_tables()),
        BackendSession::new(SERVICE_ID_GAME, 1),
    );
    let [captain, member] = [(100, 7), (200, 8)].map(|(pid, sid)| {
        let character = CharacterInfo {
            character_id: pid + 1000,
            name: format!("Member{pid}"),
            class_id: 1,
            ..Default::default()
        };
        shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(pid, sid);
        shared
            .account
            .set_selected_character_for_session(sid, character.clone());
        party_member(pid, &character)
    });
    let now = Instant::now();
    let mut authority = shared.domain.party.party_authority.lock().unwrap();
    let id = authority
        .create("Handoff".into(), captain)
        .unwrap()
        .party_id;
    authority.invite(100, 200, now).unwrap();
    authority
        .respond(200, 100, id, true, member, now)
        .unwrap()
        .unwrap();
    let reservation = authority.set_in_dungeon(id, 100, true).unwrap();
    drop(authority);
    (shared, reservation)
}

#[tokio::test(flavor = "current_thread")]
async fn aborted_recovery_snapshots_preclaim_member_attempt() {
    let (shared, party) = reserved_pair();
    let _entry = shared.account.try_begin_transition(&[7, 8]).unwrap();
    let run = PartyDungeonRecord {
        party_id: party.party_id,
        battle_id: 51,
        battle_instance_id: 4,
        party_dungeon_id: 99,
        copy_id: 17,
        room_id: 20017,
        members: [(100, 7), (200, 8)]
            .into_iter()
            .map(|(player_id, session_id)| PartyDungeonMemberReturn {
                player_id,
                session_id,
                town_instance_id: 3,
                enter_id: 1,
                return_enter_id: 2,
                scene: Default::default(),
                movement: Default::default(),
            })
            .collect(),
    };
    assert!(shared.enroll_party_dungeon_with_route_attempts(
        shared.domain.battle.battle_enrollment_epoch(),
        run.clone(),
        &[7]
    ));
    assert!(shared.commit_party_entry_players(&party, &run));
    assert!(shared.commit_party_entry_route(&party, &run, 0));
    assert!(shared.try_mark_party_battle_route_attempt(&run, 8));

    let snapshot = GameShared::observe_next_recovery_snapshot();
    let result = BattleResultReq {
        battle_id: run.battle_id,
        party_dungeon_id: run.party_dungeon_id,
        copy_id: run.copy_id,
        mode: BattleMode::PartyDungeon as i32,
        pve_result: PveResult::Aborted as i32,
        players: run
            .members
            .iter()
            .enumerate()
            .map(|(slot, member)| BattlePlayerResult {
                player_id: member.player_id,
                slot: slot as i32,
                camp: 1,
                win: false,
            })
            .collect(),
        ..Default::default()
    };
    // Split the second iteration immediately after its entry checks.
    let state = &shared.domain.party;
    assert_eq!(shared.account.session_for_player(200), Some(8));
    assert!(shared.party_entry_active(&run));
    assert_eq!(state.inspect_party(run.party_id).as_ref(), Some(&party));
    shared
        .handle_battle_result(ServerSource::new(SERVICE_ID_BATTLE, 4), result)
        .await;
    assert!(
        !shared
            .domain
            .battle
            .active_battles
            .lock()
            .unwrap()
            .contains_key(&51)
    );
    assert!(state.party_recovery_pending(51));
    let observed = tokio::time::timeout(Duration::from_secs(2), snapshot)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed, (51, 99, vec![7, 8]));

    // Recovery uses that frozen list for unbind. Exercise the state steps on
    // either side of the omitted Gateway bind while entry still holds both guards.
    assert!(!shared.try_mark_party_battle_route_attempt(&run, 8));
    assert!(!shared.commit_party_entry_route(&party, &run, 1));
    assert!(!shared.party_entry_active(&run));
    assert_eq!(state.lock_route_attempts().instance_for(51, 8), Some(&4));
}

tokio::task_local! {
    static ABORT_BEFORE_MARK: (u32, u64);
}

pub(super) async fn before_member_mark(shared: &GameShared, run: &PartyDungeonRecord, slot: usize) {
    if slot != 1
        || ABORT_BEFORE_MARK.try_with(|id| *id).ok() != Some((run.battle_id, run.party_dungeon_id))
    {
        return;
    }
    let snapshot = GameShared::observe_next_recovery_snapshot();
    shared
        .handle_battle_result(
            ServerSource::new(SERVICE_ID_BATTLE, 4),
            BattleResultReq {
                battle_id: run.battle_id,
                party_dungeon_id: run.party_dungeon_id,
                copy_id: run.copy_id,
                mode: BattleMode::PartyDungeon as i32,
                reason: 4, // BattleEndReason::Abort
                pve_result: PveResult::Aborted as i32,
                players: run
                    .members
                    .iter()
                    .enumerate()
                    .map(|(slot, member)| BattlePlayerResult {
                        player_id: member.player_id,
                        slot: slot as i32,
                        camp: 2,
                        win: false,
                    })
                    .collect(),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(snapshot.await.unwrap(), (51, 99, vec![7]));
    assert!(shared.domain.party.party_recovery_pending(51));
    assert!(!shared.party_entry_active(run));
}

fn reply(session: &BackendSession, serial: i32, response: MessageType, source: Option<(u32, i32)>) {
    assert!(serial < 0);
    let (id, payload) = encode_message(&response).unwrap();
    let (serial, id, payload) = if let Some((service, instance)) = source {
        let forward = ForwardToServerReq {
            target_service_id: SERVICE_ID_GAME,
            target_instance_id: 1,
            source_service_id: service,
            source_instance_id: instance as u32,
            payload: encode_frame(BACKEND_CMD_BUSINESS, id as u16, -serial, 0, &payload).to_vec(),
        };
        let (id, payload) = encode_message(&forward.into()).unwrap();
        (0, id, payload)
    } else {
        (-serial, id, payload)
    };
    session.handle_control_frame(BackendFrame {
        cmd: BACKEND_CMD_CONTROL,
        msg_id: id as u16,
        serial,
        session_id: 0,
        payload: payload.into(),
    });
}

#[tokio::test(flavor = "current_thread")]
async fn aborted_before_member_mark_prevents_late_gateway_route_after_recovery() {
    let (shared, reservation) = reserved_pair();
    let party_id = reservation.party_id;
    let (identity, owner) = ConnectionIdentity::issue_owned(7);
    let delegate = PlayerSessionDelegate::new(7, shared.clone(), identity);
    delegate.bind_fixture_identity(owner);
    *delegate.account_id.lock().unwrap() = Some(100);
    let scene = SceneInfo {
        map_id: 1001,
        ..Default::default()
    };
    let mut routes = HashMap::new();
    let mut accepted = HashMap::new();
    let mut members = Vec::new();
    let mut specs = Vec::new();
    for (slot, (player_id, session_id)) in [(100, 7), (200, 8)].into_iter().enumerate() {
        shared.domain.town.bind_town_session(session_id, 3);
        routes.insert((session_id, SERVICE_ID_TOWN), 3);
        accepted.insert(session_id, 1);
        members.push(PartyDungeonMemberReturn {
            player_id,
            session_id,
            town_instance_id: 3,
            enter_id: 1,
            return_enter_id: 0,
            scene: scene.clone(),
            movement: Default::default(),
        });
        specs.push(BattlePlayerSpec {
            player_id,
            session_id,
            slot: slot as i32,
            class_id: 1,
            camp: 2,
            ..Default::default()
        });
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(tx);
    let entry = ABORT_BEFORE_MARK.scope((51, 99), async {
        let mut permit = Some(shared.account.account_gate.acquire(100).await);
        let guard = shared.account.try_begin_transition(&[7, 8]).unwrap();
        let response = delegate
            .start_party_dungeon(
                PartyEnterDungeonReq {
                    copy_id: 17,
                    room_id: 20017,
                },
                reservation,
                members,
                specs,
                51,
                99,
                Duration::from_secs(10),
                &mut permit,
            )
            .await;
        assert_eq!(response.code, 409);
        assert_eq!(response.message, "party battle bind ownership changed");
        assert!(permit.is_none());
        assert_eq!(
            shared
                .domain
                .party
                .lock_route_attempts()
                .instance_for(51, 8),
            None
        );
        drop(guard);
        while shared.domain.party.party_recovery_pending(51) {
            tokio::task::yield_now().await;
        }
    });
    tokio::pin!(entry);
    let mut mutations = Vec::new();
    let mut returns = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            // Drain queued pushes before accepting completion on this single-thread runtime.
            let data = tokio::select! {
                biased;
                data = rx.recv() => data.unwrap(),
                () = &mut entry => break,
            };
            let frame = try_extract_frame(&mut BytesMut::from(data.as_ref()))
                .unwrap()
                .unwrap();
            let mut message = decode_message(frame.msg_id as u32, &frame.payload).unwrap();
            let mut source = None;
            let mut serial = frame.serial;
            if let MessageType::GatewayInternalForwardToServerReq(forward) = message {
                source = Some((forward.target_service_id, forward.target_instance_id));
                let inner = try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
                    .unwrap()
                    .unwrap();
                serial = inner.serial;
                message = decode_message(inner.msg_id as u32, &inner.payload).unwrap();
            }
            let response: MessageType = match message {
                MessageType::GatewayInternalBindServiceReq(req) => {
                    assert_eq!(source, None);
                    let instance_id = match (req.service_id, req.session_id, req.target_instance_id)
                    {
                        (SERVICE_ID_BATTLE, 7, -1) => 4,
                        (SERVICE_ID_BATTLE, 8, 4) => panic!("late member bind must be prevented"),
                        (SERVICE_ID_TOWN, sid, 3) => {
                            assert_eq!(accepted[&sid], 2);
                            3
                        }
                        _ => panic!("unexpected bind target"),
                    };
                    let key = (req.session_id, req.service_id);
                    routes.insert(key, instance_id);
                    mutations.push((key, Some(instance_id)));
                    BindServiceResp {
                        session_id: req.session_id,
                        service_id: req.service_id,
                        instance_id,
                        ..Default::default()
                    }
                    .into()
                }
                MessageType::GatewayInternalUnbindServiceReq(req) => {
                    assert_eq!(source, None);
                    let key = (req.session_id, req.service_id);
                    routes.remove(&key);
                    mutations.push((key, None));
                    UnbindServiceResp {
                        session_id: req.session_id,
                        service_id: req.service_id,
                        ..Default::default()
                    }
                    .into()
                }
                MessageType::BattleInternalBattleCreateReq(req) => {
                    assert_eq!(source, Some((SERVICE_ID_BATTLE, 4)));
                    assert_eq!(routes[&(7, SERVICE_ID_BATTLE)], 4);
                    assert_eq!(
                        (req.battle_id, req.party_dungeon_id, req.players.len()),
                        (51, 99, 2)
                    );
                    BattleCreateResp {
                        battle_id: 51,
                        battle_instance_id: 4,
                        ..Default::default()
                    }
                    .into()
                }
                MessageType::TownInternalTownScenePlayersReq(req) => {
                    assert_eq!(source, Some((SERVICE_ID_TOWN, 3)));
                    let id = accepted[&req.session_id];
                    TownScenePlayersResp {
                        scene: Some(scene.clone()),
                        player_ids: vec![req.player_id],
                        enter_ids: vec![id],
                        accepted_enter_ids: vec![id],
                        ..Default::default()
                    }
                    .into()
                }
                MessageType::TownInternalTownEnterSceneReq(req) => {
                    assert_eq!(source, Some((SERVICE_ID_TOWN, 3)));
                    assert_eq!(req.enter_id, 2);
                    assert_eq!(accepted.insert(req.session_id, req.enter_id), Some(1));
                    TownEnterSceneResp {
                        town_instance_id: 3,
                        scene: Some(scene.clone()),
                        enter_id: req.enter_id,
                        ..Default::default()
                    }
                    .into()
                }
                MessageType::GamePartyStatePush(_) => continue,
                MessageType::GamePartyDungeonReturnPush(push) => {
                    assert_eq!(
                        (push.battle_id, push.party_dungeon_id, push.enter_id),
                        (51, 99, 2)
                    );
                    returns.push(frame.session_id);
                    continue;
                }
                _ => panic!("unexpected message during aborted entry"),
            };
            reply(&shared.session, serial, response, source);
        }
    })
    .await
    .expect("entry and recovery must complete");
    assert!(rx.is_empty());
    assert!(shared.account.try_begin_transition(&[7, 8]).is_some());
    assert!(
        !shared
            .domain
            .party
            .inspect_party(party_id)
            .unwrap()
            .in_dungeon
    );
    assert!(shared.domain.party.party_dungeon(51).is_none());
    assert!(
        shared
            .domain
            .party
            .lock_route_attempts()
            .instance_for(51, 8)
            .is_none()
    );
    assert!(
        shared
            .domain
            .battle
            .active_battles
            .lock()
            .unwrap()
            .is_empty()
    );
    assert!(
        shared
            .domain
            .battle
            .battle_sessions
            .lock()
            .unwrap()
            .is_empty()
    );
    assert!(
        shared
            .domain
            .battle
            .player_battles
            .lock()
            .unwrap()
            .is_empty()
    );
    assert_eq!(returns, vec![7]);
    assert_eq!(accepted, HashMap::from([(7, 2), (8, 1)]));
    assert_eq!(
        mutations,
        vec![
            ((7, SERVICE_ID_BATTLE), Some(4)),
            ((7, SERVICE_ID_BATTLE), None),
            ((7, SERVICE_ID_TOWN), Some(3)),
        ]
    );
    assert_eq!(
        routes,
        HashMap::from([((7, SERVICE_ID_TOWN), 3), ((8, SERVICE_ID_TOWN), 3),])
    );
}

#[tokio::test]
async fn disconnect_between_reservation_lookup_and_release_leaves_party_reserved() {
    let (shared, party) = reserved_pair();
    let _entry = shared.account.try_begin_transition(&[7, 8]).unwrap();
    let id = party.party_id;
    // Split finish_party_dungeon_reservation at its two separate lock scopes.
    let saved = shared.domain.party.inspect_party(id).unwrap();
    assert_eq!(saved.leader_player_id, 100);
    assert!(shared.mark_session_offline_with_sessions(
        100,
        7,
        &mut shared.account.account_sessions.lock().unwrap()
    ));
    assert_eq!(
        shared.set_party_dungeon(id, saved.leader_player_id, false),
        Err(PartyError::NotCaptain)
    );
    let current = shared.domain.party.inspect_party(id).unwrap();
    assert_eq!(current.leader_player_id, 200);
    assert!(current.in_dungeon);
}
