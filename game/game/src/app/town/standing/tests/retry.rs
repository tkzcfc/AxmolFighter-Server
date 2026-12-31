use super::*;

#[derive(Clone, Copy)]
enum Failure {
    LostTown,
    LostBind,
    RejectedBind,
}

async fn pending_fixture(failure: Failure) -> (
    PlayerSessionDelegate,
    mpsc::UnboundedReceiver<Bytes>,
    TownScenePlayersResp,
    i32,
) {
    let (player, mut receiver, mut snapshot) = solo_fixture().await;
    let shared = &player.shared;
    let call = player.handle_enter_scene_with_standing(request(13), true);
    let replies = async {
        let serial = original_query(&mut receiver).await;
        reply_from_town(&shared.session, serial, snapshot.clone().into());
        let (serial, req) = spawn_request(&mut receiver).await;
        assert_eq!(req.enter_id, 13);
        let response = confirmed(req, INSTANCE);
        snapshot.players = response.entry.as_ref().unwrap().players.clone();
        snapshot.accepted_enter_ids = vec![13];
        snapshot.standing_enter_id = Some(13);
        // A subsequent rejected request consumed 14, but did not replace 13.
        snapshot.enter_ids = vec![14];
        let lost_serial = match failure {
            Failure::LostTown => serial,
            Failure::LostBind | Failure::RejectedBind => {
                reply_from_town(&shared.session, serial, response.into());
                let (frame, message) = next_request_to_town_instance(&mut receiver, INSTANCE as i32).await;
                assert!(matches!(message, MessageType::GatewayInternalBindServiceReq(_)));
                if matches!(failure, Failure::RejectedBind) {
                    reply_bind(&player, frame.serial, 503);
                    return frame.serial;
                }
                frame.serial
            }
        };
        // Drop only the pending RPC; no Game lifecycle notification or epoch change.
        shared.session.clear_gateway_tx();
        let (sender, next) = mpsc::unbounded_channel();
        shared.session.set_gateway_tx(sender);
        receiver = next;
        lost_serial
    };
    let (resp, serial) = tokio::join!(call, replies);
    assert_eq!((resp.code, resp.enter_id), (409, 13));
    let selection = shared.account.ready_selection_ref_for_session(SID).unwrap();
    assert!(shared.freeze_solo_standing_return(&player.identity, selection, INSTANCE, &snapshot).is_err());
    let state = shared.domain.town.town_sessions.lock().unwrap()[&SID];
    assert!(!state.has_standing());
    assert_eq!(state.pending_spawn().unwrap().attempt.get(), 13);
    let placement = NpcPlacement {
        town_id: NonZeroU32::new(MAP).unwrap(),
        slot: NonZeroU32::new(1).unwrap(),
        npc_id: NpcId(NonZeroU32::new(4).unwrap()),
    };
    for id in [11, 13] {
        let check = shared.query_town_npc_contact(
            &player.identity, selection, placement, NonZeroU64::new(id).unwrap(),
        ).await.unwrap();
        assert!(check.is_none());
    }
    assert!(receiver.try_recv().is_err());
    (player, receiver, snapshot, serial)
}

#[tokio::test]
async fn accepted_solo_attempt_requires_new_spawn_and_new_gateway_ack() {
    for failure in [Failure::LostTown, Failure::LostBind, Failure::RejectedBind] {
        let (player, mut receiver, snapshot, old_serial) = pending_fixture(failure).await;
        let shared = &player.shared;
        let selection = shared.account.ready_selection_ref_for_session(SID).unwrap();
        let call = player.handle_enter_scene_with_standing(request(15), true);
        let replies = async {
            let query = original_query(&mut receiver).await;
            reply_from_town(&shared.session, query, snapshot.into());
            let (serial, req) = spawn_request(&mut receiver).await;
            assert_eq!(req.enter_id, 15);
            if matches!(failure, Failure::LostTown) {
                let mut old = req.clone();
                old.enter_id = 13;
                reply_from_town(&shared.session, old_serial, confirmed(old, INSTANCE).into());
            }
            reply_from_town(&shared.session, serial, confirmed(req, INSTANCE).into());
            let (bind, message) = next_request_to_town_instance(&mut receiver, INSTANCE as i32).await;
            assert!(matches!(message, MessageType::GatewayInternalBindServiceReq(_)));
            if !matches!(failure, Failure::LostTown) {
                reply_bind(&player, old_serial, 0);
            }
            let state = shared.domain.town.town_sessions.lock().unwrap()[&SID];
            assert_eq!(state.pending_spawn().unwrap().attempt.get(), 15);
            assert!(shared.capture_standing_town_return_anchor(&player.identity, selection).is_none());
            reply_bind(&player, bind.serial, 0);
        };
        let (resp, ()) = tokio::join!(call, replies);
        assert_eq!((resp.code, resp.enter_id), (0, 15));
        let state = shared.domain.town.town_sessions.lock().unwrap()[&SID];
        assert!(state.pending_spawn().is_none());
        let anchor = shared.capture_standing_town_return_anchor(&player.identity, selection).unwrap();
        assert_eq!(anchor.binding().accepted_enter_id.get(), 15);
        assert!(receiver.try_recv().is_err());
    }
}

