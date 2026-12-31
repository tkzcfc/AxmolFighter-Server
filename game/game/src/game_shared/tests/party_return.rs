use super::*;

async fn exercise_monotonic_party_return(lose_enter_response: bool, restart_town: bool, standing: bool) {
    use crate::domain::town::StandingTownBinding;
    use std::num::{NonZeroU32, NonZeroU64};
    use protocol::town_internal::town_enter_standing_scene_req::Anchor;
    use protocol::types::{SceneEnterType, TownMovement, TownPlayerInfo};
    use backend_framework::codec::{BackendFrame, encode_frame, try_extract_frame};
    use backend_framework::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};
    use bytes::BytesMut;
    use protocol::message_map::{decode_message, encode_message};

    let shared = test_shared();
    if standing {
        shared.domain.party.party_authority.lock().unwrap()
            .create("Solo".into(), party_member(100)).unwrap();
    } else {
        add_two_player_party(&shared);
    }
    let party = shared.domain.party.party_for_player(100).unwrap();
    let party = shared.set_party_dungeon(party.party_id, 100, true).unwrap();
    let scene = protocol::types::SceneInfo {
        r#type: SceneEnterType::Map as i32,
        map_id: 1001,
        ..Default::default()
    };
    let members: Vec<_> = [(100, 7), (200, 8)]
        .into_iter()
        .take(party.members.len())
        .map(|(player_id, session_id)| {
            shared
                .account
                .account_sessions
                .lock()
                .unwrap()
                .insert(player_id, session_id);
            shared.account.seed_selection_for_test(
                player_id,
                session_id,
                crate::account::SelectedCharacter::for_test(protocol::types::CharacterInfo {
                    character_id: player_id + 1000,
                    active_pet_id: Some(0),
                    current_weapon_id: Some(0),
                    class_id: 1,
                    profession_id: 1,
                    ..Default::default()
                }),
            );
            let standing_return = standing.then(|| {
                let selection = shared.account.ready_selection_ref_for_session(session_id).unwrap();
                let epoch = shared.domain.town.town_service_epoch();
                let binding = StandingTownBinding {
                    selection,
                    epoch,
                    instance_id: 3,
                    scene_id: NonZeroU64::new(501).unwrap(),
                    accepted_enter_id: NonZeroU64::new(1).unwrap(),
                    map_id: NonZeroU32::new(1001).unwrap(),
                };
                let mut towns = shared.domain.town.town_sessions.lock().unwrap();
                shared.domain.town.bind_standing_town_locked(&mut towns, binding);
                let anchor = towns[&session_id].standing_return_anchor(selection, epoch).unwrap();
                shared.domain.town.clear_town_session_locked(&mut towns, session_id);
                anchor
            });
            PartyDungeonMemberReturn {
                player_id,
                session_id,
                town_instance_id: 3,
                enter_id: 2,
                return_enter_id: 3,
                standing_return,
                scene: scene.clone(),
                movement: Default::default(),
            }
        })
        .collect();
    let record = PartyDungeonRecord {
        reservation_id: party.reservation_id.unwrap(),
        battle_id: 71,
        battle_instance_id: 4,
        copy_id: 17,
        room_id: 20017,
        party_dungeon_id: 902,
        members,
    };
    shared
        .domain
        .party
        .register_party_dungeon(record.clone())
        .unwrap();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    let returning = shared.clone();
    let mut handle = tokio::spawn(async move {
        returning
            .return_party_dungeon_timeout(record, &[7, 8], Duration::from_millis(40), true)
            .await
    });
    let mut entered = HashSet::new();
    let mut binds = HashMap::new();
    let mut pushes = HashSet::new();
    let mut latest: HashMap<u32, u64> = [(7, 2), (8, 2)].into_iter().collect();
    let mut actual_accepted: HashMap<u32, u64> = HashMap::new();
    let mut restarted = false;
    let mut lost_final = false;
    let mut confirmed = HashSet::new();
    let mut appearance_updates = 0;
    let mut standing_player = None;
    let mut rejected_evidence = false;
    let mut valid_retry = false;
    let expected_sessions: HashSet<u32> = if standing { [7].into() } else { [7, 8].into() };
    tokio::time::timeout(Duration::from_secs(7), async {
        loop {
            let data = tokio::select! {
                biased;
                data = receiver.recv() => data.unwrap(),
                result = &mut handle => { result.unwrap(); break; }
            };
            let frame = try_extract_frame(&mut BytesMut::from(data.as_ref()))
                .unwrap()
                .unwrap();
            let message = decode_message(frame.msg_id as u32, &frame.payload).unwrap();
            let (serial, response, forwarded) = match message {
                MessageType::GatewayInternalForwardToServerReq(forward) => {
                    assert_eq!(forward.target_service_id, SERVICE_ID_TOWN);
                    let inner = try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
                        .unwrap()
                        .unwrap();
                    let response = match decode_message(inner.msg_id as u32, &inner.payload)
                        .unwrap()
                    {
                        MessageType::TownInternalTownScenePlayersReq(req) => {
                            assert!(req.subscribed_only);
                            let present = entered.contains(&req.session_id);
                            let final_batch = expected_sessions.iter().all(|&sid| shared.domain.town.session_in_town(sid));
                            let mut scene_id = present.then_some(777);
                            let mut standing_enter_id = (standing && present).then_some(3);
                            if standing && present && !final_batch {
                                if !rejected_evidence {
                                    // Lost ACK: high water is not standing proof. With an ACK,
                                    // even an otherwise valid snapshot cannot change the scene.
                                    if lose_enter_response {
                                        standing_enter_id = Some(4);
                                    } else {
                                        scene_id = Some(778);
                                    }
                                    rejected_evidence = true;
                                } else {
                                    valid_retry = true;
                                }
                            }
                            if final_batch {
                                assert!(
                                    shared
                                        .domain
                                        .party
                                        .inspect_party(party.party_id)
                                        .unwrap()
                                        .in_dungeon()
                                );
                                for &sid in &expected_sessions {
                                    assert_ne!(
                                        shared.domain.party.party_dungeon_member_status(71, sid),
                                        PartyDungeonMemberStatus::Returned
                                    );
                                }
                                if restarted && req.session_id == 8 && !lost_final {
                                    lost_final = true;
                                    confirmed.clear();
                                    continue;
                                }
                                confirmed.insert(req.session_id);
                            }
                            protocol::town_internal::TownScenePlayersResp {
                                code: 0,
                                scene: present.then(|| scene.clone()),
                                // Only the post-bind snapshot contains the other member.
                                players: if standing {
                                    standing_player.clone().into_iter().collect()
                                } else if final_batch {
                                    vec![protocol::types::TownPlayerInfo {
                                        player_id: if req.session_id == 7 { 200 } else { 100 },
                                        ..Default::default()
                                    }]
                                } else {
                                    vec![]
                                },
                                player_ids: vec![req.player_id],
                                scene_id,
                                standing_enter_id,
                                enter_ids: vec![latest[&req.session_id]],
                                accepted_enter_ids: vec![
                                    actual_accepted.get(&req.session_id).copied().unwrap_or(0),
                                ],
                                ..Default::default()
                            }
                            .into()
                        }
                        MessageType::TownInternalTownEnterStandingSceneReq(req) => {
                            assert!(standing);
                            assert_eq!((req.player_id, req.session_id, req.enter_id), (100, 7, 3));
                            assert_eq!(req.anchor, Some(Anchor::DepartedEnterId(1)));
                            assert_eq!(forward.target_instance_id, 3);
                            assert!(entered.insert(req.session_id), "trusted return must not be replayed");
                            // A later, rejected attempt must not change the accepted return ID.
                            latest.insert(7, 4);
                            actual_accepted.insert(7, 3);
                            let own = TownPlayerInfo {
                                player_id: 100,
                                motion_seq: 10,
                                appearance: req.appearance,
                                movement: Some(TownMovement {
                                    pos: Some(Default::default()),
                                    vel: Some(Default::default()),
                                    ..Default::default()
                                }),
                            };
                            standing_player = Some(own.clone());
                            if lose_enter_response {
                                continue;
                            }
                            protocol::town_internal::TownEnterStandingSceneResp {
                                entry: Some(protocol::town_internal::TownEnterSceneResp {
                                    town_instance_id: 3,
                                    scene: Some(scene.clone()),
                                    players: vec![own],
                                    enter_id: 3,
                                    ..Default::default()
                                }),
                                scene_id: Some(777),
                            }.into()
                        }
                        MessageType::TownInternalTownEnterSceneReq(req) => {
                            assert!(!standing, "trusted returns cannot downgrade to ordinary entry");
                            assert!(entered.insert(req.session_id), "member must enter once");
                            assert!(
                                req.enter_id > latest[&req.session_id],
                                "reject stale entry even after leave"
                            );
                            latest.insert(req.session_id, req.enter_id);
                            actual_accepted.insert(req.session_id, req.enter_id);
                            assert_eq!(req.enter_id, if restarted { 5 } else { 3 });
                            if lose_enter_response && req.session_id == 7 {
                                // Town committed this enter; its RPC response is lost.
                                let original = req.appearance.unwrap();
                                assert_eq!(
                                    (original.pet_id, original.current_weapon_id),
                                    (0, Some(0))
                                );
                                let mut character =
                                    (*shared.account.character_for_session(7).unwrap()).clone();
                                character.character.active_pet_id = Some(42);
                                character.character.current_weapon_id = Some(3001);
                                shared.account.seed_selection_for_test(100, 7, character);
                                continue;
                            }
                            protocol::town_internal::TownEnterSceneResp {
                                code: 0,
                                town_instance_id: 3,
                                scene: Some(scene.clone()),
                                enter_id: req.enter_id,
                                ..Default::default()
                            }
                            .into()
                        }
                        MessageType::TownInternalTownUpdateAppearanceReq(req) => {
                            assert!(lose_enter_response);
                            assert_eq!((req.session_id, req.player_id), (7, 100));
                            let update = req.appearance.unwrap();
                            assert_eq!((update.pet_id, update.current_weapon_id), (42, Some(3001)));
                            assert!(shared.domain.town.session_in_town(7));
                            appearance_updates += 1;
                            continue;
                        }
                        _ => panic!("unexpected Town message"),
                    };
                    (inner.serial, response, true)
                }
                MessageType::GatewayInternalBindServiceReq(req) => {
                    if standing && (lose_enter_response || binds.contains_key(&req.session_id)) {
                        assert!(valid_retry, "invalid evidence must not reach Gateway bind");
                    }
                    let attempts = binds.entry(req.session_id).or_insert(0);
                    *attempts += 1;
                    if restart_town && req.session_id == 8 && !restarted {
                        assert!(shared.domain.town.session_in_town(7));
                        assert!(!shared.domain.town.session_in_town(8));
                        assert_ne!(
                            shared.domain.party.party_dungeon_member_status(71, 7),
                            PartyDungeonMemberStatus::Returned
                        );
                        shared.on_server_offline(SERVICE_ID_TOWN, 3);
                        shared.on_server_online(SERVICE_ID_TOWN, 3);
                        assert!(!shared.domain.town.session_in_town(7));
                        entered.clear();
                        actual_accepted.clear();
                        latest = [(7, 4), (8, 4)].into_iter().collect();
                        restarted = true;
                    }
                    (
                        frame.serial,
                        protocol::gateway_internal::BindServiceResp {
                            session_id: req.session_id,
                            service_id: SERVICE_ID_TOWN,
                            instance_id: 3,
                            code: if !restart_town && req.session_id == 7 && *attempts == 1 {
                                503
                            } else {
                                0
                            },
                            message: String::new(),
                        }
                        .into(),
                        false,
                    )
                }
                MessageType::GamePartyDungeonReturnPush(push) => {
                    assert_eq!(confirmed, expected_sessions);
                    assert_eq!(push.players.len(), 1);
                    assert_eq!(
                        push.players[0].player_id,
                        if !standing && frame.session_id == 7 { 200 } else { 100 }
                    );
                    assert_eq!(push.enter_id, actual_accepted[&frame.session_id]);
                    assert_eq!(push.enter_id, if restart_town { 5 } else { 3 });
                    if restart_town {
                        assert!(lost_final);
                    }
                    assert!(pushes.insert(frame.session_id));
                    continue;
                }
                MessageType::GameTownServerOfflinePush(_) if restart_town => continue,
                MessageType::GamePartyStatePush(_) => continue,
                _ => panic!("unexpected message"),
            };
            let (msg_id, payload) = encode_message(&response).unwrap();
            let response = if forwarded {
                let forward: MessageType = protocol::gateway_internal::ForwardToServerReq {
                    target_service_id: SERVICE_ID_GAME,
                    target_instance_id: 1,
                    source_service_id: SERVICE_ID_TOWN,
                    source_instance_id: 3,
                    payload: encode_frame(
                        BACKEND_CMD_BUSINESS,
                        msg_id as u16,
                        -serial,
                        0,
                        &payload,
                    )
                    .unwrap()
                    .to_vec(),
                }
                .into();
                let (id, payload) = encode_message(&forward).unwrap();
                BackendFrame {
                    cmd: BACKEND_CMD_CONTROL,
                    msg_id: id as u16,
                    serial: 0,
                    session_id: 0,
                    payload: payload.into(),
                }
            } else {
                BackendFrame {
                    cmd: BACKEND_CMD_CONTROL,
                    msg_id: msg_id as u16,
                    serial: -serial,
                    session_id: 0,
                    payload: payload.into(),
                }
            };
            shared.session.handle_control_frame(response);
        }
    })
    .await
    .unwrap();
    assert_eq!(entered.len(), expected_sessions.len());
    assert_eq!(binds.get(&7), Some(&2));
    if !standing {
        assert_eq!(binds[&8], if restart_town { 2 } else { 1 });
        assert_eq!(shared.domain.town.town_instance_for_session(8), Some(3));
    } else {
        let selection = shared.account.ready_selection_ref_for_session(7).unwrap();
        let epoch = shared.domain.town.town_service_epoch();
        let state = shared.domain.town.town_sessions.lock().unwrap()[&7];
        let binding = state.standing(selection, epoch).unwrap();
        assert_eq!((binding.scene_id.get(), binding.accepted_enter_id.get()), (777, 3));
    }
    assert_eq!(appearance_updates, if lose_enter_response && !standing { 1 } else { 0 });
    assert_eq!(shared.domain.town.town_instance_for_session(7), Some(3));
    let party = shared.domain.party.party_for_player(100).unwrap();
    assert_eq!(party.members.len(), expected_sessions.len());
    assert!(!party.in_dungeon());
    assert_eq!(pushes.len(), expected_sessions.len());
}

#[tokio::test]
async fn party_return_retries_binding_without_reentering_and_retains_party() {
    exercise_monotonic_party_return(false, false, false).await;
}

#[tokio::test]
async fn party_return_recovers_lost_accepted_enter_response_with_same_id() {
    exercise_monotonic_party_return(true, false, false).await;
}

#[tokio::test]
async fn party_return_rebinds_after_town_restart_and_retries_lost_final_snapshot() {
    exercise_monotonic_party_return(false, true, false).await;
}

#[tokio::test]
async fn solo_standing_return_pins_new_scene_through_gateway_retry() {
    exercise_monotonic_party_return(false, false, true).await;
}

#[tokio::test]
async fn solo_standing_return_recovers_lost_ack_with_verified_accepted_entry() {
    exercise_monotonic_party_return(true, false, true).await;
}
