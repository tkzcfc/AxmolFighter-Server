use super::*;

#[tokio::test]
async fn party_presence_commit_rejects_stale_session_or_town_snapshot() {
    let shared = test_shared();
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(100, 7);
    shared.domain.town.bind_town_session(7, 3);
    let presence = PartyPresence {
        participants: vec![(100, 7)],
        town_instance_id: 3,
    };
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(100, 8);
    assert_eq!(
        shared.create_party("A".into(), party_member(100), &presence),
        Err(PartyError::InactiveSession)
    );
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(100, 7);
    shared.domain.town.clear_town_session(7);
    assert_eq!(
        shared.create_party("A".into(), party_member(100), &presence),
        Err(PartyError::NotInTown)
    );
}

#[tokio::test]
async fn client_disconnect_preserves_ordered_offline_slot_and_hands_off_captain() {
    let shared = test_shared();
    add_two_player_party(&shared);
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .extend([(100, 7), (200, 8)]);

    shared.on_session_offline(7);

    let retained = shared.domain.party.party_for_player(100).unwrap();
    assert_eq!(retained.leader_player_id, 200);
    assert_eq!(
        retained
            .members
            .iter()
            .map(|member| member.player_id)
            .collect::<Vec<_>>(),
        vec![100, 200]
    );
    assert_eq!(retained.member_info()[0].slot, 0);
    assert!(!retained.member_info()[0].online);
    let remaining = shared.domain.party.party_for_player(200).unwrap();
    assert_eq!(remaining.leader_player_id, 200);
    assert_eq!(remaining.members.len(), 2);
    assert_eq!(shared.account.session_for_player(100), None);
}

#[tokio::test]
async fn party_dungeon_disconnect_clears_only_that_members_rejoin_index() {
    let shared = test_shared();
    add_two_player_party(&shared);
    let party = shared.domain.party.party_for_player(100).unwrap();
    let party = shared.set_party_dungeon(party.party_id, 100, true).unwrap();
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .extend([(100, 7), (200, 8)]);
    shared.domain.battle.register_battle(
        71,
        BattleRecord {
            battle_instance_id: 4,
            player_ids: vec![100, 200],
        },
    );
    shared
        .domain
        .battle
        .bind_player_battle(100, battle(71, 4, 1100));
    shared
        .domain
        .battle
        .bind_player_battle(200, battle(71, 4, 1200));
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
                    enter_id: 5,
                    return_enter_id: 6,
                    standing_return: None,
                    scene: Default::default(),
                    movement: Default::default(),
                },
                PartyDungeonMemberReturn {
                    player_id: 200,
                    session_id: 8,
                    town_instance_id: 3,
                    enter_id: 9,
                    return_enter_id: 10,
                    standing_return: None,
                    scene: Default::default(),
                    movement: Default::default(),
                },
            ],
        })
        .unwrap();
    shared.on_session_offline(7);
    assert_eq!(shared.domain.battle.active_battle_for_player(100), None);
    assert_eq!(
        shared.domain.battle.active_battle_for_player(200),
        Some(battle(71, 4, 1200))
    );
    let retained = shared.domain.party.party_for_player(100).unwrap();
    assert_eq!(retained.leader_player_id, 200);
    assert_eq!(retained.members.len(), 2);
    assert!(!retained.members[0].online);
    let retained = shared.domain.party.party_for_player(200).unwrap();
    assert_eq!(retained.leader_player_id, 200);
    assert!(shared.domain.party.party_dungeon(71).is_some());

    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(200, 9);
    shared
        .domain
        .battle
        .bind_player_battle(200, battle(88, 9, 1888));
    shared.clear_session_runtime_state(8);
    assert_eq!(
        shared.domain.battle.active_battle_for_player(200),
        Some(battle(88, 9, 1888))
    );
}

#[tokio::test]
async fn duel_disconnect_keeps_rejoin_index_and_stale_old_session_cannot_clear_replacement() {
    let shared = test_shared();
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(100, 9);
    shared
        .domain
        .battle
        .bind_player_battle(100, battle(90, 2, 1900));
    shared.clear_session_runtime_state(7);
    assert_eq!(
        shared.domain.battle.active_battle_for_player(100),
        Some(battle(90, 2, 1900))
    );
    shared.on_session_offline(7);
    assert_eq!(
        shared.domain.battle.active_battle_for_player(100),
        Some(battle(90, 2, 1900))
    );
}

#[tokio::test]
async fn old_session_cleanup_preserves_replacement_party_battle_index() {
    let shared = test_shared();
    add_two_player_party(&shared);
    let party = shared.domain.party.party_for_player(100).unwrap();
    let party = shared.set_party_dungeon(party.party_id, 100, true).unwrap();
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .extend([(100, 9), (200, 8)]);
    shared
        .domain
        .battle
        .bind_player_battle(100, battle(71, 4, 1100));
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
            members: vec![PartyDungeonMemberReturn {
                player_id: 100,
                session_id: 7,
                town_instance_id: 3,
                enter_id: 5,
                return_enter_id: 6,
                standing_return: None,
                scene: Default::default(),
                movement: Default::default(),
            }],
        })
        .unwrap();
    shared.clear_session_runtime_state(7);
    assert_eq!(shared.domain.battle.active_battle_for_player(100), None);
    shared
        .domain
        .battle
        .bind_player_battle(100, battle(88, 9, 1888));
    shared.clear_session_runtime_state(7);
    assert_eq!(
        shared.domain.battle.active_battle_for_player(100),
        Some(battle(88, 9, 1888))
    );
}