async fn reject_retry(
    player: &PlayerSessionDelegate,
    receiver: &mut mpsc::UnboundedReceiver<Bytes>,
    snapshot: TownScenePlayersResp,
    id: u64,
) {
    let call = player.handle_enter_scene_with_standing(request(id), true);
    let reply = async {
        let query = original_query(receiver).await;
        reply_from_town(&player.shared.session, query, snapshot.into());
    };
    let (resp, ()) = tokio::join!(call, reply);
    assert_eq!((resp.code, resp.enter_id), (409, id));
    assert!(receiver.try_recv().is_err());
    assert!(!player.shared.domain.town.town_sessions.lock().unwrap()[&SID].has_standing());
}

fn denial() -> TownEnterStandingSceneResp {
    TownEnterStandingSceneResp {
        entry: Some(TownEnterSceneResp {
            code: 409,
            message: "town spawn anchor unavailable".into(),
            town_instance_id: INSTANCE,
            enter_id: 13,
            ..Default::default()
        }),
        scene_id: None,
    }
}

async fn denied_fixture(response: TownEnterStandingSceneResp) -> (
    PlayerSessionDelegate,
    mpsc::UnboundedReceiver<Bytes>,
    TownScenePlayersResp,
) {
    let (player, mut receiver, mut snapshot) = solo_fixture().await;
    let call = player.handle_enter_scene_with_standing(request(13), true);
    let replies = async {
        let query = original_query(&mut receiver).await;
        reply_from_town(&player.shared.session, query, snapshot.clone().into());
        let (serial, req) = spawn_request(&mut receiver).await;
        assert_eq!(req.enter_id, 13);
        reply_from_town(&player.shared.session, serial, response.into());
    };
    assert_eq!(tokio::join!(call, replies).0.code, 409);
    assert!(receiver.try_recv().is_err());
    snapshot.enter_ids = vec![13];
    let shared = &player.shared;
    let selection = shared.account.ready_selection_ref_for_session(SID).unwrap();
    assert!(shared.capture_standing_town_return_anchor(&player.identity, selection).is_none());
    assert!(shared.freeze_solo_standing_return(&player.identity, selection, INSTANCE, &snapshot).is_err());
    (player, receiver, snapshot)
}

#[tokio::test]
async fn matching_denial_and_exact_consumption_only_allow_a_fresh_spawn() {
    let (player, mut receiver, snapshot) = denied_fixture(denial()).await;
    let shared = &player.shared;
    let selection = shared.account.ready_selection_ref_for_session(SID).unwrap();
    reject_retry(&player, &mut receiver, snapshot.clone(), 13).await;
    for (latest, accepted, scene_id, standing) in [
        (12, 11, 1501, Some(11)), // attempt not consumed
        (14, 11, 1501, Some(11)), // a different attempt is latest
        (13, 10, 1501, Some(10)), // unrelated accepted entry
        (13, 13, 1501, Some(13)), // contradicts explicit rejection
        (13, 11, 1502, Some(11)),
        (13, 11, 1501, None),
    ] {
        let mut evidence = snapshot.clone();
        evidence.enter_ids = vec![latest];
        evidence.accepted_enter_ids = vec![accepted];
        evidence.standing_enter_id = standing;
        evidence.scene_id = Some(scene_id);
        reject_retry(&player, &mut receiver, evidence, 15).await;
    }
    let call = player.handle_enter_scene_with_standing(request(15), true);
    let replies = async {
        let query = original_query(&mut receiver).await;
        reply_from_town(&shared.session, query, snapshot.into());
        let (serial, req) = spawn_request(&mut receiver).await;
        assert_eq!(req.enter_id, 15);
        let state = shared.domain.town.town_sessions.lock().unwrap()[&SID];
        assert!(!state.has_standing());
        assert!(state.pending_spawn().unwrap().accepted_before_rejection.is_none());
        reply_from_town(&shared.session, serial, confirmed(req, INSTANCE).into());
        let (bind, message) = next_request_to_town_instance(&mut receiver, INSTANCE as i32).await;
        assert!(matches!(message, MessageType::GatewayInternalBindServiceReq(_)));
        assert!(shared.capture_standing_town_return_anchor(&player.identity, selection).is_none());
        reply_bind(&player, bind.serial, 0);
    };
    let (resp, ()) = tokio::join!(call, replies);
    assert_eq!((resp.code, resp.enter_id), (0, 15));
    let anchor = shared.capture_standing_town_return_anchor(&player.identity, selection).unwrap();
    assert_eq!(anchor.binding().accepted_enter_id.get(), 15);
}

