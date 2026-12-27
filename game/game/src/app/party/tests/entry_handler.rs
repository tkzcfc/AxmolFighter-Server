use super::*;

#[derive(PartialEq, Eq)]
enum Failure {
    Replacement,
    InvalidLevel,
    StaleProfession,
    ClosedPool,
}

async fn assert_entry_failure(failure: Failure, code: i32, message: &str) {
    let (shared, mut expected_party, _) = join_fixture();
    shared.pool.close().await;
    let captain = join_delegate(&shared, 100, 7);
    let mut member = (*shared.account.character_for_session(8).unwrap()).clone();
    if matches!(failure, Failure::InvalidLevel | Failure::StaleProfession) {
        if failure == Failure::InvalidLevel {
            member.character.level = 0;
        } else {
            member.character.profession_id = 12;
            member.character.skill_slots = shared
                .tables
                .default_hotbar_full(crate::tables::ProfessionId(12))
                .unwrap();
        }
        shared
            .account
            .seed_selection_for_test(200, 8, member.clone());
    }
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    let mut permit = Some(shared.account.account_gate.acquire(100).await);
    let entry = captain.handle_party_enter_dungeon(
        PartyEnterDungeonReq {
            copy_id: 17,
            room_id: 20017,
        },
        &mut permit,
    );
    tokio::pin!(entry);
    let mut queries = 0;
    let response = loop {
        let data = tokio::select! {
            biased;
            response = &mut entry => break response,
            data = receiver.recv() => data.unwrap(),
        };
        let (_, request, serial, source) = transport_message(&data);
        assert_eq!(source, Some((SERVICE_ID_TOWN, 3)));
        queries += 1;
        for sid in [7, 8] {
            assert_eq!(
                shared.account.try_begin_transition(&[sid]).is_none(),
                queries > 1
            );
        }
        let result = match (queries, request) {
            (1 | 2, MessageType::TownInternalTownSameScenePlayersReq(req)) => {
                assert_eq!(req.target_player_ids, [200]);
                if queries == 2 && failure == Failure::Replacement {
                    shared.domain.town.bind_town_session(11, 3);
                    shared
                        .account
                        .seed_selection_for_test(200, 11, member.clone());
                    shared
                        .account
                        .account_sessions
                        .lock()
                        .unwrap()
                        .insert(200, 11);
                }
                TownSameScenePlayersResp {
                    same_scene_player_ids: req.target_player_ids,
                    ..Default::default()
                }
                .into()
            }
            (3, MessageType::TownInternalTownScenePlayersReq(req)) => {
                assert_eq!((req.session_id, req.player_id), (7, 100));
                TownScenePlayersResp {
                    scene: Some(SceneInfo {
                        map_id: 1001,
                        ..Default::default()
                    }),
                    player_ids: vec![100, 200],
                    enter_ids: vec![2, 2],
                    accepted_enter_ids: vec![2, 2],
                    players: [100, 200]
                        .into_iter()
                        .map(|player_id| protocol::types::TownPlayerInfo {
                            player_id,
                            movement: Some(TownMovement::default()),
                            ..Default::default()
                        })
                        .collect(),
                    ..Default::default()
                }
                .into()
            }
            _ => panic!("unexpected gateway request during entry"),
        };
        reply(&shared.session, serial, result, source);
    };
    assert_eq!(
        response,
        protocol::game::PartyEnterDungeonResp {
            code,
            message: message.into(),
            copy_id: 17,
            room_id: 20017,
            ..Default::default()
        }
    );
    let mut notified = Vec::new();
    while let Ok(data) = receiver.try_recv() {
        let (frame, MessageType::GamePartyStatePush(push), _, _) = transport_message(&data) else {
            panic!("only reservation release notifications are allowed");
        };
        assert!(!push.in_dungeon);
        notified.push(frame.session_id);
    }
    if failure == Failure::Replacement {
        assert_eq!(queries, 2);
        assert!(notified.is_empty());
        assert_eq!(shared.account.session_for_player(200), Some(11));
    } else {
        assert_eq!(queries, 3);
        expected_party.revision += 2; // Reserve and release each advance the revision.
        notified.sort_unstable();
        assert_eq!(notified, [7, 8]);
    }
    assert_eq!(
        shared.domain.party.party_for_member(100),
        Some(expected_party)
    );
    assert!(shared.account.try_begin_transition(&[7, 8]).is_some());
}

#[tokio::test]
async fn replacement_during_second_presence_query_releases_original_guards() {
    assert_entry_failure(
        Failure::Replacement,
        401,
        "player session changed during presence query",
    )
    .await;
}

#[tokio::test]
async fn invalid_second_member_releases_reservation_before_bind() {
    assert_entry_failure(Failure::InvalidLevel, 400, "hero level must be in 1..=150").await;
}

#[tokio::test]
async fn battle_id_allocation_failure_releases_reservation_before_bind() {
    assert_entry_failure(
        Failure::ClosedPool,
        -1,
        &format!("allocate battle id failed: {}", sqlx::Error::PoolClosed),
    )
    .await;
}

