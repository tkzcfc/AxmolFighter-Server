use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use backend_framework::codec::{BackendFrame, encode_frame, try_extract_frame};
use backend_framework::service_id::{SERVICE_ID_BATTLE, SERVICE_ID_GAME};
use backend_framework::session::BackendSession;
use backend_framework::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};
use bytes::BytesMut;
use protocol::battle_internal::{BattleCancelResp, BattleCreateResp};
use protocol::gateway_internal::{BindServiceResp, ForwardToServerReq, UnbindServiceResp};
use protocol::message_map::{decode_message, encode_message};
use protocol::town_internal::{TownEnterSceneResp, TownLeaveSceneResp, TownScenePlayersResp};
use protocol::types::{BattlePlayerSpec, CharacterInfo, SceneInfo, TownMovement};
use sqlx::postgres::PgPoolOptions;

use super::*;
use crate::game_shared::{GameShared, PartyDungeonMemberReturn};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    LostPreselection,
    InvalidPreselection,
    LostCreate,
    UnexpectedCreate,
    WrongCreateMetadata,
    FailedMemberBind,
    PartialTownLeave,
    OfflineDuringCreate,
    OfflineDuringCancel,
    ExhaustedReturnId,
    None,
}

fn reply(session: &BackendSession, serial: i32, message: MessageType, source: Option<(u32, i32)>) {
    let (id, payload) = encode_message(&message).unwrap();
    let (serial, id, payload) = if let Some((service, instance)) = source {
        let forward: MessageType = ForwardToServerReq {
            target_service_id: SERVICE_ID_GAME,
            target_instance_id: 1,
            source_service_id: service,
            source_instance_id: instance as u32,
            payload: encode_frame(BACKEND_CMD_BUSINESS, id as u16, -serial, 0, &payload).to_vec(),
        }
        .into();
        let (id, payload) = encode_message(&forward).unwrap();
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

// Exercise the production orchestration after configuration validation/ID allocation,
// using real backend frames and RPC correlation without a PostgreSQL dependency.
async fn entry_with_fault(fault: Fault, count: usize) {
    let shared = GameShared::new(
        PgPoolOptions::new()
            .connect_lazy("postgres://test:test@127.0.0.1/test")
            .unwrap(),
        Arc::new(crate::tables::tests::sample_tables()),
        BackendSession::new(SERVICE_ID_GAME, 1),
    );
    let delegate = Arc::new(PlayerSessionDelegate::new(7, shared.clone()));
    *delegate.account_id.lock().unwrap() = Some(100);
    let scene = SceneInfo {
        map_id: 1001,
        ..Default::default()
    };
    let members: Vec<_> = (0..count)
        .map(|slot| {
            let player_id = 100 + slot as i64;
            let session_id = 7 + slot as u32;
            shared
                .account_sessions
                .lock()
                .unwrap()
                .insert(player_id, session_id);
            shared.bind_town_session(session_id, 3);
            shared.set_selected_character_for_session(
                session_id,
                CharacterInfo {
                    name: format!("Member{slot}"),
                    class_id: slot as i32 + 1,
                    character_id: player_id + 1000,
                    ..Default::default()
                },
            );
            PartyDungeonMemberReturn {
                player_id,
                session_id,
                town_instance_id: 3,
                enter_id: if fault == Fault::ExhaustedReturnId {
                    u64::MAX
                } else {
                    2
                },
                return_enter_id: 0,
                scene: scene.clone(),
                movement: TownMovement::default(),
            }
        })
        .collect();
    let mut town_present: HashSet<u32> = members.iter().map(|member| member.session_id).collect();
    let mut town_latest: HashMap<u32, u64> = members
        .iter()
        .map(|member| (member.session_id, 2))
        .collect();
    let mut town_accepted: HashMap<u32, u64> = members
        .iter()
        .map(|member| (member.session_id, 2))
        .collect();
    let presence = PartyPresence {
        participants: members
            .iter()
            .map(|member| (member.player_id, member.session_id))
            .collect(),
        town_instance_id: 3,
    };
    let captain = party_member(100, &shared.character_for_session(7).unwrap());
    let mut party = shared
        .create_party("Recovery".into(), captain.clone(), &presence)
        .unwrap();
    for member in &members[1..] {
        let invite = shared
            .invite_to_party(
                captain.clone(),
                member.player_id,
                &party,
                &presence,
                Instant::now(),
            )
            .unwrap();
        party = shared
            .respond_party_invitation(
                member.session_id,
                invite,
                invite.invitation_id,
                true,
                party_member(
                    member.player_id,
                    &shared.character_for_session(member.session_id).unwrap(),
                ),
                &party,
                Some(&presence),
                Instant::now(),
            )
            .unwrap()
            .unwrap();
    }
    let reservation = shared.reserve_party_dungeon(&party, &presence).unwrap();
    let party_id = party.party_id;
    let specs: Vec<_> = members
        .iter()
        .enumerate()
        .map(|(slot, member)| BattlePlayerSpec {
            session_id: member.session_id,
            player_id: member.player_id,
            slot: slot as i32,
            class_id: slot as i32 + 1,
            ..Default::default()
        })
        .collect();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    let running = delegate.clone();
    let saved_members = members.clone();
    let mut task = tokio::spawn(async move {
        let sessions: Vec<_> = saved_members
            .iter()
            .map(|member| member.session_id)
            .collect();
        let _guard = running.shared.try_begin_transition(&sessions).unwrap();
        let response = running
            .start_party_dungeon(
                PartyEnterDungeonReq {
                    copy_id: 17,
                    room_id: 20017,
                },
                reservation,
                saved_members,
                specs,
                71,
                902,
                Duration::from_millis(40),
            )
            .await;
        drop(_guard);
        if matches!(
            fault,
            Fault::OfflineDuringCreate | Fault::OfflineDuringCancel
        ) {
            while running.shared.party_dungeon(71).is_some() {
                tokio::task::yield_now().await;
            }
        }
        response
    });
    let mut creates = 0;
    let mut cancels = 0;
    let mut preselects = 0;
    let mut unbinds = HashMap::new();
    let mut town_leaves = HashSet::new();
    let mut restored = HashSet::new();
    let mut town_binds = HashSet::new();
    let mut starts = HashSet::new();
    let mut returns = HashSet::new();
    let result = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let data = tokio::select! {
                biased;
                data = receiver.recv() => data.unwrap(),
                result = &mut task => break result.unwrap(),
            };
            let frame = try_extract_frame(&mut BytesMut::from(data.as_ref()))
                .unwrap()
                .unwrap();
            let mut message = decode_message(frame.msg_id as u32, &frame.payload).unwrap();
            let mut serial = frame.serial;
            let mut source = None;
            if let MessageType::GatewayInternalForwardToServerReq(forward) = message {
                source = Some((forward.target_service_id, forward.target_instance_id));
                let inner = try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
                    .unwrap()
                    .unwrap();
                serial = inner.serial;
                message = decode_message(inner.msg_id as u32, &inner.payload).unwrap();
            }
            if serial < 0 {
                if town_binds.len() != count {
                    assert!(
                        shared.inspect_party(party_id).unwrap().in_dungeon,
                        "reservation released during {fault:?}"
                    );
                }
                assert!(shared.try_begin_transition(&[7]).is_none());
                if count > 1 {
                    assert!(shared.try_begin_transition(&[8]).is_none());
                }
            }
            let response: MessageType = match message {
                MessageType::GatewayInternalBindServiceReq(req)
                    if req.service_id == SERVICE_ID_BATTLE =>
                {
                    if req.target_instance_id == -1 {
                        preselects += 1;
                        assert_eq!(req.session_id, 7);
                        if fault == Fault::LostPreselection {
                            continue;
                        }
                    } else {
                        assert_eq!(req.target_instance_id, 4);
                        assert!((8..7 + count as u32).contains(&req.session_id));
                    }
                    BindServiceResp {
                        session_id: if fault == Fault::InvalidPreselection {
                            999
                        } else {
                            req.session_id
                        },
                        service_id: SERVICE_ID_BATTLE,
                        instance_id: 4,
                        code: if fault == Fault::FailedMemberBind && req.session_id == 8 {
                            503
                        } else {
                            0
                        },
                        message: String::new(),
                    }
                    .into()
                }
                MessageType::BattleInternalBattleCreateReq(req) => {
                    assert_eq!(source, Some((SERVICE_ID_BATTLE, 4)));
                    assert_eq!(preselects, 1);
                    creates += 1;
                    assert_eq!(creates, 1, "Create must never be retried");
                    assert_eq!(req.battle_id, 71);
                    assert_eq!(req.players.len(), count);
                    assert_eq!(req.copy_id, 17);
                    assert_eq!(req.party_dungeon_id, 902);
                    assert!(shared.party_dungeon(71).is_some());
                    if fault == Fault::OfflineDuringCreate {
                        use backend_framework::delegate::BackendDelegate;
                        shared.on_server_offline(SERVICE_ID_BATTLE, 4);
                        assert!(shared.party_recovery_pending(71));
                    }
                    if fault == Fault::LostCreate {
                        continue;
                    }
                    if matches!(fault, Fault::UnexpectedCreate | Fault::OfflineDuringCancel) {
                        BattleCancelResp { code: 0 }.into()
                    } else {
                        BattleCreateResp {
                            code: 0,
                            message: String::new(),
                            battle_id: 71,
                            battle_instance_id: if fault == Fault::WrongCreateMetadata {
                                5
                            } else {
                                4
                            },
                        }
                        .into()
                    }
                }
                MessageType::BattleInternalBattleCancelReq(req) => {
                    assert_eq!(source, Some((SERVICE_ID_BATTLE, 4)));
                    assert_eq!(req.battle_id, 71);
                    assert!(shared.party_dungeon(71).is_some());
                    assert!(starts.is_empty());
                    cancels += 1;
                    if fault == Fault::OfflineDuringCancel {
                        use backend_framework::delegate::BackendDelegate;
                        shared.on_server_offline(SERVICE_ID_BATTLE, 4);
                        assert!(shared.party_recovery_pending(71));
                        // The pending Cancel RPC gets no reply from the lost instance.
                        continue;
                    }
                    BattleCancelResp {
                        code: if cancels == 1 { 2 } else { 1 },
                    }
                    .into()
                }
                MessageType::GatewayInternalUnbindServiceReq(req)
                    if req.service_id == SERVICE_ID_BATTLE =>
                {
                    if creates > 0
                        && !matches!(
                            fault,
                            Fault::OfflineDuringCreate | Fault::OfflineDuringCancel
                        )
                    {
                        assert!(cancels >= 2);
                    }
                    let attempts = unbinds.entry(req.session_id).or_insert(0);
                    *attempts += 1;
                    // A successful reply for the wrong session is not an ACK for this bind.
                    UnbindServiceResp {
                        session_id: if *attempts == 2 { 999 } else { req.session_id },
                        service_id: SERVICE_ID_BATTLE,
                        code: if *attempts == 1 { 503 } else { 0 },
                        message: String::new(),
                    }
                    .into()
                }
                MessageType::TownInternalTownLeaveSceneReq(req) => {
                    assert_eq!(source, Some((SERVICE_ID_TOWN, 3)));
                    assert!(
                        shared.party_dungeon(71).is_some(),
                        "save return state before leaving"
                    );
                    town_leaves.insert(req.session_id);
                    let failed = fault == Fault::PartialTownLeave && req.session_id == 8;
                    if !failed {
                        town_present.remove(&req.session_id);
                    }
                    TownLeaveSceneResp {
                        code: if failed { 503 } else { 0 },
                        message: String::new(),
                    }
                    .into()
                }
                MessageType::GatewayInternalUnbindServiceReq(req) => {
                    assert_eq!(req.service_id, SERVICE_ID_TOWN);
                    UnbindServiceResp {
                        session_id: req.session_id,
                        service_id: SERVICE_ID_TOWN,
                        code: 0,
                        message: String::new(),
                    }
                    .into()
                }
                MessageType::TownInternalTownScenePlayersReq(req) => {
                    assert_eq!(source, Some((SERVICE_ID_TOWN, 3)));
                    TownScenePlayersResp {
                        code: 0,
                        scene: town_present
                            .contains(&req.session_id)
                            .then(|| scene.clone()),
                        player_ids: vec![req.player_id],
                        enter_ids: vec![*town_latest.get(&req.session_id).unwrap()],
                        accepted_enter_ids: vec![if town_present.contains(&req.session_id) {
                            *town_accepted.get(&req.session_id).unwrap()
                        } else {
                            0
                        }],
                        ..Default::default()
                    }
                    .into()
                }
                MessageType::TownInternalTownEnterSceneReq(req) => {
                    assert_eq!(source, Some((SERVICE_ID_TOWN, 3)));
                    assert_eq!(unbinds.len(), count);
                    assert!(unbinds.values().all(|attempts| *attempts >= 3));
                    let latest = town_latest.entry(req.session_id).or_insert(0);
                    assert!(req.enter_id > *latest, "Town rejects replayed entry IDs");
                    *latest = req.enter_id;
                    town_accepted.insert(req.session_id, req.enter_id);
                    town_present.insert(req.session_id);
                    assert!(restored.insert(req.session_id));
                    TownEnterSceneResp {
                        code: 0,
                        town_instance_id: 3,
                        scene: Some(scene.clone()),
                        enter_id: req.enter_id,
                        ..Default::default()
                    }
                    .into()
                }
                MessageType::GatewayInternalBindServiceReq(req) => {
                    assert_eq!(req.service_id, SERVICE_ID_TOWN);
                    assert_eq!(req.target_instance_id, 3);
                    town_binds.insert(req.session_id);
                    BindServiceResp {
                        session_id: req.session_id,
                        service_id: SERVICE_ID_TOWN,
                        instance_id: 3,
                        code: 0,
                        message: String::new(),
                    }
                    .into()
                }
                MessageType::GamePartyDungeonStartPush(push) => {
                    assert_eq!(fault, Fault::None);
                    assert_eq!(town_leaves.len(), count);
                    assert_eq!(
                        (
                            push.battle_id,
                            push.room_id,
                            push.copy_id,
                            push.party_dungeon_id
                        ),
                        (71, 20017, 17, 902)
                    );
                    assert_eq!(push.class_ids, (1..=count as i32).collect::<Vec<_>>());
                    assert!(starts.insert(frame.session_id));
                    continue;
                }
                MessageType::GamePartyDungeonReturnPush(push) => {
                    assert_eq!(town_binds.len(), count);
                    assert_eq!(
                        push.enter_id,
                        *town_accepted.get(&frame.session_id).unwrap()
                    );
                    assert!(returns.insert(frame.session_id));
                    continue;
                }
                MessageType::GamePartyStatePush(push) => {
                    if !push.in_dungeon
                        && matches!(
                            fault,
                            Fault::PartialTownLeave
                                | Fault::OfflineDuringCreate
                                | Fault::OfflineDuringCancel
                        )
                    {
                        assert_eq!(town_binds.len(), count, "unlocked before full restoration");
                    }
                    continue;
                }
                MessageType::GameBattleServerOfflinePush(_) => continue,
                _ => panic!("unexpected transport request in {fault:?}"),
            };
            reply(&shared.session, serial, response, source);
        }
    })
    .await
    .expect("party entry/recovery must finish after confirmed cleanup");
    if fault == Fault::ExhaustedReturnId {
        assert_eq!(result.code, 409);
        assert_eq!(result.message, "town entry id exhausted");
        assert_eq!(preselects, 0);
        assert_eq!(creates, 0);
        assert!(starts.is_empty());
        assert!(!shared.inspect_party(party_id).unwrap().in_dungeon);
        return;
    }
    assert_eq!(preselects, 1);
    if fault == Fault::OfflineDuringCancel {
        assert_eq!(
            cancels, 1,
            "offline recovery must supersede cancellation retry"
        );
    }
    assert!(
        shared
            .try_begin_transition(
                &members
                    .iter()
                    .map(|member| member.session_id)
                    .collect::<Vec<_>>()
            )
            .is_some()
    );
    let retained = shared.inspect_party(party_id).unwrap();
    assert_eq!(retained.members.len(), count);
    if fault == Fault::None {
        assert_eq!(result.code, 0);
        assert_eq!(starts.len(), count);
        assert!(retained.in_dungeon);
    } else {
        assert_ne!(result.code, 0);
        assert!(starts.is_empty());
        assert!(!retained.in_dungeon);
        assert!(shared.party_dungeon(71).is_none());
        assert_eq!(
            unbinds.len(),
            if matches!(
                fault,
                Fault::FailedMemberBind
                    | Fault::PartialTownLeave
                    | Fault::OfflineDuringCreate
                    | Fault::OfflineDuringCancel
            ) {
                count
            } else {
                1
            }
        );
        for member in &members {
            assert!(!shared.session_in_battle(member.session_id));
            assert!(shared.active_battle_for_player(member.player_id).is_none());
            assert_eq!(shared.town_instance_for_session(member.session_id), Some(3));
        }
        if matches!(
            fault,
            Fault::PartialTownLeave | Fault::OfflineDuringCreate | Fault::OfflineDuringCancel
        ) {
            assert_eq!(restored.len(), count);
            assert_eq!(returns.len(), count);
        }
    }
}

