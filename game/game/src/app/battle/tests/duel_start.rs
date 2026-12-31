use super::*;
use backend_framework::delegate::BackendDelegate;
use backend_framework::service_id::SERVICE_ID_TOWN;
use protocol::battle_internal::BattleResultReq;
use protocol::gateway_internal::BindServiceResp;
use protocol::town_internal::TownLeaveSceneResp;
use protocol::types::BattlePlayerResult;
use std::collections::{HashMap, HashSet};
use crate::player::character::prologue::{PrologueMark, ProloguePresetId, PrologueTerminal};

fn pending_mark() -> PrologueMark {
    PrologueMark::Pending { preset_id: ProloguePresetId::new(73).unwrap() }
}

#[test]
fn duel_specs_only_block_pending_and_never_substitute_a_preset() {
    let tables = tables();
    let original = [character(11, "Alice", 2, 42), character(22, "Bob", 4, 37)];
    let describe = |pair: &[SelectedCharacter; 2]| {
        build_duel_player_specs(&tables, 7, 100, &pair[0], 8, 200, &pair[1])
    };
    let ordinary = describe(&original).unwrap();
    let retained = freeze_duel_seats(&tables, &ordinary).unwrap();
    for slot in 0..2 {
        let mut pair = original.clone();
        pair[slot].prologue = pending_mark();
        assert_eq!(describe(&pair).unwrap_err(), PROLOGUE_REQUIRED);
        let id = pair[slot].character.character_id;
        let (candidate, prior) = resolve_select_character(999, Some(active(9, id)));
        assert_eq!(candidate, id);
        assert_eq!(prior.unwrap().rejoin_info().seat.as_ref(), Some(&retained[slot]));
        for terminal in [PrologueTerminal::Completed, PrologueTerminal::Skipped] {
            pair[slot].prologue = PrologueMark::Finished(terminal);
            assert_eq!(describe(&pair).unwrap(), ordinary);
        }
    }
}

#[tokio::test]
async fn new_duel_refreshes_both_seats_without_rewriting_retained_seats() {
    let alice = character(11, "Alice", 2, 42);
    let bob = character(22, "Bob", 4, 37);
    let prior = build_duel_player_specs(&tables(), 7, 100, &alice, 8, 200, &bob).unwrap();
    let retained = freeze_duel_seats(&tables(), &prior).unwrap();
    for unresolved in [false, true] {
        let mut a = alice.clone();
        let mut b = bob.clone();
        a.character.level += 1;
        b.character.level += 2;
        let mut snapshots = vec![a.into_snapshot(100)];
        if !unresolved { snapshots.push(b.into_snapshot(200)); }
        let read = Arc::new(crate::player::IndependentRead { snapshots, ..Default::default() });
        let shared = crate::game_shared::GameShared::with_mainline(
            PgPoolOptions::new().connect_lazy("postgres://test:test@127.0.0.1/test").unwrap(),
            Arc::new(tables()), BackendSession::new(SERVICE_ID_GAME, 1), read.clone(), None,
        );
        shared.pool.close().await;
        let _challenger = login_town_player(&shared, 7, 100, alice.clone());
        let target = login_town_player(&shared, 8, 200, bob.clone());
        let _transition = shared.account.try_begin_transition(&[7, 8]).unwrap();
        let pending = pending_duel();
        let mut pins = target.recheck_duel_participants(&pending).unwrap();
        let result = target.prepare_duel_players(&pending, &mut pins).await;
        assert_eq!(read.reads.load(std::sync::atomic::Ordering::SeqCst), 2);
        if unresolved {
            assert!(result.is_err());
            assert_eq!(target.selected_character().unwrap().character.level, 37);
        } else {
            let players = result.unwrap();
            assert_eq!((players[0].level, players[1].level), (43, 39));
            assert_eq!((prior[0].level, prior[1].level), (42, 37));
            assert_eq!(freeze_duel_seats(&shared.tables, &prior).unwrap(), retained);
            shared.account.seed_selection_for_test(100, 7, (*pins[0].selected).clone());
            assert!(!target.pins_live(&pins));
        }
    }
}