#[tokio::test]
async fn town_instance_loss_keeps_party_membership_for_online_sessions() {
    let shared = test_shared();
    add_two_player_party(&shared);
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .extend([(100, 7), (200, 8)]);
    shared.domain.town.bind_town_session(7, 3);
    shared.domain.town.bind_town_session(8, 3);

    shared.handle_town_server_offline(3);

    let party = shared.domain.party.party_for_player(100).unwrap();
    assert_eq!(party.members.len(), 2);
    assert_eq!(shared.domain.party.party_for_player(200), Some(party));
    assert_eq!(shared.domain.town.town_instance_for_session(7), None);
    assert_eq!(shared.domain.town.town_instance_for_session(8), None);
}

#[tokio::test]
async fn party_action_results_emit_after_commit_once_with_opaque_ids() {
    use backend_framework::codec::try_extract_frame;
    use bytes::BytesMut;
    use protocol::message_map::decode_message;

    for accepted in [false, true] {
        for joining in [false, true] {
            let shared = test_shared();
            shared
                .account
                .account_sessions
                .lock()
                .unwrap()
                .extend([(100, 7), (200, 8)]);
            shared.domain.town.bind_town_session(7, 3);
            shared.domain.town.bind_town_session(8, 3);
            let presence = PartyPresence {
                participants: vec![(100, 7), (200, 8)],
                town_instance_id: 3,
            };
            let now = Instant::now();
            let party = shared
                .domain
                .party
                .party_authority
                .lock()
                .unwrap()
                .create("Party".into(), party_member(100))
                .unwrap();
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            shared.session.set_gateway_tx(sender);
            let (action_id, recipient, actor, kind) = if joining {
                let request = shared
                    .domain
                    .party
                    .party_authority
                    .lock()
                    .unwrap()
                    .request_join(party.party_id, 200, now)
                    .unwrap();
                assert!(
                    shared
                        .respond_party_join(
                            999,
                            request,
                            100,
                            accepted,
                            party_member(200),
                            None,
                            now
                        )
                        .is_err()
                );
                assert!(receiver.try_recv().is_err());
                shared
                    .respond_party_join(
                        7,
                        request,
                        100,
                        accepted,
                        party_member(200),
                        accepted.then_some(&presence),
                        now,
                    )
                    .unwrap();
                assert!(
                    shared
                        .respond_party_join(
                            7,
                            request,
                            100,
                            accepted,
                            party_member(200),
                            accepted.then_some(&presence),
                            now
                        )
                        .is_err()
                );
                (
                    request.request_id,
                    8,
                    party_member(100),
                    protocol::game::PartyActionKind::PartyActionJoinRequest,
                )
            } else {
                let invite = shared
                    .domain
                    .party
                    .party_authority
                    .lock()
                    .unwrap()
                    .invite(100, 200, now)
                    .unwrap();
                assert!(
                    shared
                        .respond_party_invitation(
                            999,
                            invite,
                            invite.invitation_id,
                            accepted,
                            party_member(200),
                            &party,
                            None,
                            now
                        )
                        .is_err()
                );
                assert!(receiver.try_recv().is_err());
                shared
                    .respond_party_invitation(
                        8,
                        invite,
                        invite.invitation_id,
                        accepted,
                        party_member(200),
                        &party,
                        accepted.then_some(&presence),
                        now,
                    )
                    .unwrap();
                assert!(
                    shared
                        .respond_party_invitation(
                            8,
                            invite,
                            invite.invitation_id,
                            accepted,
                            party_member(200),
                            &party,
                            accepted.then_some(&presence),
                            now
                        )
                        .is_err()
                );
                (
                    invite.invitation_id,
                    7,
                    party_member(200),
                    protocol::game::PartyActionKind::PartyActionInvite,
                )
            };
            let mut results = 0;
            while let Ok(data) = receiver.try_recv() {
                let frame = try_extract_frame(&mut BytesMut::from(data.as_ref()))
                    .unwrap()
                    .unwrap();
                if let MessageType::GamePartyActionResultPush(push) =
                    decode_message(frame.msg_id as u32, &frame.payload).unwrap()
                {
                    results += 1;
                    assert_eq!(frame.msg_id, 1425);
                    assert_eq!(frame.serial, 0);
                    assert_eq!(frame.session_id, recipient);
                    assert_eq!(push.party_id, party.party_id);
                    assert_eq!(push.action_id, action_id);
                    assert_eq!(push.kind, kind as i32);
                    assert_eq!(push.actor_player_id, actor.player_id);
                    assert_eq!(push.actor_name, actor.name);
                    assert_eq!(push.accepted, accepted);
                }
            }
            assert_eq!(results, 1);
        }
    }
}
