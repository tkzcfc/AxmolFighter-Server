use super::*;

#[tokio::test]
async fn party_dungeon_result_requires_exact_metadata_and_has_one_claim() {
    let shared = test_shared();
    register_duel(&shared);
    add_two_player_party(&shared);
    let party = shared.domain.party.party_for_player(100).unwrap();
    let party = shared.set_party_dungeon(party.party_id, 100, true).unwrap();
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
            reservation_id: party.reservation_id.unwrap(),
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
                    standing_return: None,
                    scene: protocol::types::SceneInfo::default(),
                    movement: protocol::types::TownMovement::default(),
                },
                PartyDungeonMemberReturn {
                    player_id: 200,
                    session_id: 8,
                    town_instance_id: 3,
                    enter_id: 1,
                    return_enter_id: 2,
                    standing_return: None,
                    scene: protocol::types::SceneInfo::default(),
                    movement: protocol::types::TownMovement::default(),
                },
            ],
        },
    );
    let mut result = result(5, &[200, 100]);
    let source = ServerSource::new(SERVICE_ID_BATTLE, 1);
    result.mode = protocol::battle_internal::BattleMode::PartyDungeon as i32;
    result.pve_result = protocol::battle_internal::PveResult::Victory as i32;
    result.copy_id = 17;
    result.party_dungeon_id = 99;
    for ids in [vec![0], vec![-1], vec![300], vec![100, 100]] {
        result.withdrawn_player_ids = ids;
        shared.handle_battle_result(source, result.clone()).await;
        assert!(shared.accept_battle_result(source, &result).is_err());
        assert_eq!(shared.domain.party.party_recovery_count(), 0);
    }
    result.withdrawn_player_ids = vec![200, 100];
    assert!(shared.accept_battle_result(source, &result).is_ok());
    result.withdrawn_player_ids.clear();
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

