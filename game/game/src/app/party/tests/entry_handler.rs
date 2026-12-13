use super::*;

#[derive(PartialEq, Eq)]
enum Failure {
    Replacement,
    InvalidLevel,
    ClosedPool,
}

async fn assert_entry_failure(failure: Failure, code: i32, message: &str) {
    let (shared, mut expected_party, _) = join_fixture();
    shared.pool.close().await;
    let captain = join_delegate(&shared, 100, 7);
    let mut member = shared.account.character_for_session(8).unwrap();
    if failure == Failure::InvalidLevel {
        member.level = 0;
        shared
            .account
            .set_selected_character_for_session(8, member.clone());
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
                        .set_selected_character_for_session(11, member.clone());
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
async fn old_guard_drop_after_gateway_disconnect_clears_reacquired_session_lock() {
    let (shared, _, _) = join_fixture();
    let old = shared.account.try_begin_transition(&[7]).unwrap();
    shared.on_disconnected();
    let current = shared.account.try_begin_transition(&[7]).unwrap();
    assert!(shared.account.try_begin_transition(&[7]).is_none());
    drop(old);
    // Characterize the existing session-id reuse risk while the current guard is live.
    assert!(shared.account.try_begin_transition(&[7]).is_some());
    drop(current);
}