#[tokio::test]
async fn either_pending_seat_blocks_invite_and_accept_but_can_still_decline() {
    for (player, sid) in [(100, 7), (200, 8)] {
        let shared = lazy_shared();
        shared.pool.close().await;
        let challenger = login_town_player(&shared, 7, 100, character(11, "Alice", 2, 42));
        let target = login_town_player(&shared, 8, 200, character(22, "Bob", 4, 37));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        shared.session.set_gateway_tx(tx);
        let mark = |prologue| {
            let mut hero = (*shared.account.character_for_session(sid).unwrap()).clone();
            hero.prologue = prologue;
            shared.account.seed_selection_for_test(player, sid, hero);
        };
        let invite = || challenger.handle_duel_invite(DuelInviteReq { target_player_id: 200 });
        mark(pending_mark());
        let denied = invite().await;
        assert_eq!((denied.code, denied.message.as_str()), (409, PROLOGUE_REQUIRED));
        assert!(!shared.domain.duel.has_pending_duel_from(7));
        assert!(rx.is_empty());

        for accept in [1, 0] {
            mark(PrologueMark::Finished(PrologueTerminal::Completed));
            assert_eq!(invite().await.code, 0);
            assert!(matches!(decode(&rx.try_recv().unwrap()).1, MessageType::GameDuelInvitePush(_)));
            let pending = shared.domain.duel.find_pending_duel_for_target(8).unwrap();
            assert!(target.recheck_duel_participants(&pending).is_ok());
            mark(pending_mark());
            let result = target.handle_duel_respond(DuelRespondReq { accept }).await;
            let (reason, recipients) = if accept == 1 {
                assert_eq!((result.code, result.message.as_str()), (405, PROLOGUE_REQUIRED));
                (3, &[7, 8][..])
            } else {
                assert_eq!(result.code, 0);
                (1, &[7][..])
            };
            for &recipient in recipients {
                let (frame, message) = decode(&rx.try_recv().unwrap());
                assert_eq!(frame.session_id, recipient);
                assert!(matches!(message, MessageType::GameDuelEndPush(push) if push.reason == reason));
            }
            assert!(rx.is_empty());
            assert!(!shared.domain.duel.has_pending_duel_from(7));
            assert!(shared.account.try_begin_transition(&[7, 8]).is_some());
            for session in [7, 8] {
                assert!(shared.domain.town.session_in_town(session));
                assert!(!shared.domain.battle.session_in_battle(session));
            }
        }
    }
}

