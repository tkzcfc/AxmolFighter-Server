use super::*;

#[tokio::test]
async fn party_dungeon_result_requires_exact_metadata_and_has_one_claim() {
    let shared = test_shared();
    register_duel(&shared);
    shared.domain.battle.active_battles.lock().unwrap().insert(
        5,
        BattleRecord {
            battle_instance_id: 1,
            player_ids: vec![100, 200],
        },
    );
    shared.domain.party.party_dungeons.lock().unwrap().insert(
        5,
        PartyDungeonRecord {
            party_id: 9,
            battle_id: 5,
            battle_instance_id: 1,
            copy_id: 17,
            room_id: 20017,
            party_dungeon_id: 99,
            members: vec![
                PartyDungeonMemberReturn {
                    player_id: 100,
                    session_id: 7,
                    town_instance_id: 3,
                    enter_id: 1,
                    return_enter_id: 2,
                    scene: protocol::types::SceneInfo::default(),
                    movement: protocol::types::TownMovement::default(),
                },
                PartyDungeonMemberReturn {
                    player_id: 200,
                    session_id: 8,
                    town_instance_id: 3,
                    enter_id: 1,
                    return_enter_id: 2,
                    scene: protocol::types::SceneInfo::default(),
                    movement: protocol::types::TownMovement::default(),
                },
            ],
        },
    );
    let mut result = result(5, &[200, 100]);
    result.mode = protocol::battle_internal::BattleMode::PartyDungeon as i32;
    result.pve_result = protocol::battle_internal::PveResult::Victory as i32;
    result.copy_id = 17;
    result.party_dungeon_id = 99;
    assert!(
        shared
            .accept_battle_result(ServerSource::new(SERVICE_ID_BATTLE, 1), &result)
            .is_ok()
    );
    result.copy_id = 18;
    assert!(
        shared
            .accept_battle_result(ServerSource::new(SERVICE_ID_BATTLE, 1), &result)
            .is_err()
    );
    assert_eq!(
        shared
            .domain
            .party
            .take_party_dungeon(5)
            .unwrap()
            .party_dungeon_id,
        99
    );
    assert!(shared.domain.party.take_party_dungeon(5).is_none());
}

