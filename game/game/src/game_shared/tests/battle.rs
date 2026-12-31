use super::*;

#[tokio::test]
async fn player_battle_survives_session_disconnect() {
    let shared = test_shared();
    shared
        .domain
        .battle
        .bind_player_battle(100, battle(5, 1, 11));
    shared.domain.battle.bind_battle_session(7, 5, 1);

    // 客户端关闭：session 运行时状态被清理，但战斗记录必须保留以便重连。
    shared.clear_session_runtime_state(7);

    assert!(!shared.domain.battle.session_in_battle(7));
    assert_eq!(
        shared.domain.battle.active_battle_for_player(100),
        Some(battle(5, 1, 11))
    );
}

#[tokio::test]
async fn battle_result_clears_player_records_even_when_offline() {
    let shared = test_shared();
    shared
        .domain
        .battle
        .bind_player_battle(100, battle(5, 1, 11));
    shared
        .domain
        .battle
        .bind_player_battle(200, battle(5, 1, 22));
    shared
        .domain
        .battle
        .bind_player_battle(300, battle(6, 1, 33));

    let mut cleared = shared.domain.battle.clear_player_battles_of(5);
    cleared.sort();

    assert_eq!(cleared, vec![100, 200]);
    assert_eq!(shared.domain.battle.active_battle_for_player(100), None);
    assert_eq!(shared.domain.battle.active_battle_for_player(200), None);
    assert_eq!(
        shared.domain.battle.active_battle_for_player(300),
        Some(battle(6, 1, 33))
    );
}

#[tokio::test]
async fn stale_clear_does_not_drop_a_newer_battle() {
    let shared = test_shared();
    shared
        .domain
        .battle
        .bind_player_battle(100, battle(8, 1, 11));

    shared.domain.battle.clear_player_battle(100, 5);
    assert_eq!(
        shared.domain.battle.active_battle_for_player(100),
        Some(battle(8, 1, 11))
    );

    shared.domain.battle.clear_player_battle(100, 8);
    assert_eq!(shared.domain.battle.active_battle_for_player(100), None);
}