#[tokio::test]
async fn duel_bind_requires_the_exact_prefix_and_an_empty_next_slot() {
    let shared = lazy_shared();
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .extend([(100, 7), (200, 8)]);
    let battle = &shared.domain.battle;
    let start = shared
        .prepare_duel(
            battle.battle_enrollment_epoch(),
            &pending_duel(),
            [active(9, 11), active(9, 22)],
        )
        .unwrap();
    assert!(!start.commit_bind(1));
    battle.bind_battle_session(7, 10, 1);
    assert!(!start.commit_bind(1));
    assert!(battle.session_battle_matches(7, 10, 1));
    battle.clear_battle_session(7);

    assert!(start.commit_bind(0));
    assert!(!start.commit_bind(0));
    assert!(battle.session_battle_matches(7, 9, 1));
    assert!(!battle.session_in_battle(8));
    assert_eq!(
        *battle.battle_instance_sessions.lock().unwrap(),
        HashMap::from([(1, HashSet::from([7]))])
    );
    assert!(start.commit_bind(1));
    assert_eq!(battle.battle_sessions.lock().unwrap().len(), 2);
    assert!(battle.session_battle_matches(7, 9, 1));
    assert!(battle.session_battle_matches(8, 9, 1));
    assert_eq!(
        *battle.battle_instance_sessions.lock().unwrap(),
        HashMap::from([(1, HashSet::from([7, 8]))])
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Timing {
    Normal,
    Replace,
    Result,
    Offline,
    LateBind,
    ReplaceDuringBind,
    ReplaceBoundTarget,
    OtherInstanceOnline,
    LostBindReply,
    NewRouteDuringBind,
    ResultDuringFirstBind,
    ResultDuringSecondBind,
    ResultThenNewRoute,
    ResultThenNewPlayerBattle,
    ResultThenNewLogin,
    OtherOnlineDuringCreate,
    OtherOfflineDuringCreate,
    RestartDuringCreate,
    DisconnectDuringCreate,
}

fn decode(data: &[u8]) -> (BackendFrame, MessageType) {
    let frame = try_extract_frame(&mut BytesMut::from(data))
        .unwrap()
        .unwrap();
    let msg = decode_message(frame.msg_id as u32, &frame.payload).unwrap();
    (frame, msg)
}

fn respond(session: &BackendSession, forward: ForwardToServerReq, serial: i32, msg: MessageType) {
    let response = rpc_response(serial, msg);
    let reply = ForwardToServerReq {
        target_service_id: SERVICE_ID_GAME,
        target_instance_id: 1,
        source_service_id: forward.target_service_id,
        source_instance_id: forward.target_instance_id as u32,
        payload: encode_frame(
            BACKEND_CMD_BUSINESS,
            response.msg_id,
            response.serial,
            0,
            &response.payload,
        )
        .unwrap()
        .to_vec(),
    };
    session.handle_control_frame(rpc_response(0, reply.into()));
}

async fn finish_result(
    shared: &Arc<crate::game_shared::GameShared>,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<bytes::Bytes>,
    unbinds: &mut Vec<u32>,
    committed: usize,
) {
    let game = shared.clone();
    let result_task = tokio::spawn(async move {
        let result = BattleResultReq {
            battle_id: 9,
            mode: BattleMode::Duel as i32,
            players: [100, 200]
                .map(|player_id| BattlePlayerResult {
                    player_id,
                    ..Default::default()
                })
                .to_vec(),
            ..Default::default()
        };
        game.on_server_push(ServerSource::new(SERVICE_ID_BATTLE, 1), result.into())
            .await
            .unwrap();
    });
    // 先完成结果认领和已有路由的解绑，再释放暂扣的 Bind 或 Leave 回复。
    for _ in 0..committed {
        let (unbind, msg) = decode(&rx.recv().await.unwrap());
        let MessageType::GatewayInternalUnbindServiceReq(req) = msg else {
            panic!("expected result unbind")
        };
        assert_eq!(req.service_id, SERVICE_ID_BATTLE);
        unbinds.push(req.session_id);
        shared.session.handle_control_frame(rpc_response(
            unbind.serial,
            UnbindServiceResp {
                session_id: req.session_id,
                service_id: SERVICE_ID_BATTLE,
                ..Default::default()
            }
            .into(),
        ));
    }
    result_task.await.unwrap();
    assert!(shared.domain.battle.active_battle_for_player(100).is_none());
    assert!(shared.domain.battle.active_battle_for_player(200).is_none());
}

async fn exercise(timing: Timing, instance: u32) {
    let shared = lazy_shared();
    let alice = character(11, "Alice", 2, 42);
    let bob = character(22, "Bob", 4, 37);
    let _original = login_town_player(&shared, 7, 100, alice.clone());
    let target = login_town_player(&shared, 8, 200, bob.clone());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(tx.clone());
    let _transition = shared.account.try_begin_transition(&[7, 8]).unwrap();
    let pending = pending_duel();
    let epoch = shared.domain.battle.battle_enrollment_epoch();
    match timing {
        Timing::OtherOnlineDuringCreate => shared.on_server_online(SERVICE_ID_BATTLE, 2),
        Timing::OtherOfflineDuringCreate => shared.on_server_offline(SERVICE_ID_BATTLE, 2),
        Timing::RestartDuringCreate => {
            shared.on_server_offline(SERVICE_ID_BATTLE, instance);
            shared.on_server_online(SERVICE_ID_BATTLE, instance);
        }
        Timing::DisconnectDuringCreate => shared.on_disconnected(),
        _ => {}
    }
    let specs = build_duel_player_specs(&tables(), 7, 100, &alice, 8, 200, &bob).unwrap();
    let start = target.continue_duel_battle_after_create(
        &pending,
        freeze_duel_seats(&tables(), &specs).unwrap(),
        9,
        epoch,
        BattleCreateResp {
            battle_id: 9,
            battle_instance_id: instance,
            ..Default::default()
        },
    );
    tokio::pin!(start);
    let mut starts = Vec::new();
    let mut binds = Vec::new();
    let mut cancels = 0;
    let mut leaves = Vec::new();
    let mut unbinds = Vec::new();
    let mut town_unbinds = Vec::new();
    let mut completed = None;
    loop {
        let data = if completed.is_some() {
            let Ok(data) = rx.try_recv() else { break };
            data
        } else {
            tokio::select! {
                data = rx.recv() => data.unwrap(),
                outcome = &mut start => {
                    completed = Some(outcome);
                    continue;
                }
            }
        };
        let (frame, msg) = decode(&data);
        match msg {
            MessageType::GatewayInternalBindServiceReq(req) => {
                assert!(matches!(req.session_id, 7 | 8));
                assert_eq!(req.target_instance_id, i32::try_from(instance).unwrap());
                binds.push(req.session_id);
                let result_slot = match timing {
                    Timing::ResultDuringFirstBind => Some(0),
                    Timing::ResultDuringSecondBind
                    | Timing::ResultThenNewRoute
                    | Timing::ResultThenNewPlayerBattle
                    | Timing::ResultThenNewLogin => Some(1),
                    _ => None,
                };
                if result_slot == Some(binds.len() - 1) {
                    finish_result(&shared, &mut rx, &mut unbinds, binds.len() - 1).await;
                    match timing {
                        Timing::ResultThenNewRoute => {
                            shared.domain.battle.bind_battle_session(8, 10, 2)
                        }
                        Timing::ResultThenNewPlayerBattle => {
                            shared.domain.battle.bind_player_battle(200, active(10, 22))
                        }
                        Timing::ResultThenNewLogin => shared.bind_account(18, 200).await,
                        _ => {}
                    }
                }
                if req.session_id == 8 {
                    match timing {
                        Timing::LateBind => {
                            shared.on_server_offline(SERVICE_ID_BATTLE, instance);
                            shared.on_server_online(SERVICE_ID_BATTLE, instance);
                            shared.domain.battle.bind_battle_session(8, 10, 2);
                        }
                        Timing::ReplaceDuringBind => shared.bind_account(17, 100).await,
                        Timing::ReplaceBoundTarget => shared.bind_account(18, 200).await,
                        Timing::OtherInstanceOnline => {
                            shared.on_server_online(SERVICE_ID_BATTLE, 2)
                        }
                        Timing::LostBindReply => {
                            shared.session.clear_gateway_tx();
                            shared.session.set_gateway_tx(tx.clone());
                            continue;
                        }
                        Timing::NewRouteDuringBind => {
                            shared.domain.battle.bind_battle_session(8, 10, 2)
                        }
                        _ => {}
                    }
                }
                shared.session.handle_control_frame(rpc_response(
                    frame.serial,
                    BindServiceResp {
                        session_id: req.session_id,
                        service_id: SERVICE_ID_BATTLE,
                        instance_id: instance,
                        ..Default::default()
                    }
                    .into(),
                ));
            }
            MessageType::GatewayInternalForwardToServerReq(forward) => {
                let (inner, msg) = decode(&forward.payload);
                match msg {
                    MessageType::TownInternalTownLeaveSceneReq(req) => {
                        assert_eq!(forward.target_service_id, SERVICE_ID_TOWN);
                        leaves.push(req.session_id);
                        assert!(
                            shared
                                .domain
                                .duel
                                .preparing_duels
                                .lock()
                                .unwrap()
                                .contains(&9)
                        );
                        match (timing, req.session_id) {
                            (Timing::Replace, 7) => {
                                shared.bind_account(17, 100).await;
                                let (identity, owner) = ConnectionIdentity::issue_owned(17);
                                let replacement =
                                    PlayerSessionDelegate::new(17, shared.clone(), identity);
                                replacement.bind_fixture_identity(owner);
                                *replacement.account_id.lock().unwrap() = Some(100);
                                let active =
                                    shared.domain.battle.active_battle_for_player(100).unwrap();
                                assert!(
                                    replacement
                                        .rejoin_active_battle(100, active)
                                        .await
                                        .is_unavailable()
                                );
                                assert!(!shared.domain.battle.session_in_battle(17));
                            }
                            (Timing::Offline, 8) => {
                                shared.on_server_offline(SERVICE_ID_BATTLE, 1);
                                shared.on_server_online(SERVICE_ID_BATTLE, 1);
                            }
                            (Timing::Result, 8) => {
                                finish_result(&shared, &mut rx, &mut unbinds, 2).await;
                            }
                            _ => {}
                        }
                        respond(
                            &shared.session,
                            forward,
                            inner.serial,
                            TownLeaveSceneResp::default().into(),
                        );
                    }
                    MessageType::BattleInternalBattleCancelReq(req) => {
                        assert_eq!(forward.target_instance_id, i32::try_from(instance).unwrap());
                        assert_eq!(req.battle_id, 9);
                        cancels += 1;
                        if timing == Timing::Replace {
                            shared.domain.battle.bind_battle_session(8, 10, 2);
                        }
                        respond(
                            &shared.session,
                            forward,
                            inner.serial,
                            BattleCancelResp::default().into(),
                        );
                    }
                    _ => panic!("unexpected server RPC during duel start"),
                }
            }
            MessageType::GatewayInternalUnbindServiceReq(req)
                if req.service_id == SERVICE_ID_TOWN =>
            {
                assert_eq!(leaves.last(), Some(&req.session_id));
                town_unbinds.push(req.session_id);
                shared.session.handle_control_frame(rpc_response(
                    frame.serial,
                    UnbindServiceResp {
                        session_id: req.session_id,
                        service_id: SERVICE_ID_TOWN,
                        ..Default::default()
                    }
                    .into(),
                ));
            }
            MessageType::GatewayInternalUnbindServiceReq(req) => {
                assert_eq!(req.service_id, SERVICE_ID_BATTLE);
                if req.session_id == 8 && timing != Timing::Result {
                    assert!(!shared.domain.battle.session_in_battle(8));
                }
                unbinds.push(req.session_id);
                shared.session.handle_control_frame(rpc_response(
                    frame.serial,
                    UnbindServiceResp {
                        session_id: req.session_id,
                        service_id: SERVICE_ID_BATTLE,
                        ..Default::default()
                    }
                    .into(),
                ));
            }
            MessageType::GameDuelStartPush(push) => {
                assert_eq!(push.battle_id, 9);
                starts.push(frame.session_id);
            }
            MessageType::GameAccountKickedPush(_)
            | MessageType::GatewayInternalKickSessionReq(_)
            | MessageType::GameBattleServerOfflinePush(_) => {}
            _ => panic!("unexpected gateway frame during duel start"),
        }
    }
    if timing == Timing::Result {
        unbinds.sort_unstable();
        assert_eq!(unbinds, [7, 8]);
    }
    assert!(
        shared
            .domain
            .duel
            .preparing_duels
            .lock()
            .unwrap()
            .is_empty()
    );
    let outcome = completed.unwrap();
    if i32::try_from(instance).is_err() {
        assert!(outcome.is_err());
        assert!(binds.is_empty() && starts.is_empty() && leaves.is_empty());
        assert!(unbinds.is_empty() && cancels == 0);
        return;
    }
    match timing {
        Timing::OtherOnlineDuringCreate
        | Timing::OtherOfflineDuringCreate
        | Timing::RestartDuringCreate
        | Timing::DisconnectDuringCreate => assert!(binds.is_empty()),
        Timing::ResultDuringFirstBind => assert_eq!(binds, [7]),
        _ => assert_eq!(binds, [7, 8]),
    }
    assert_eq!(outcome.is_ok(), timing == Timing::Normal);
    let cancelled = matches!(
        timing,
        Timing::Replace
            | Timing::ReplaceDuringBind
            | Timing::ReplaceBoundTarget
            | Timing::OtherInstanceOnline
            | Timing::LostBindReply
            | Timing::NewRouteDuringBind
            | Timing::OtherOnlineDuringCreate
            | Timing::OtherOfflineDuringCreate
    );
    assert_eq!(cancels, usize::from(cancelled));
    assert_eq!(
        town_unbinds,
        if leaves.contains(&8) { vec![8] } else { vec![] }
    );
    match timing {
        Timing::Replace => assert_eq!(leaves, [7]),
        Timing::Normal | Timing::Result | Timing::Offline => assert_eq!(leaves, [7, 8]),
        _ => assert!(leaves.is_empty()),
    }
    match timing {
        Timing::ReplaceDuringBind => assert_eq!(unbinds, [8]),
        Timing::ReplaceBoundTarget
        | Timing::NewRouteDuringBind
        | Timing::ResultDuringFirstBind
        | Timing::ResultThenNewRoute
        | Timing::ResultThenNewPlayerBattle
        | Timing::ResultThenNewLogin => assert_eq!(unbinds, [7]),
        Timing::OtherInstanceOnline | Timing::LostBindReply | Timing::ResultDuringSecondBind => {
            assert_eq!(unbinds, [7, 8])
        }
        Timing::Result => {}
        _ => assert!(unbinds.is_empty()),
    }
    if timing == Timing::Normal {
        assert_eq!(starts, [7, 8]);
        let mut expected = active(9, 11);
        expected.battle_instance_id = instance;
        assert_eq!(
            shared.domain.battle.active_battle_for_player(100),
            Some(expected.clone())
        );
        assert!(
            shared
                .capture_duel_rejoin_attempt(100, 7, &expected)
                .is_none(),
            "the existing live route must not receive a second rejoin grant"
        );
        assert!(shared.domain.battle.session_battle_matches(7, 9, instance));
        assert!(shared.domain.battle.session_battle_matches(8, 9, instance));
    } else {
        assert!(starts.is_empty());
        assert!(shared.domain.battle.active_battle_for_player(100).is_none());
        if timing == Timing::ResultThenNewPlayerBattle {
            assert_eq!(
                shared.domain.battle.active_battle_for_player(200),
                Some(active(10, 22))
            );
        } else {
            assert!(shared.domain.battle.active_battle_for_player(200).is_none());
        }
        assert!(
            !shared.domain.battle.session_in_battle(7)
                && !shared.domain.battle.session_in_battle(17)
        );
        assert!(!shared.domain.battle.session_in_battle(18));
        if matches!(timing, Timing::Replace | Timing::LateBind) {
            assert!(shared.domain.battle.session_battle_matches(8, 10, 2));
            assert!(unbinds.is_empty(), "cleared or replaced route was unbound");
        } else if matches!(
            timing,
            Timing::NewRouteDuringBind | Timing::ResultThenNewRoute
        ) {
            assert!(shared.domain.battle.session_battle_matches(8, 10, 2));
        } else {
            assert!(!shared.domain.battle.session_in_battle(8));
        }
    }
}

#[tokio::test]
async fn duel_result_during_bind_only_compensates_the_live_uncommitted_slot() {
    for timing in [
        Timing::ResultDuringFirstBind,
        Timing::ResultDuringSecondBind,
        Timing::ResultThenNewRoute,
        Timing::ResultThenNewPlayerBattle,
        Timing::ResultThenNewLogin,
    ] {
        tokio::time::timeout(std::time::Duration::from_secs(3), exercise(timing, 1))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn duel_create_rollback_only_cancels_the_original_process() {
    for timing in [
        Timing::OtherOnlineDuringCreate,
        Timing::OtherOfflineDuringCreate,
        Timing::RestartDuringCreate,
        Timing::DisconnectDuringCreate,
    ] {
        tokio::time::timeout(std::time::Duration::from_secs(3), exercise(timing, 1))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn duel_start_only_publishes_live_original_sessions() {
    for timing in [
        Timing::Normal,
        Timing::Replace,
        Timing::Result,
        Timing::Offline,
        Timing::LateBind,
        Timing::ReplaceDuringBind,
        Timing::ReplaceBoundTarget,
        Timing::OtherInstanceOnline,
        Timing::LostBindReply,
        Timing::NewRouteDuringBind,
    ] {
        tokio::time::timeout(std::time::Duration::from_secs(3), exercise(timing, 1))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn duel_create_accepts_the_full_gateway_instance_range() {
    for instance in [0, i32::MAX as u32, i32::MAX as u32 + 1] {
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            exercise(Timing::Normal, instance),
        )
        .await
        .unwrap();
    }
}