async fn exercise_party_return_dispatch(offline: bool) {
    use backend_framework::codec::{BackendFrame, encode_frame, try_extract_frame};
    use backend_framework::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};
    use bytes::BytesMut;
    use protocol::message_map::{decode_message, encode_message};

    fn push_result(session: &BackendSession, req: BattleResultReq) {
        let (id, payload) =
            encode_message(&MessageType::BattleInternalBattleResultReq(req)).unwrap();
        let forward: MessageType = protocol::gateway_internal::ForwardToServerReq {
            target_service_id: SERVICE_ID_GAME,
            target_instance_id: 1,
            source_service_id: SERVICE_ID_BATTLE,
            source_instance_id: 4,
            payload: encode_frame(BACKEND_CMD_BUSINESS, id as u16, 0, 0, &payload).to_vec(),
        }
        .into();
        let (id, payload) = encode_message(&forward).unwrap();
        session.handle_control_frame(BackendFrame {
            cmd: BACKEND_CMD_CONTROL,
            msg_id: id as u16,
            serial: 0,
            session_id: 0,
            payload: payload.into(),
        });
    }

    let shared = test_shared();
    add_two_player_party(&shared);
    let party = shared.domain.party.party_for_player(100).unwrap();
    shared.set_party_dungeon(party.party_id, 100, true).unwrap();
    let scene = protocol::types::SceneInfo {
        map_id: 1001,
        ..Default::default()
    };
    let members: Vec<_> = [(100, 7), (200, 8)]
        .into_iter()
        .map(|(player_id, session_id)| {
            shared
                .account
                .account_sessions
                .lock()
                .unwrap()
                .insert(player_id, session_id);
            shared.account.set_selected_character_for_session(
                session_id,
                protocol::types::CharacterInfo {
                    class_id: 1,
                    profession_id: 1,
                    ..Default::default()
                },
            );
            shared.domain.battle.bind_battle_session(session_id, 71, 4);
            shared
                .domain
                .battle
                .bind_player_battle(player_id, battle(71, 4, player_id + 1000));
            PartyDungeonMemberReturn {
                player_id,
                session_id,
                town_instance_id: 3,
                enter_id: 2,
                return_enter_id: 3,
                scene: scene.clone(),
                movement: Default::default(),
            }
        })
        .collect();
    shared.domain.battle.register_battle(
        71,
        BattleRecord {
            battle_instance_id: 4,
            player_ids: vec![100, 200],
        },
    );
    shared
        .domain
        .party
        .register_party_dungeon(PartyDungeonRecord {
            party_id: party.party_id,
            battle_id: 71,
            battle_instance_id: 4,
            copy_id: 17,
            room_id: 20017,
            party_dungeon_id: 902,
            members,
        })
        .unwrap();
    let mut result = result(71, &[100, 200]);
    result.mode = protocol::battle_internal::BattleMode::PartyDungeon as i32;
    result.pve_result = protocol::battle_internal::PveResult::Victory as i32;
    result.copy_id = 17;
    result.party_dungeon_id = 902;
    let duplicate = result.clone();
    let source = ServerSource::new(SERVICE_ID_BATTLE, 4);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    shared.session.set_delegate(shared.clone());
    let shutdown = tokio_util::sync::CancellationToken::new();
    let dispatcher = shared.session.start_server_dispatcher(shutdown.clone());
    if offline {
        shared.handle_battle_server_offline(4);
        // Repeated offline notices must share the original recovery task.
        shared.handle_battle_server_offline(4);
    } else {
        push_result(&shared.session, result);
    }
    let running = shared.clone();
    let mut task = tokio::spawn(async move {
        while running.domain.party.party_dungeon(71).is_some() {
            tokio::task::yield_now().await;
        }
    });
    let mut unbinds = HashMap::new();
    let mut entered = HashSet::new();
    let mut pushes = HashSet::new();
    let mut replayed = false;
    let mut second_result_accepted = false;
    let mut town_failed = false;
    let mut town_binds = HashSet::new();
    let mut town_latest: HashMap<u32, u64> = [(7, 2), (8, 2)].into_iter().collect();
    let mut town_accepted: HashMap<u32, u64> = [(7, 2), (8, 2)].into_iter().collect();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let data = tokio::select! {
                biased;
                data = receiver.recv() => data.unwrap(),
                result = &mut task => { result.unwrap(); break; }
            };
            let frame = try_extract_frame(&mut BytesMut::from(data.as_ref()))
                .unwrap()
                .unwrap();
            let message = decode_message(frame.msg_id as u32, &frame.payload).unwrap();
            let (serial, response, forwarded): (_, MessageType, _) = match message {
                MessageType::GatewayInternalUnbindServiceReq(req) => {
                    assert_eq!(req.service_id, SERVICE_ID_BATTLE);
                    assert!(shared.domain.battle.session_in_battle(req.session_id));
                    assert!(shared.domain.battle.active_battle_for_player(100).is_some());
                    assert!(
                        shared
                            .domain
                            .party
                            .inspect_party(party.party_id)
                            .unwrap()
                            .in_dungeon
                    );
                    assert!(shared.account.try_begin_transition(&[7, 8]).is_none());
                    if !replayed {
                        shared.handle_battle_server_offline(4);
                        assert!(shared.domain.battle.session_in_battle(7));
                        assert!(shared.domain.battle.session_in_battle(8));
                        assert!(shared.domain.party.party_dungeon(71).is_some());
                        shared.handle_battle_result(source, duplicate.clone()).await;
                        assert_eq!(shared.domain.party.party_recovery_count(), 1);
                        replayed = true;
                    }
                    let attempts = unbinds.entry(req.session_id).or_insert(0);
                    *attempts += 1;
                    (
                        frame.serial,
                        protocol::gateway_internal::UnbindServiceResp {
                            session_id: req.session_id,
                            service_id: if *attempts == 1 {
                                SERVICE_ID_TOWN
                            } else {
                                SERVICE_ID_BATTLE
                            },
                            code: if *attempts == 2 { 503 } else { 0 },
                            message: String::new(),
                        }
                        .into(),
                        false,
                    )
                }
                MessageType::GatewayInternalForwardToServerReq(forward) => {
                    assert_eq!(
                        (forward.target_service_id, forward.target_instance_id),
                        (SERVICE_ID_TOWN, 3)
                    );
                    assert_eq!(unbinds.len(), 2);
                    assert!(unbinds.values().all(|attempts| *attempts == 3));
                    let inner = try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
                        .unwrap()
                        .unwrap();
                    let response = match decode_message(inner.msg_id as u32, &inner.payload)
                        .unwrap()
                    {
                        MessageType::TownInternalTownScenePlayersReq(req) => {
                            let present = entered.contains(&req.session_id);
                            protocol::town_internal::TownScenePlayersResp {
                                code: 0,
                                scene: Some(scene.clone()),
                                player_ids: vec![req.player_id],
                                enter_ids: vec![*town_latest.get(&req.session_id).unwrap()],
                                accepted_enter_ids: vec![if present {
                                    *town_accepted.get(&req.session_id).unwrap()
                                } else {
                                    0
                                }],
                                ..Default::default()
                            }
                            .into()
                        }
                        MessageType::TownInternalTownEnterSceneReq(req) => {
                            let latest = town_latest.entry(req.session_id).or_insert(0);
                            assert!(req.enter_id > *latest, "Town must reject stale return IDs");
                            *latest = req.enter_id;
                            town_accepted.insert(req.session_id, req.enter_id);
                            if !town_failed {
                                town_failed = true;
                                assert!(
                                    shared
                                        .domain
                                        .party
                                        .inspect_party(party.party_id)
                                        .unwrap()
                                        .in_dungeon
                                );
                                assert!(shared.account.try_begin_transition(&[7, 8]).is_none());
                                shared.domain.battle.register_battle(
                                    72,
                                    BattleRecord {
                                        battle_instance_id: 4,
                                        player_ids: vec![300, 400],
                                    },
                                );
                                push_result(&shared.session, super::result(72, &[300, 400]));
                                // The first return RPC is deliberately unanswered here.
                                // Only the sole server dispatcher can claim this second result.
                                tokio::time::timeout(Duration::from_millis(250), async {
                                    while shared
                                        .domain
                                        .battle
                                        .active_battles
                                        .lock()
                                        .unwrap()
                                        .contains_key(&72)
                                    {
                                        tokio::task::yield_now().await;
                                    }
                                })
                                .await
                                .expect("Town recovery must not block other battle results");
                                second_result_accepted = true;
                                let response: MessageType =
                                    protocol::town_internal::TownEnterSceneResp {
                                        code: 503,
                                        enter_id: req.enter_id,
                                        ..Default::default()
                                    }
                                    .into();
                                let (id, payload) = encode_message(&response).unwrap();
                                let forward: MessageType =
                                    protocol::gateway_internal::ForwardToServerReq {
                                        target_service_id: SERVICE_ID_GAME,
                                        target_instance_id: 1,
                                        source_service_id: SERVICE_ID_TOWN,
                                        source_instance_id: 3,
                                        payload: encode_frame(
                                            BACKEND_CMD_BUSINESS,
                                            id as u16,
                                            -inner.serial,
                                            0,
                                            &payload,
                                        )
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
                                continue;
                            }
                            assert!(entered.insert(req.session_id));
                            protocol::town_internal::TownEnterSceneResp {
                                code: 0,
                                scene: Some(scene.clone()),
                                town_instance_id: 3,
                                enter_id: req.enter_id,
                                ..Default::default()
                            }
                            .into()
                        }
                        _ => panic!("unexpected Town RPC"),
                    };
                    (inner.serial, response, true)
                }
                MessageType::GatewayInternalBindServiceReq(req) => {
                    assert_eq!(req.service_id, SERVICE_ID_TOWN);
                    town_binds.insert(req.session_id);
                    (
                        frame.serial,
                        protocol::gateway_internal::BindServiceResp {
                            session_id: req.session_id,
                            service_id: SERVICE_ID_TOWN,
                            instance_id: 3,
                            code: 0,
                            message: String::new(),
                        }
                        .into(),
                        false,
                    )
                }
                MessageType::GamePartyStatePush(push) => {
                    if !push.in_dungeon {
                        assert_eq!(town_binds.len(), 2);
                    }
                    continue;
                }
                MessageType::GameBattleServerOfflinePush(_) => continue,
                MessageType::GamePartyDungeonReturnPush(_) => {
                    let push = match decode_message(frame.msg_id as u32, &frame.payload).unwrap() {
                        MessageType::GamePartyDungeonReturnPush(push) => push,
                        _ => unreachable!(),
                    };
                    assert_eq!(
                        push.enter_id,
                        *town_accepted.get(&frame.session_id).unwrap()
                    );
                    assert!(pushes.insert(frame.session_id));
                    continue;
                }
                _ => panic!("unexpected result recovery message"),
            };
            let (id, payload) = encode_message(&response).unwrap();
            let response = if forwarded {
                let forward: MessageType = protocol::gateway_internal::ForwardToServerReq {
                    target_service_id: SERVICE_ID_GAME,
                    target_instance_id: 1,
                    source_service_id: SERVICE_ID_TOWN,
                    source_instance_id: 3,
                    payload: encode_frame(BACKEND_CMD_BUSINESS, id as u16, -serial, 0, &payload)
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
                    msg_id: id as u16,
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
    shutdown.cancel();
    dispatcher.await.unwrap();
    assert!(second_result_accepted);
    assert!(shared.domain.party.party_recovery_count() == 0);
    assert_eq!(pushes.len(), 2);
    assert_eq!(entered.len(), 2);
    assert!(shared.domain.battle.active_battle_for_player(100).is_none());
    assert!(
        !shared
            .domain
            .party
            .inspect_party(party.party_id)
            .unwrap()
            .in_dungeon
    );
    assert_eq!(
        shared
            .domain
            .party
            .inspect_party(party.party_id)
            .unwrap()
            .members
            .len(),
        2
    );
}

#[tokio::test]
async fn party_result_retries_without_blocking_other_results() {
    exercise_party_return_dispatch(false).await;
}

#[tokio::test]
async fn party_battle_offline_restores_members_before_releasing_flag() {
    exercise_party_return_dispatch(true).await;
}

#[tokio::test]
async fn party_dungeon_result_claims_once_and_retains_party_after_return() {
    let shared = test_shared();
    add_two_player_party(&shared);
    let party = shared.domain.party.party_for_player(100).unwrap();
    shared.set_party_dungeon(party.party_id, 100, true).unwrap();
    shared.domain.battle.register_battle(
        71,
        BattleRecord {
            battle_instance_id: 4,
            player_ids: vec![100, 200],
        },
    );
    shared
        .domain
        .party
        .register_party_dungeon(PartyDungeonRecord {
            party_id: party.party_id,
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
                    scene: protocol::types::SceneInfo::default(),
                    movement: protocol::types::TownMovement::default(),
                },
                PartyDungeonMemberReturn {
                    player_id: 200,
                    session_id: 8,
                    town_instance_id: 3,
                    enter_id: 1,
                    return_enter_id: 2,
                    scene: protocol::types::SceneInfo::default(),
                    movement: protocol::types::TownMovement::default(),
                },
            ],
        })
        .unwrap();
    let mut result = result(71, &[100, 200]);
    result.mode = protocol::battle_internal::BattleMode::PartyDungeon as i32;
    result.copy_id = 17;
    result.party_dungeon_id = 902;
    result.pve_result = protocol::battle_internal::PveResult::Victory as i32;

    let source = ServerSource::new(SERVICE_ID_BATTLE, 4);
    shared.handle_battle_result(source, result.clone()).await;
    shared.handle_battle_result(source, result).await;

    tokio::time::timeout(Duration::from_secs(1), async {
        while shared.domain.party.party_dungeon(71).is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    assert!(
        shared
            .domain
            .battle
            .active_battles
            .lock()
            .unwrap()
            .is_empty()
    );
    assert!(shared.domain.party.party_dungeon(71).is_none());
    let retained = shared.domain.party.party_for_player(100).unwrap();
    assert_eq!(retained.members.len(), 2);
    assert!(!retained.in_dungeon);
}