#[tokio::test]
async fn duel_rejects_party_withdrawals_without_claiming_the_result() {
    let shared = test_shared();
    register_duel(&shared);
    let source = ServerSource::new(SERVICE_ID_BATTLE, 1);
    let mut duel = result(5, &[100, 200]);
    duel.withdrawn_player_ids = vec![100];
    shared.handle_battle_result(source, duel.clone()).await;
    duel.withdrawn_player_ids.clear();
    assert!(shared.accept_battle_result(source, &duel).is_ok());
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DispatchCase {
    Victory,
    WithdrawalAfterRoomGone,
    Failure,
    BattleOffline,
    CaptainOffline,
    CaptainReselected,
    AllOffline,
}

async fn exercise_party_return_dispatch(case: DispatchCase) {
    use DispatchCase::*;
    use backend_framework::codec::{BackendFrame, encode_frame, try_extract_frame};
    use backend_framework::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};
    use bytes::BytesMut;
    use protocol::battle_internal::PveResult;
    use protocol::message_map::{decode_message, encode_message};

    fn push_result(session: &BackendSession, req: BattleResultReq) {
        let (id, payload) =
            encode_message(&MessageType::BattleInternalBattleResultReq(req)).unwrap();
        assert_eq!(id, 60002);
        let forward: MessageType = protocol::gateway_internal::ForwardToServerReq {
            target_service_id: SERVICE_ID_GAME,
            target_instance_id: 1,
            source_service_id: SERVICE_ID_BATTLE,
            source_instance_id: 4,
            payload: encode_frame(BACKEND_CMD_BUSINESS, id as u16, 0, 0, &payload)
                .unwrap()
                .to_vec(),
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
    let party = shared.set_party_dungeon(party.party_id, 100, true).unwrap();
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
            shared.account.seed_selection_for_test(
                player_id,
                session_id,
                crate::account::SelectedCharacter::for_test(protocol::types::CharacterInfo {
                    active_pet_id: Some(0),
                    current_weapon_id: Some(0),
                    character_id: player_id + 1000,
                    class_id: 1,
                    profession_id: 1,
                    ..Default::default()
                }),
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
                standing_return: None,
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
            reservation_id: party.reservation_id.unwrap(),
            battle_id: 71,
            battle_instance_id: 4,
            copy_id: 17,
            room_id: 20017,
            party_dungeon_id: 902,
            members,
        })
        .unwrap();
    let expected = match case {
        Victory | Failure | BattleOffline | WithdrawalAfterRoomGone => vec![7, 8],
        CaptainOffline | CaptainReselected | AllOffline => {
            let character = shared.account.character_for_session(7).unwrap();
            shared.on_session_offline(7);
            shared.clear_session_runtime_state(7);
            let retained = shared.domain.party.party_for_player(100).unwrap();
            assert_eq!(retained.leader_player_id, 200);
            assert!(!retained.members[0].online);
            assert!(retained.in_dungeon());
            if case == CaptainReselected {
                shared
                    .account
                    .account_sessions
                    .lock()
                    .unwrap()
                    .insert(100, 9);
                let restored = shared
                    .confirm_party_member_session(100, 9, character.character.character_id)
                    .unwrap()
                    .unwrap();
                assert!(restored.members[0].online);
                assert_eq!(restored.leader_player_id, 200);
                shared
                    .account
                    .seed_selection_for_test(100, 9, (*character).clone());
            }
            if case == AllOffline {
                shared.on_session_offline(8);
                shared.clear_session_runtime_state(8);
                assert!(shared.domain.party.inspect_party(party.party_id).is_none());
                vec![]
            } else {
                vec![8]
            }
        }
    };
    // BattleRoom uses Abort for an authoritative Failure, not PveResult::Aborted.
    let won = case != Failure;
    let mut result = BattleResultReq {
        battle_id: 71,
        withdrawn_player_ids: vec![],
        winner_camp: 0,
        reason: if won { 0 } else { 4 },
        end_frame: 300,
        mode: protocol::battle_internal::BattleMode::PartyDungeon as i32,
        copy_id: 17,
        party_dungeon_id: 902,
        pve_result: if won {
            PveResult::Victory
        } else {
            PveResult::Failure
        } as i32,
        players: [100, 200]
            .into_iter()
            .enumerate()
            .map(|(slot, player_id)| protocol::types::BattlePlayerResult {
                player_id,
                slot: slot as i32,
                camp: 2,
                win: won,
            })
            .collect(),
    };
    let source = ServerSource::new(SERVICE_ID_BATTLE, 4);
    if case == WithdrawalAfterRoomGone {
        // The handler returned 202 and released its guard. Only the result
        // can now supply evidence for the captain's original request.
        shared
            .domain
            .party
            .party_dungeon_member_status
            .lock()
            .unwrap()
            .insert(
                (71, 7),
                PartyDungeonMemberStatus::Removing(
                    protocol::types::PartyDepartureIntent::WithdrawDungeon,
                ),
            );
        result.withdrawn_player_ids = vec![100, 200];
    }
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    shared.session.set_delegate(shared.clone());
    let shutdown = tokio_util::sync::CancellationToken::new();
    let dispatcher = shared.session.start_server_dispatcher(shutdown.clone());
    let snapshot = GameShared::observe_next_recovery_snapshot();
    if case == BattleOffline {
        shared.handle_battle_server_offline(4);
        // Repeated offline notices must share the original recovery task.
        shared.handle_battle_server_offline(4);
    } else {
        if case == Failure || expected.len() < 2 {
            let mut invalid = result.clone();
            if case == Failure {
                invalid.party_dungeon_id += 1;
            } else {
                invalid.players.remove(0);
            }
            shared.handle_battle_result(source, invalid).await;
            assert!(shared.accept_battle_result(source, &result).is_ok());
            assert_eq!(shared.domain.party.party_recovery_count(), 0);
            assert!(receiver.is_empty());
        }
        push_result(&shared.session, result.clone());
    }
    let observed = tokio::time::timeout(Duration::from_secs(1), snapshot)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed, (71, 902, expected.clone()));
    if case != BattleOffline {
        assert!(shared.accept_battle_result(source, &result).is_err());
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
    let retry_unbind = matches!(case, Victory | BattleOffline);
    let retry_town = retry_unbind || case == Failure;
    let expected_sessions: HashSet<_> = expected.iter().copied().collect();
    let mut second_result_accepted = false;
    let mut town_failed = false;
    let mut town_binds = HashSet::new();
    let mut town_latest: HashMap<u32, u64> = [(7, 2), (8, 2)].into_iter().collect();
    let mut town_accepted = HashMap::new();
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
            assert!(case != AllOffline, "no recipients remain for this run");
            let (serial, response, forwarded): (_, MessageType, _) = match message {
                MessageType::GatewayInternalUnbindServiceReq(req) => {
                    assert_eq!(req.service_id, SERVICE_ID_BATTLE);
                    assert!(shared.domain.battle.session_in_battle(req.session_id));
                    assert!(expected_sessions.contains(&req.session_id));
                    assert!(shared.domain.battle.active_battle_for_player(200).is_some());
                    assert!(
                        shared
                            .domain
                            .party
                            .inspect_party(party.party_id)
                            .unwrap()
                            .in_dungeon()
                    );
                    assert!(
                        shared
                            .account
                            .try_begin_transition(&[req.session_id])
                            .is_none()
                    );
                    if unbinds.is_empty() {
                        if retry_unbind {
                            shared.handle_battle_server_offline(4);
                        }
                        for &sid in &expected {
                            assert!(shared.domain.battle.session_in_battle(sid));
                        }
                        assert!(shared.domain.party.party_dungeon(71).is_some());
                        shared.handle_battle_result(source, result.clone()).await;
                        assert_eq!(shared.domain.party.party_recovery_count(), 1);
                    }
                    let attempts = unbinds.entry(req.session_id).or_insert(0);
                    *attempts += 1;
                    (
                        frame.serial,
                        protocol::gateway_internal::UnbindServiceResp {
                            session_id: req.session_id,
                            service_id: if retry_unbind && *attempts == 1 {
                                SERVICE_ID_TOWN
                            } else {
                                SERVICE_ID_BATTLE
                            },
                            code: if retry_unbind && *attempts == 2 {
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
                MessageType::GatewayInternalForwardToServerReq(forward) => {
                    assert_eq!(
                        (forward.target_service_id, forward.target_instance_id),
                        (SERVICE_ID_TOWN, 3)
                    );
                    assert_eq!(unbinds.len(), expected.len());
                    for &sid in &expected {
                        assert_eq!(unbinds[&sid], if retry_unbind { 3 } else { 1 });
                    }
                    let inner = try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
                        .unwrap()
                        .unwrap();
                    let response = match decode_message(inner.msg_id as u32, &inner.payload)
                        .unwrap()
                    {
                        MessageType::TownInternalTownScenePlayersReq(req) => {
                            assert!(expected_sessions.contains(&req.session_id));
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
                            assert!(expected_sessions.contains(&req.session_id));
                            let latest = town_latest.entry(req.session_id).or_insert(0);
                            assert!(req.enter_id > *latest, "Town must reject stale return IDs");
                            *latest = req.enter_id;
                            if retry_town && !town_failed {
                                town_failed = true;
                                assert!(
                                    shared
                                        .domain
                                        .party
                                        .inspect_party(party.party_id)
                                        .unwrap()
                                        .in_dungeon()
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
                                protocol::town_internal::TownEnterSceneResp {
                                    code: 503,
                                    enter_id: req.enter_id,
                                    ..Default::default()
                                }
                                .into()
                            } else {
                                assert!(entered.insert(req.session_id));
                                town_accepted.insert(req.session_id, req.enter_id);
                                protocol::town_internal::TownEnterSceneResp {
                                    code: 0,
                                    scene: Some(scene.clone()),
                                    town_instance_id: 3,
                                    enter_id: req.enter_id,
                                    ..Default::default()
                                }
                                .into()
                            }
                        }
                        _ => panic!("unexpected Town RPC"),
                    };
                    (inner.serial, response, true)
                }
                MessageType::GatewayInternalBindServiceReq(req) => {
                    assert_eq!(req.service_id, SERVICE_ID_TOWN);
                    assert!(entered.contains(&req.session_id));
                    assert!(town_binds.insert(req.session_id));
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
                    if case == WithdrawalAfterRoomGone && frame.session_id == 7 {
                        assert!(push.members.is_empty());
                        assert!(!push.in_dungeon);
                    } else if !push.in_dungeon {
                        assert_eq!(town_binds, expected_sessions);
                    }
                    continue;
                }
                MessageType::GameBattleServerOfflinePush(_) if retry_unbind => continue,
                MessageType::GamePartyDungeonReturnPush(push) => {
                    assert_eq!(frame.msg_id, 1424);
                    assert_eq!(
                        (push.battle_id, push.copy_id, push.party_dungeon_id),
                        (71, 17, 902)
                    );
                    assert_eq!(push.scene.as_ref(), Some(&scene));
                    assert_eq!(town_binds, expected_sessions);
                    assert_eq!(push.enter_id, town_accepted[&frame.session_id]);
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
    assert_eq!(second_result_accepted, retry_town);
    if retry_town {
        assert_eq!(town_accepted[&7], 4);
        assert_eq!(town_accepted[&8], 3);
    }
    assert_eq!(pushes, expected_sessions);
    assert_eq!(entered, expected_sessions);
    assert_eq!(town_binds, expected_sessions);
    assert!(shared.domain.party.party_dungeon(71).is_none());
    assert!(
        shared
            .domain
            .battle
            .active_battles
            .lock()
            .unwrap()
            .is_empty()
    );
    shared.handle_battle_result(source, result).await;
    assert_eq!(shared.domain.party.party_recovery_count(), 0);
    assert!(receiver.is_empty());
    for player_id in [100, 200] {
        assert!(
            shared
                .domain
                .battle
                .active_battle_for_player(player_id)
                .is_none()
        );
    }
    for sid in [7, 8, 9] {
        assert!(!shared.domain.battle.session_in_battle(sid));
        assert_eq!(
            shared.domain.town.session_in_town(sid),
            expected_sessions.contains(&sid)
        );
    }
    let retained = shared.domain.party.inspect_party(party.party_id);
    if case == AllOffline {
        assert!(retained.is_none());
    } else if case == WithdrawalAfterRoomGone {
        let remaining = retained.unwrap();
        assert_eq!(remaining.members.len(), 1);
        assert_eq!(remaining.leader_player_id, 200);
        assert_eq!(remaining.members[0].player_id, 200);
        assert!(!remaining.in_dungeon());
        assert!(shared.domain.party.party_for_player(100).is_none());
    } else {
        let retained = retained.unwrap();
        assert!(!retained.in_dungeon());
        assert_eq!(retained.members.len(), 2);
        assert_eq!(retained.members[0].player_id, 100);
        assert_eq!(retained.members[0].online, case != CaptainOffline);
        assert_eq!(retained.members[1].player_id, 200);
        assert!(retained.members[1].online);
        assert_eq!(
            retained.leader_player_id,
            if expected.len() == 1 { 200 } else { 100 }
        );
    }
    if case == CaptainReselected {
        assert_eq!(shared.account.session_for_player(100), Some(9));
        assert_eq!(
            shared
                .account
                .character_for_session(9)
                .unwrap()
                .character
                .character_id,
            1100
        );
    }
}

#[tokio::test]
async fn late_result_confirms_pending_withdrawal_but_not_an_unrequested_seat() {
    exercise_party_return_dispatch(DispatchCase::WithdrawalAfterRoomGone).await;
}

#[tokio::test]
async fn party_result_retries_without_blocking_other_results() {
    exercise_party_return_dispatch(DispatchCase::Victory).await;
}

#[tokio::test]
async fn party_battle_offline_restores_members_before_releasing_flag() {
    exercise_party_return_dispatch(DispatchCase::BattleOffline).await;
}

#[tokio::test]
async fn party_failure_claims_once_and_retries_town_without_repeating_unbind() {
    exercise_party_return_dispatch(DispatchCase::Failure).await;
}

#[tokio::test]
async fn party_victory_requires_offline_captain_in_result_but_returns_only_teammate() {
    exercise_party_return_dispatch(DispatchCase::CaptainOffline).await;
}

#[tokio::test]
async fn party_victory_skips_reselected_captains_new_session() {
    exercise_party_return_dispatch(DispatchCase::CaptainReselected).await;
}

#[tokio::test]
async fn party_victory_after_all_disconnect_cleans_run_without_returning_anyone() {
    exercise_party_return_dispatch(DispatchCase::AllOffline).await;
}

#[tokio::test]
async fn party_dungeon_result_claims_once_and_retains_party_after_return() {
    let shared = test_shared();
    add_two_player_party(&shared);
    let party = shared.domain.party.party_for_player(100).unwrap();
    let party = shared.set_party_dungeon(party.party_id, 100, true).unwrap();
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
                    scene: protocol::types::SceneInfo::default(),
                    movement: protocol::types::TownMovement::default(),
                },
                PartyDungeonMemberReturn {
                    player_id: 200,
                    session_id: 8,
                    town_instance_id: 3,
                    enter_id: 1,
                    return_enter_id: 2,
                    standing_return: None,
                    scene: protocol::types::SceneInfo::default(),
                    movement: protocol::types::TownMovement::default(),
                },
            ],
        })
        .unwrap();
    let mut result = result(71, &[100, 200]);
    // No pending request: evidence alone cannot authorize a membership change.
    result.withdrawn_player_ids = vec![100];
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
    assert!(!retained.in_dungeon());
}