#[tokio::test]
async fn same_instance_rebind_racing_old_cleanup_keeps_reverse_route() {
    let shared = test_shared();
    let (done, completed) = std::sync::mpsc::channel();
    let barrier = Arc::new(std::sync::Barrier::new(2));
    for cleaner in [false, true] {
        let shared = shared.clone();
        let barrier = barrier.clone();
        let done = done.clone();
        std::thread::spawn(move || {
            for sid in 1..=64 {
                if !cleaner {
                    shared.domain.battle.bind_battle_session(sid, 71, 4);
                }
                barrier.wait();
                if cleaner {
                    shared
                        .domain
                        .battle
                        .clear_battle_session_for_run(sid, 71, 4);
                } else {
                    shared.domain.battle.bind_battle_session(sid, 72, 4);
                }
            }
            done.send(()).unwrap();
        });
    }
    for _ in 0..2 {
        completed
            .recv_timeout(Duration::from_secs(2))
            .expect("route update stalled");
    }
    for sid in 1..=64 {
        assert!(shared.domain.battle.session_battle_matches(sid, 72, 4));
    }
    assert_eq!(
        shared
            .domain
            .battle
            .battle_instance_sessions
            .lock()
            .unwrap()[&4],
        (1..=64).collect::<HashSet<_>>()
    );
    shared.handle_battle_server_offline(4);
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
            .battle_instance_sessions
            .lock()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn offline_old_instance_ignores_stale_reverse_entry_after_rebind() {
    let shared = test_shared();
    shared.domain.battle.bind_battle_session(7, 71, 4);
    shared.domain.battle.bind_battle_session(8, 71, 4);
    shared.domain.battle.bind_battle_session(7, 72, 5);
    {
        let mut by_instance = shared
            .domain
            .battle
            .battle_instance_sessions
            .lock()
            .unwrap();
        assert_eq!(by_instance[&4], HashSet::from([8]));
        // Simulate a stale candidate from the old instance's reverse index.
        by_instance.get_mut(&4).unwrap().insert(7);
    }
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(100, 7);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    shared.handle_battle_server_offline(4);
    shared.domain.battle.clear_battle_session_for_run(7, 71, 4);
    assert!(receiver.try_recv().is_err());
    assert!(!shared.domain.battle.session_in_battle(8));
    assert!(shared.domain.battle.session_battle_matches(7, 72, 5));
    assert_eq!(
        *shared
            .domain
            .battle
            .battle_instance_sessions
            .lock()
            .unwrap(),
        HashMap::from([(5, HashSet::from([7]))])
    );
    shared.domain.battle.clear_battle_session(7);
    assert!(
        shared
            .domain
            .battle
            .battle_instance_sessions
            .lock()
            .unwrap()
            .is_empty()
    );
}

async fn exercise_duel_result_unbind(replace_routes: bool) {
    use backend_framework::codec::{BackendFrame, try_extract_frame};
    use backend_framework::wire::BACKEND_CMD_CONTROL;
    use bytes::BytesMut;
    use protocol::message_map::{decode_message, encode_message};

    let shared = test_shared();
    shared.domain.battle.register_battle(
        71,
        BattleRecord {
            battle_instance_id: 4,
            player_ids: vec![100, 200],
        },
    );
    for sid in [7, 8] {
        shared.domain.battle.bind_battle_session(sid, 71, 4);
    }
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    let handling = shared.handle_battle_result(
        ServerSource::new(SERVICE_ID_BATTLE, 4),
        result(71, &[100, 200]),
    );
    tokio::pin!(handling);
    let mut unbound = HashSet::new();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let data = tokio::select! {
                data = receiver.recv() => data.unwrap(),
                _ = &mut handling => break,
            };
            let frame = try_extract_frame(&mut BytesMut::from(data.as_ref()))
                .unwrap()
                .unwrap();
            let MessageType::GatewayInternalUnbindServiceReq(req) =
                decode_message(frame.msg_id as u32, &frame.payload).unwrap()
            else {
                panic!("expected a Battle unbind");
            };
            assert_eq!(req.service_id, SERVICE_ID_BATTLE);
            assert!([7, 8].contains(&req.session_id));
            assert!(unbound.insert(req.session_id));
            assert!(
                !shared
                    .domain
                    .battle
                    .active_battles
                    .lock()
                    .unwrap()
                    .contains_key(&71)
            );
            if replace_routes {
                assert_eq!(unbound.len(), 1, "old result unbound a replacement route");
                // HashMap iteration order is unspecified. Replace both while
                // the first request is outstanding, before delivering its ACK.
                for sid in [7, 8] {
                    shared.domain.battle.bind_battle_session(sid, 72, 5);
                }
            }
            let ack = MessageType::GatewayInternalUnbindServiceResp(
                protocol::gateway_internal::UnbindServiceResp {
                    session_id: req.session_id,
                    service_id: SERVICE_ID_BATTLE,
                    ..Default::default()
                },
            );
            let (id, payload) = encode_message(&ack).unwrap();
            shared.session.handle_control_frame(BackendFrame {
                cmd: BACKEND_CMD_CONTROL,
                msg_id: id as u16,
                serial: -frame.serial,
                session_id: 0,
                payload: payload.into(),
            });
        }
    })
    .await
    .expect("Duel result unbind did not complete");
    assert!(receiver.try_recv().is_err());
    assert_eq!(unbound.len(), if replace_routes { 1 } else { 2 });
    let expected = if replace_routes {
        HashMap::from([(5, HashSet::from([7, 8]))])
    } else {
        HashMap::new()
    };
    assert_eq!(
        *shared
            .domain
            .battle
            .battle_instance_sessions
            .lock()
            .unwrap(),
        expected
    );
    for sid in [7, 8] {
        if replace_routes {
            assert!(shared.domain.battle.session_battle_matches(sid, 72, 5));
        } else {
            assert!(!shared.domain.battle.session_in_battle(sid));
        }
    }
}