#[tokio::test]
async fn old_standing_and_consumption_are_insufficient_without_exact_timely_denial() {
    let malformed: [fn(&mut TownEnterStandingSceneResp); 5] = [
        |resp| resp.entry.as_mut().unwrap().enter_id = 12,
        |resp| resp.entry.as_mut().unwrap().town_instance_id += 1,
        |resp| resp.entry.as_mut().unwrap().code = 403,
        |resp| resp.scene_id = Some(1501),
        |resp| resp.entry.as_mut().unwrap().scene = Some(scene(MAP)),
    ];
    for change in malformed {
        let mut response = denial();
        change(&mut response);
        let (player, mut receiver, snapshot) = denied_fixture(response).await;
        reject_retry(&player, &mut receiver, snapshot, 15).await;
    }
    let (player, mut receiver, mut snapshot, serial) = pending_fixture(Failure::LostTown).await;
    snapshot.enter_ids = vec![13];
    snapshot.accepted_enter_ids = vec![11];
    snapshot.standing_enter_id = Some(11);
    reject_retry(&player, &mut receiver, snapshot.clone(), 15).await;
    reply_from_town(&player.shared.session, serial, denial().into());
    reject_retry(&player, &mut receiver, snapshot, 16).await;
}

#[tokio::test]
async fn confirmed_denial_is_not_transferable_to_a_new_party_revision() {
    let (player, mut receiver, snapshot) = denied_fixture(denial()).await;
    {
        let mut authority = player.shared.domain.party.party_authority.lock().unwrap();
        let id = authority.party_for(PLAYER).unwrap().party_id;
        authority.set_in_dungeon(id, PLAYER, true).unwrap();
        authority.set_in_dungeon(id, PLAYER, false).unwrap();
    }
    reject_retry(&player, &mut receiver, snapshot, 15).await;
}

#[tokio::test]
async fn pending_spawn_rejects_old_ids_unrelated_accepted_entries_and_scene_changes() {
    let (player, mut receiver, snapshot, _) = pending_fixture(Failure::LostTown).await;
    for id in [11, 13, 14] {
        reject_retry(&player, &mut receiver, snapshot.clone(), id).await;
    }
    for (accepted, standing, scene_id) in [
        (11, Some(11), Some(1501)),
        (14, Some(14), Some(1501)),
        (13, None, Some(1501)),
        (13, Some(13), Some(1502)),
        (13, Some(13), None),
    ] {
        let mut evidence = snapshot.clone();
        evidence.accepted_enter_ids = vec![accepted];
        evidence.standing_enter_id = standing;
        evidence.scene_id = scene_id;
        reject_retry(&player, &mut receiver, evidence, 15).await;
    }
    player.shared.domain.town.bind_town_session(SID, INSTANCE);
    reject_retry(&player, &mut receiver, snapshot, 15).await;
}

#[tokio::test]
async fn pending_spawn_does_not_fall_back_on_map_change_or_party_dissolution() {
    let (player, mut receiver, _, _) = pending_fixture(Failure::LostBind).await;
    let other = EnterSceneReq { map_id: 42, ..request(15) };
    assert_eq!(player.handle_enter_scene_with_standing(other, true).await.code, 409);
    player.shared.domain.party.party_authority.lock().unwrap().remove_member(PLAYER).unwrap();
    assert_eq!(player.handle_enter_scene_with_standing(request(15), true).await.code, 409);
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn pending_spawn_is_scoped_to_original_party_revision_selection_and_epoch() {
    enum Change { Party, Revision, Selection, Epoch }
    for change in [Change::Party, Change::Revision, Change::Selection, Change::Epoch] {
        let (player, mut receiver, snapshot, _) = pending_fixture(Failure::RejectedBind).await;
        let shared = &player.shared;
        let party = shared.domain.party.party_for_player(PLAYER).unwrap();
        match change {
            Change::Party => {
                let mut authority = shared.domain.party.party_authority.lock().unwrap();
                authority.remove_member(PLAYER).unwrap();
                authority.create(party.name, party.members[0].clone()).unwrap();
            }
            Change::Revision => {
                let mut authority = shared.domain.party.party_authority.lock().unwrap();
                authority.set_in_dungeon(party.party_id, PLAYER, true).unwrap();
                authority.set_in_dungeon(party.party_id, PLAYER, false).unwrap();
            }
            Change::Selection => {
                let character = shared.account.character_for_session(SID).unwrap();
                shared.account.seed_selection_for_test(PLAYER, SID, (*character).clone());
            }
            Change::Epoch => shared.on_server_online(SERVICE_ID_TOWN, INSTANCE),
        }
        reject_retry(&player, &mut receiver, snapshot, 15).await;
    }
}