#[tokio::test]
async fn lost_create_cancels_fixed_destination_and_retries_cleanup() {
    entry_with_fault(Fault::LostCreate, 2).await;
}

#[tokio::test]
async fn failed_member_bind_cancels_and_unbinds_every_attempt() {
    entry_with_fault(Fault::FailedMemberBind, 2).await;
}

#[tokio::test]
async fn partial_town_leave_restores_all_before_unlocking() {
    entry_with_fault(Fault::PartialTownLeave, 2).await;
}

#[tokio::test]
async fn offline_during_create_hands_entry_guards_to_return_task() {
    entry_with_fault(Fault::OfflineDuringCreate, 2).await;
}

#[tokio::test]
async fn offline_during_cancel_hands_entry_guards_to_return_task() {
    entry_with_fault(Fault::OfflineDuringCancel, 2).await;
}

#[tokio::test]
async fn exhausted_return_id_rejects_entry_before_gateway_mutation() {
    entry_with_fault(Fault::ExhaustedReturnId, 2).await;
}

#[tokio::test]
async fn preselection_uncertainty_cleans_captain_without_creating() {
    entry_with_fault(Fault::LostPreselection, 2).await;
    entry_with_fault(Fault::InvalidPreselection, 2).await;
}

#[tokio::test]
async fn invalid_create_replies_cancel_original_destination() {
    entry_with_fault(Fault::UnexpectedCreate, 2).await;
    entry_with_fault(Fault::WrongCreateMetadata, 2).await;
}

#[tokio::test]
async fn one_to_four_members_start_only_after_all_leave() {
    for count in 1..=4 {
        entry_with_fault(Fault::None, count).await;
    }
}