#[tokio::test]
async fn duel_result_late_unbind_ack_preserves_both_replacement_routes() {
    exercise_duel_result_unbind(true).await;
}

#[tokio::test]
async fn duel_result_unbinds_and_clears_both_original_routes() {
    exercise_duel_result_unbind(false).await;
}

#[tokio::test]
async fn gateway_disconnect_preserves_battles_and_accepts_late_result_once() {
    let shared = test_shared();
    register_duel(&shared);
    shared
        .domain
        .battle
        .bind_player_battle(100, battle(5, 1, 11));
    shared
        .domain
        .battle
        .bind_player_battle(200, battle(5, 1, 22));
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .extend([(100, 7), (200, 8)]);
    shared.domain.battle.bind_battle_session(7, 5, 1);
    shared.domain.battle.bind_battle_session(8, 5, 1);
    shared.domain.town.bind_town_session(9, 2);
    shared.account.seed_selection_for_test(
        100,
        7,
        crate::account::SelectedCharacter::for_test(protocol::types::CharacterInfo {
            character_id: 11,
            class_id: 2,
            profession_id: 2,
            level: 1,
            active_pet_id: Some(0),
            current_weapon_id: Some(0),
            skill_slots: shared
                .tables
                .default_hotbar_full(crate::tables::ProfessionId(2))
                .unwrap(),
            ..Default::default()
        }),
    );
    shared.domain.duel.add_pending_duel(PendingDuel {
        challenger_session: 9,
        challenger_player_id: 300,
        target_session: 10,
        target_player_id: 400,
        created_at: Instant::now(),
    });
    let guard = shared.account.try_begin_transition(&[7, 8]).unwrap();

    shared.on_disconnected();

    assert!(shared.account.account_sessions.lock().unwrap().is_empty());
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
            .battle_instance_sessions
            .lock()
            .unwrap()
            .is_empty()
    );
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
    assert!(shared.domain.duel.pending_duels.lock().unwrap().is_empty());
    assert!(shared.account.selection_ref_for_session(7).is_none());
    assert!(shared.account.session_transitions_empty());
    assert_eq!(
        shared.domain.battle.active_battle_for_player(100),
        Some(battle(5, 1, 11))
    );
    assert_eq!(
        shared.domain.battle.active_battle_for_player(200),
        Some(battle(5, 1, 22))
    );
    let source = ServerSource::new(SERVICE_ID_BATTLE, 1);
    assert!(
        shared
            .accept_battle_result(source, &result(5, &[100, 200]))
            .is_ok()
    );
    drop(guard);

    // 没有在线会话时也必须结算并删掉记录；重复结果不能清除后来开始的战斗。
    shared
        .on_server_push(
            source,
            MessageType::BattleInternalBattleResultReq(result(5, &[100, 200])),
        )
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
    assert!(
        shared
            .domain
            .battle
            .player_battles
            .lock()
            .unwrap()
            .is_empty()
    );
    assert!(
        shared
            .accept_battle_result(source, &result(5, &[100, 200]))
            .is_err()
    );
    shared
        .domain
        .battle
        .bind_player_battle(100, battle(6, 1, 11));
    shared
        .handle_battle_result(source, result(5, &[100, 200]))
        .await;
    assert_eq!(
        shared.domain.battle.active_battle_for_player(100),
        Some(battle(6, 1, 11))
    );
}