#[tokio::test]
async fn reservation_release_after_offline_handoff_allows_reconnected_retry() {
    let (shared, initial, _) = join_fixture();
    let captain = join_delegate(&shared, 100, 7);
    let character = shared.account.character_for_session(7).unwrap();
    shared.pool.close().await;
    let old = captain.clone();
    GameShared::before_next_party_release(move |shared, id| {
        assert!(shared.account.account_gate.try_acquire(100).is_none());
        for sid in [7, 8] {
            assert!(shared.account.try_begin_transition(&[sid]).is_none());
        }
        old.revoke_identity();
        BackendDelegate::on_session_offline(shared, 7);
        let active = shared.domain.party.party_for_player(200).unwrap();
        assert_eq!(active.leader_player_id, 200);
        assert_eq!(active.reservation_id, Some(id));
    });
    assert_reached_allocation(&shared, &captain).await;
    captain.on_stop().await;
    let handed_off = shared.domain.party.party_for_player(100).unwrap();
    assert_eq!(handed_off.leader_player_id, 200);
    assert!(!handed_off.in_dungeon);
    assert_eq!(handed_off.reservation_id, None);
    assert_eq!(handed_off.revision, initial.revision + 3);
    assert!(!handed_off.members[0].online);
    assert_eq!(handed_off.party_id, initial.party_id);

    shared.bind_account(11, 100).await;
    let character_id = character.character.character_id;
    shared
        .account
        .seed_selection_for_test(100, 11, (*character).clone());
    let mut online = shared
        .confirm_party_member_session(100, 11, character_id)
        .unwrap()
        .unwrap();
    shared.domain.town.bind_town_session(11, 3);
    assert!(online.members.iter().all(|member| member.online));
    assert_eq!(online.leader_player_id, 200);
    let successor = join_delegate(&shared, 200, 8);
    assert_reached_allocation(&shared, &successor).await;
    online.revision += 2;
    assert_eq!(shared.domain.party.party_for_player(200), Some(online));
}

#[tokio::test]
async fn stale_release_cannot_clear_new_party_reservation() {
    let (shared, initial, presence) = join_fixture();
    let first = shared
        .reserve_party_dungeon(&initial, &presence)
        .unwrap()
        .reservation_id
        .unwrap();
    let released = shared.release_party_reservation(first).unwrap();
    let second = shared.reserve_party_dungeon(&released, &presence).unwrap();
    let current = second.reservation_id.unwrap();
    assert_ne!(first, current);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    assert_eq!(
        shared.release_party_reservation(first),
        Err(crate::domain::party::PartyError::PartyChanged)
    );
    assert_eq!(
        shared.domain.party.inspect_party(initial.party_id).as_ref(),
        Some(&second)
    );
    assert!(receiver.try_recv().is_err());
    let cleared = shared.release_party_reservation(current).unwrap();
    assert!(!cleared.in_dungeon);
    assert_eq!(cleared.reservation_id, None);
    assert_eq!(cleared.revision, second.revision + 1);
    for sid in [7, 8] {
        let data = receiver.try_recv().unwrap();
        let (frame, MessageType::GamePartyStatePush(push), _, _) = transport_message(&data) else {
            panic!("expected party release push")
        };
        assert_eq!(frame.session_id, sid);
        assert!(!push.in_dungeon);
        assert_eq!(push.revision, cleared.revision);
    }
}

async fn assert_reached_allocation(shared: &Arc<GameShared>, captain: &Arc<PlayerSessionDelegate>) {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    let entry = captain.on_client_request(
        PartyEnterDungeonReq {
            copy_id: 17,
            room_id: 20017,
        }
        .into(),
    );
    tokio::pin!(entry);
    let response = loop {
        let data = tokio::select! { biased; response = &mut entry => break response, data = receiver.recv() => data.unwrap() };
        let (_, request, serial, source) = transport_message(&data);
        let result = match request {
            MessageType::TownInternalTownSameScenePlayersReq(req) => TownSameScenePlayersResp {
                same_scene_player_ids: req.target_player_ids,
                ..Default::default()
            }
            .into(),
            MessageType::TownInternalTownScenePlayersReq(_) => TownScenePlayersResp {
                scene: Some(SceneInfo {
                    map_id: 1001,
                    ..Default::default()
                }),
                player_ids: vec![100, 200],
                enter_ids: vec![2, 2],
                accepted_enter_ids: vec![2, 2],
                players: [100, 200]
                    .into_iter()
                    .map(|player_id| protocol::types::TownPlayerInfo {
                        player_id,
                        movement: Some(TownMovement::default()),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }
            .into(),
            _ => panic!("unexpected entry transport request"),
        };
        reply(&shared.session, serial, result, source);
    };
    let MessageType::GamePartyEnterDungeonResp(response) = response.unwrap() else {
        panic!("unexpected entry response")
    };
    assert_eq!(response.code, -1);
    assert_eq!(
        response.message,
        format!("allocate battle id failed: {}", sqlx::Error::PoolClosed)
    );
}

#[tokio::test]
async fn old_guard_drop_after_gateway_disconnect_preserves_reacquired_session_lock() {
    let (shared, _, _) = join_fixture();
    let old = shared.account.try_begin_transition(&[7]).unwrap();
    shared.on_disconnected();
    let current = shared.account.try_begin_transition(&[7]).unwrap();
    assert!(shared.account.try_begin_transition(&[7]).is_none());
    drop(old);
    assert!(shared.account.try_begin_transition(&[7]).is_none());
    drop(current);
    assert!(shared.account.try_begin_transition(&[7]).is_some());
}

#[tokio::test]
async fn stale_member_profession_releases_reservation_before_battle_creation() {
    assert_entry_failure(
        Failure::StaleProfession,
        409,
        "party member character or profession changed",
    )
    .await;
}