#[tokio::test]
async fn shutdown_clears_preserved_battle_records() {
    let shared = test_shared();
    register_duel(&shared);
    shared
        .domain
        .battle
        .bind_player_battle(100, battle(5, 1, 11));

    shared.on_shutdown().await;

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
            .player_battles
            .lock()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn battle_result_requires_matching_instance_and_participants() {
    let shared = test_shared();
    register_duel(&shared);
    let from_owner = ServerSource::new(SERVICE_ID_BATTLE, 1);

    assert!(
        shared
            .accept_battle_result(from_owner, &result(5, &[200, 100]))
            .is_ok()
    );
    assert!(
        shared
            .accept_battle_result(from_owner, &result(6, &[100, 200]))
            .is_err()
    );
    assert!(
        shared
            .accept_battle_result(
                ServerSource::new(SERVICE_ID_BATTLE, 2),
                &result(5, &[100, 200])
            )
            .is_err()
    );
    assert!(
        shared
            .accept_battle_result(from_owner, &result(5, &[100, 300]))
            .is_err()
    );
    assert!(
        shared
            .accept_battle_result(from_owner, &result(5, &[100]))
            .is_err()
    );
}

#[tokio::test]
async fn rejected_battle_result_keeps_player_records() {
    let shared = test_shared();
    register_duel(&shared);
    shared
        .domain
        .battle
        .bind_player_battle(100, battle(5, 1, 11));

    shared
        .handle_battle_result(
            ServerSource::new(SERVICE_ID_BATTLE, 2),
            result(5, &[100, 200]),
        )
        .await;
    assert_eq!(
        shared.domain.battle.active_battle_for_player(100),
        Some(battle(5, 1, 11))
    );

    shared
        .on_server_push(
            ServerSource::new(SERVICE_ID_TOWN, 1),
            MessageType::BattleInternalBattleResultReq(result(5, &[100, 200])),
        )
        .await
        .unwrap();
    assert_eq!(
        shared.domain.battle.active_battle_for_player(100),
        Some(battle(5, 1, 11))
    );
}

#[tokio::test]
async fn unregister_battle_rolls_back_player_records() {
    let shared = test_shared();
    register_duel(&shared);
    shared
        .domain
        .battle
        .bind_player_battle(100, battle(5, 1, 11));
    shared
        .domain
        .battle
        .bind_player_battle(200, battle(5, 1, 22));

    shared.domain.battle.unregister_battle(5);

    assert_eq!(shared.domain.battle.active_battle_for_player(100), None);
    assert_eq!(shared.domain.battle.active_battle_for_player(200), None);
    assert!(
        shared
            .accept_battle_result(
                ServerSource::new(SERVICE_ID_BATTLE, 1),
                &result(5, &[100, 200])
            )
            .is_err()
    );
}

#[tokio::test]
async fn expired_duel_invites_are_removed() {
    let shared = test_shared();
    let now = Instant::now();
    shared.domain.duel.add_pending_duel(PendingDuel {
        challenger_session: 1,
        challenger_player_id: 100,
        target_session: 2,
        target_player_id: 200,
        created_at: now,
    });

    assert!(shared.domain.duel.take_expired_duels(now).is_empty());
    let expired = shared.domain.duel.take_expired_duels(now + DUEL_INVITE_TTL);
    assert_eq!(expired.len(), 1);
    assert!(!shared.domain.duel.has_pending_duel_from(1));
}

#[tokio::test]
async fn transition_guard_is_exclusive_and_released_on_drop() {
    let shared = test_shared();
    let guard = shared.account.try_begin_transition(&[1, 2]).unwrap();
    assert!(shared.account.try_begin_transition(&[2]).is_none());
    assert!(shared.account.try_begin_transition(&[3]).is_some());
    drop(guard);
    assert!(shared.account.try_begin_transition(&[1, 2]).is_some());
}

#[tokio::test]
async fn battle_server_offline_drops_only_its_players() {
    let shared = test_shared();
    shared
        .domain
        .battle
        .bind_player_battle(100, battle(5, 1, 11));
    shared
        .domain
        .battle
        .bind_player_battle(200, battle(6, 2, 22));

    shared.handle_battle_server_offline(1);

    assert_eq!(shared.domain.battle.active_battle_for_player(100), None);
    assert_eq!(
        shared.domain.battle.active_battle_for_player(200),
        Some(battle(6, 2, 22))
    );
}
