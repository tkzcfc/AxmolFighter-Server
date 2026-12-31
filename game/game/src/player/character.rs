use super::PlayerSessionDelegate;
use backend_framework::codec::{BACKEND_HEADER_SIZE, MAX_PACKET_SIZE};
use prost::Message;

mod create;
mod finish_prologue;
mod read_selected;
mod roster;
mod select;

pub(crate) use create::prologue;

pub(crate) fn response_fits(message: &impl Message) -> bool {
    message.encoded_len() <= MAX_PACKET_SIZE as usize - BACKEND_HEADER_SIZE
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::Arc;

    use backend_framework::codec::{BackendFrame, encode_frame, try_extract_frame};
    use backend_framework::connection_identity::ConnectionIdentity;
    use backend_framework::delegate::BackendDelegate;
    use backend_framework::service_id::{SERVICE_ID_BATTLE, SERVICE_ID_GAME};
    use backend_framework::session::BackendSession;
    use backend_framework::session_delegate::SessionDelegate;
    use backend_framework::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};
    use bytes::BytesMut;
    use protocol::battle_internal::BattleRejoinResp;
    use protocol::gateway_internal::{BindServiceResp, ForwardToServerReq, UnbindServiceResp};
    use protocol::message_map::{MessageType, decode_message, encode_message};
    use sqlx::postgres::PgPoolOptions;

    use super::*;
    use crate::account::SelectedCharacter;
    use crate::domain::battle::{ActivePlayerBattle, BattleRecord};
    use crate::domain::party::{PartyMember, PartyPresence};
    use crate::domain::rejoin::RejoinOutcome;
    use crate::domain::rejoin::resolve_select_character;
    use crate::game_shared::GameShared;
    use protocol::game::*;
    use protocol::types::*;

    async fn delegate() -> Arc<PlayerSessionDelegate> {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://test:test@127.0.0.1/test")
            .unwrap();
        // A missed boundary check returns PoolClosed immediately; these tests never open a DB connection.
        pool.close().await;
        let shared = GameShared::new(
            pool,
            Arc::new(crate::tables::tests::sample_tables()),
            BackendSession::new(SERVICE_ID_GAME, 1),
        );
        let (identity, owner) = ConnectionIdentity::issue_owned(42);
        let delegate = PlayerSessionDelegate::new(42, shared, identity);
        delegate.bind_fixture_identity(owner);
        let delegate = Arc::new(delegate);
        *delegate.account_id.lock().unwrap() = Some(100);
        delegate
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 42);
        delegate.shared.account.seed_selection_for_test(
            100,
            42,
            SelectedCharacter::for_test(character(11)),
        );
        delegate
    }

    fn character(character_id: i64) -> CharacterInfo {
        CharacterInfo {
            character_id,
            active_pet_id: Some(0),
            current_weapon_id: Some(0),
            profession_id: 1,
            class_id: 1,
            name: format!("Character{character_id}"),
            ..Default::default()
        }
    }

    fn snapshot(id: i64) -> CharacterSnapshot {
        CharacterSnapshot {
            player_id: 100,
            character: Some(character(id)),
            inventory: Some(InventoryInfo::default()),
            prologue: Some(prologue::PrologueMark::NotApplicable.into()),
            profession_skill_authorization: Some(ProfessionSkillAuthorization::default()),
        }
    }

    fn commit(delegate: &PlayerSessionDelegate, id: i64) -> SelectCharacterResp {
        let expected = delegate.shared.account.selection_ref_for_session(42);
        delegate.finish_select_character(100, id, expected, snapshot(id), None)
    }

    fn group(delegate: &PlayerSessionDelegate) -> crate::domain::party::PartySnapshot {
        delegate.shared.domain.town.bind_town_session(42, 7);
        delegate
            .shared
            .create_party(
                "Party".to_string(),
                PartyMember {
                    player_id: 100,
                    character_id: 11,
                    name: "Alice".to_string(),
                    class_id: 1,
                    profession_id: 0,
                    level: 10,
                    online: true,
                },
                &PartyPresence {
                    participants: vec![(100, 42)],
                    town_instance_id: 7,
                },
            )
            .unwrap()
    }

    fn request(character_id: i64) -> SelectCharacterReq {
        SelectCharacterReq { character_id }
    }

    async fn retained_captain() -> Arc<PlayerSessionDelegate> {
        let delegate = delegate().await;
        let party = group(&delegate);
        let shared = &delegate.shared;
        shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(200, 43);
        shared.domain.town.bind_town_session(43, 7);
        shared
            .account
            .seed_selection_for_test(200, 43, SelectedCharacter::for_test(character(22)));
        let presence = PartyPresence {
            participants: vec![(100, 42), (200, 43)],
            town_instance_id: 7,
        };
        let invite = shared
            .invite_to_party(
                party.members[0].clone(),
                200,
                &party,
                &presence,
                std::time::Instant::now(),
            )
            .unwrap();
        shared
            .respond_party_invitation(
                43,
                invite,
                invite.invitation_id,
                true,
                PartyMember {
                    player_id: 200,
                    character_id: 22,
                    name: "Character22".into(),
                    class_id: 1,
                    profession_id: 0,
                    level: 0,
                    online: true,
                },
                &party,
                Some(&presence),
                std::time::Instant::now(),
            )
            .unwrap();
        shared.on_session_offline(42);
        shared.bind_account(42, 100).await;
        delegate.shared.account.clear_selection(42);
        delegate
    }

    // The database-backed loading stage cannot succeed with this closed-pool
    // fixture; exercise the exact production selection commit and response path.
    #[tokio::test]
    async fn retained_selection_returns_online_snapshot_without_reclaiming_captaincy() {
        let delegate = retained_captain().await;
        let offline = delegate.shared.domain.party.party_for_player(100).unwrap();
        assert!(!offline.members[0].online);
        assert_eq!(offline.leader_player_id, 200);
        let response = commit(&delegate, 11);
        assert_eq!(response.code, 0);
        let current = delegate.shared.domain.party.party_for_player(100).unwrap();
        assert!(current.members[0].online);
        assert!(current.revision > offline.revision);
        assert_eq!(current.leader_player_id, 200);
        assert_eq!(response.party, Some(current.to_info()));
        assert_eq!(response.snapshot, Some(snapshot(11)));
        assert_eq!(
            delegate
                .shared
                .account
                .character_for_session(42)
                .map(|s| s.character.clone()),
            Some(character(11))
        );
    }

    #[tokio::test]
    async fn retained_selection_commit_rejects_wrong_character_and_replaced_session() {
        let delegate = retained_captain().await;
        let offline = delegate.shared.domain.party.party_for_player(100).unwrap();
        let response = commit(&delegate, 22);
        assert_eq!(response.code, 409);
        assert!(response.party.is_none());
        delegate
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 99);
        let response = commit(&delegate, 11);
        assert_eq!(response.code, 401);
        assert!(response.party.is_none());
        assert_eq!(
            delegate.shared.domain.party.party_for_player(100),
            Some(offline)
        );
        assert!(delegate.selected_character().is_none());
    }

    #[tokio::test]
    async fn ordinary_selection_rejects_different_actual_character_and_stale_revision() {
        let delegate = delegate().await;
        let expected = delegate.shared.account.selection_ref_for_session(42);
        let response = delegate.finish_select_character(100, 11, expected, snapshot(22), None);
        assert_eq!(response.result, SelectionResult::Rejected as i32);
        assert!(
            response.snapshot.is_none() && response.rejoin.is_none() && response.party.is_none()
        );
        assert_eq!(
            delegate.shared.account.selection_ref_for_session(42),
            expected
        );
        for id in [11, 22, 11] {
            let response = commit(&delegate, id);
            assert_eq!(response.result, SelectionResult::Enter as i32);
            assert_eq!(response.snapshot, Some(snapshot(id)));
            assert!(response.party.is_none() && response.rejoin.is_none());
        }
        let latest = delegate.shared.account.selection_ref_for_session(42);
        assert_ne!(latest, expected);
        let response = delegate.finish_select_character(100, 22, expected, snapshot(22), None);
        assert_eq!(response.result, SelectionResult::ResyncRequired as i32);
        assert_eq!(
            delegate.shared.account.selection_ref_for_session(42),
            latest
        );
    }

    #[tokio::test]
    async fn read_selected_rejects_unbound_wrong_or_replaced_character_without_mutation() {
        let delegate = delegate().await;
        let party = group(&delegate);
        let account = &delegate.shared.account;
        let expected = account.selection_ref_for_session(42);
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        delegate.shared.session.set_gateway_tx(sender);
        let read = |character_id| {
            delegate.handle_read_selected_character(ReadSelectedCharacterReq { character_id })
        };
        for (id, code) in [(0, 409), (22, 409), (11, -1)] {
            let response = read(id).await;
            assert_eq!(response.code, code);
            assert!(response.snapshot.is_none());
            assert_eq!(account.selection_ref_for_session(42), expected);
        }
        assert!(
            account
                .selections
                .lock()
                .unwrap()
                .require_reload(expected.unwrap())
        );
        // 仅当前角色可得知必须重登。封存期间也不能把其他角色当成当前角色。
        for (id, code) in [(11, 412), (22, 409), (0, 409)] {
            let response = read(id).await;
            assert_eq!(response.code, code);
            assert!(response.snapshot.is_none());
        }
        assert_eq!(
            delegate.handle_select_character(request(11)).await.result,
            SelectionResult::ResyncRequired as i32
        );
        assert_eq!(account.selection_ref_for_session(42), expected);
        assert!(account.character_for_session(42).is_none());
        account.clear_selection(42);
        assert_eq!(read(11).await.code, 409);
        account.account_sessions.lock().unwrap().insert(100, 99);
        assert_eq!(read(11).await.code, 401);
        assert_eq!(
            delegate.shared.domain.party.party_for_player(100),
            Some(party)
        );
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn too_large_selection_does_not_publish_character_or_party() {
        let delegate = retained_captain().await;
        let offline = delegate.shared.domain.party.party_for_player(100);
        let mut next = snapshot(11);
        next.inventory.as_mut().unwrap().items = vec![
            ItemInfo {
                id: 1,
                config_id: 1,
                count: 1
            };
            MAX_PACKET_SIZE as usize / 8 + 1
        ];
        let resp = delegate.finish_select_character(100, 11, None, next, None);
        assert_eq!(resp.result, SelectionResult::Rejected as i32);
        assert!(resp.snapshot.is_none() && resp.party.is_none());
        assert!(delegate.selected_character().is_none());
        assert_eq!(delegate.shared.domain.party.party_for_player(100), offline);
    }

    /// 仅在测试快照内用名字填充编码长度，免去在事务夹具中写入十万条背包行。
    pub(in crate::player) fn full_party_snapshot(
        mut response: SelectCharacterResp,
    ) -> CharacterSnapshot {
        assert_eq!(response.code, 0);
        assert!(response.party.is_some());
        let limit = MAX_PACKET_SIZE as usize - BACKEND_HEADER_SIZE;
        let set_name = |response: &mut SelectCharacterResp, length| {
            let snapshot = response.snapshot.as_mut().unwrap();
            snapshot.character.as_mut().unwrap().name = "x".repeat(length);
        };
        set_name(&mut response, limit);
        let overhead = response.encoded_len() - limit;
        set_name(&mut response, limit - overhead);
        assert_eq!(response.encoded_len(), limit);
        response.snapshot.unwrap()
    }

    #[tokio::test]
    async fn write_preview_includes_retained_party_and_accepts_exact_frame_limit() {
        let p = retained_captain().await;
        let full = full_party_snapshot(commit(&p, 11));
        let (key, selected) = p.ready_selection().unwrap();
        let party = p.shared.domain.party.party_for_player(100);
        let name = full.character.unwrap().name;
        p.validate_selection_after_write(key, &selected, |next| {
            next.character.name.clone_from(&name);
        })
        .unwrap();
        let overflow = p
            .validate_selection_after_write(key, &selected, |next| {
                next.character.name = name;
                next.character.name.push('x');
            })
            .unwrap_err();
        assert_eq!(overflow.0, 413);
        let mut other = key;
        other.character_id = 22;
        assert_eq!(
            p.validate_selection_after_write(other, &selected, |_| {})
                .unwrap_err()
                .0,
            409
        );
        let (current, confirmed) = p.ready_selection().unwrap();
        assert_eq!(current, key);
        assert!(Arc::ptr_eq(&confirmed, &selected));
        assert_eq!(p.shared.domain.party.party_for_player(100), party);
    }

    #[test]
    fn frame_check_includes_backend_header_and_envelope() {
        let mut read = ReadSelectedCharacterResp {
            snapshot: Some(snapshot(11)),
            ..Default::default()
        };
        let max = MAX_PACKET_SIZE as usize - BACKEND_HEADER_SIZE;
        let name = &mut read
            .snapshot
            .as_mut()
            .unwrap()
            .character
            .as_mut()
            .unwrap()
            .name;
        *name = "a".repeat(max);
        let extra = read.encoded_len() - max;
        read.snapshot
            .as_mut()
            .unwrap()
            .character
            .as_mut()
            .unwrap()
            .name
            .truncate(max - extra);
        assert_eq!(read.encoded_len(), max);
        assert!(response_fits(&read));
        read.snapshot
            .as_mut()
            .unwrap()
            .character
            .as_mut()
            .unwrap()
            .name
            .push('b');
        assert!(!response_fits(&read));
    }

    #[tokio::test]
    async fn grouped_character_switch_is_rejected_before_database_access() {
        let delegate = delegate().await;
        let party = group(&delegate);
        let response = delegate.handle_select_character(request(22)).await;
        assert_eq!(response.code, 409);
        assert_eq!(
            response.message,
            "leave the party before switching character"
        );
        assert!(
            response.result == SelectionResult::Rejected as i32
                && response.snapshot.is_none()
                && response.rejoin.is_none()
        );
        assert_eq!(
            delegate.selected_character().map(|s| s.character.clone()),
            Some(character(11))
        );
        assert_eq!(
            delegate
                .shared
                .account
                .character_for_session(42)
                .map(|s| s.character.clone()),
            Some(character(11))
        );
        assert_eq!(
            delegate.shared.domain.party.party_for_player(100),
            Some(party)
        );
    }

    #[tokio::test]
    async fn grouped_reconnect_without_cache_allows_only_the_retained_character() {
        let delegate = delegate().await;
        let party = group(&delegate);
        delegate.shared.account.clear_selection(42);

        assert_eq!(delegate.validate_party_character_selection(100, 11), Ok(()));
        assert_eq!(
            delegate.validate_party_character_selection(100, 22),
            Err((409, "leave the party before switching character"))
        );

        let same_character = delegate.handle_select_character(request(11)).await;
        assert_eq!(
            (same_character.code, same_character.message.as_str()),
            (-1, "internal server error")
        );
        let different_character = delegate.handle_select_character(request(22)).await;
        assert_eq!(
            (
                different_character.code,
                different_character.message.as_str()
            ),
            (409, "leave the party before switching character")
        );
        assert!(delegate.selected_character().is_none());
        assert_eq!(
            delegate.shared.domain.party.party_for_player(100),
            Some(party)
        );
    }

    #[tokio::test]
    async fn grouped_same_character_passes_the_boundary_and_reaches_the_closed_pool() {
        let delegate = delegate().await;
        let party = group(&delegate);
        assert_eq!(delegate.validate_party_character_selection(100, 11), Ok(()));
        let response = delegate.handle_select_character(request(11)).await;
        assert_eq!(
            (response.code, response.message.as_str()),
            (-1, "internal server error")
        );
        assert_eq!(
            delegate.selected_character().map(|s| s.character.clone()),
            Some(character(11))
        );
        assert_eq!(
            delegate
                .shared
                .account
                .character_for_session(42)
                .map(|s| s.character.clone()),
            Some(character(11))
        );
        assert_eq!(
            delegate.shared.domain.party.party_for_player(100),
            Some(party)
        );
    }

    #[tokio::test]
    async fn selection_requires_the_original_live_account_session_before_database_access() {
        let delegate = delegate().await;
        let party = group(&delegate);
        delegate
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 99);
        delegate.shared.account.seed_selection_for_test(
            100,
            99,
            SelectedCharacter::for_test(character(33)),
        );
        assert_eq!(
            delegate.handle_select_character(request(11)).await.code,
            401
        );
        delegate.shared.account.clear_selection(42);
        assert_eq!(
            delegate.validate_party_character_selection(100, 11),
            Err((401, "session is no longer active"))
        );
        assert_eq!(
            delegate
                .shared
                .account
                .character_for_session(99)
                .map(|s| s.character.clone()),
            Some(character(33))
        );
        assert_eq!(
            delegate.shared.domain.party.party_for_player(100),
            Some(party.clone())
        );

        *delegate.account_id.lock().unwrap() = None;
        assert_eq!(
            delegate.handle_select_character(request(11)).await.code,
            401
        );
        *delegate.account_id.lock().unwrap() = Some(200);
        delegate
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 42);
        assert_eq!(
            delegate.validate_party_character_selection(100, 11),
            Err((401, "session is no longer active"))
        );
        assert_eq!(
            delegate.shared.domain.party.party_for_player(100),
            Some(party)
        );
    }

    #[tokio::test]
    async fn selection_transition_contention_is_rejected_before_database_access() {
        let delegate = delegate().await;
        let guard = delegate.shared.account.try_begin_transition(&[42]).unwrap();
        let response = delegate.handle_select_character(request(22)).await;
        assert_eq!(
            (response.code, response.message.as_str()),
            (409, "scene transition in progress")
        );
        assert_eq!(
            delegate.selected_character().map(|s| s.character.clone()),
            Some(character(11))
        );
        drop(guard);
        assert!(
            delegate
                .shared
                .account
                .try_begin_transition(&[42])
                .is_some()
        );
    }

    #[tokio::test]
    async fn selection_cache_confirmation_rejects_a_session_replaced_during_loading() {
        let delegate = delegate().await;
        let expected = delegate.shared.account.selection_ref_for_session(42);
        delegate
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 99);
        delegate.shared.clear_session_runtime_state(42);
        delegate.shared.account.seed_selection_for_test(
            100,
            99,
            SelectedCharacter::for_test(character(33)),
        );
        let stale = delegate.finish_select_character(100, 22, expected, snapshot(22), None);
        assert_eq!(stale.code, 401);
        assert_eq!(stale.result, SelectionResult::ResyncRequired as i32);
        assert!(delegate.selected_character().is_none());
        assert_eq!(
            delegate
                .shared
                .account
                .character_for_session(99)
                .unwrap()
                .character,
            character(33)
        );
        delegate
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 42);
        *delegate.account_id.lock().unwrap() = Some(200);
        assert_eq!(commit(&delegate, 22).code, 401);
        assert!(delegate.selected_character().is_none());
        *delegate.account_id.lock().unwrap() = Some(100);
        assert_eq!(commit(&delegate, 22).code, 0);
        assert_eq!(
            delegate.selected_character().unwrap().character,
            character(22)
        );
        delegate.revoke_identity();
        assert_eq!(commit(&delegate, 11).code, 401);
        assert_eq!(
            delegate
                .shared
                .account
                .character_for_session(42)
                .unwrap()
                .character,
            character(22)
        );
    }

    fn reply_frame(serial: i32, message: MessageType) -> BackendFrame {
        let (id, payload) = encode_message(&message).unwrap();
        BackendFrame {
            cmd: BACKEND_CMD_CONTROL,
            msg_id: id as u16,
            serial: -serial,
            session_id: 0,
            payload: payload.into(),
        }
    }

    #[tokio::test]
    async fn ungrouped_selection_keeps_duel_character_resolution_and_rejoin() {
        let delegate = delegate().await;
        let active = ActivePlayerBattle {
            battle_id: 5,
            battle_instance_id: 3,
            room_id: 30002,
            character_id: 22,
            class_ids: vec![1, 2],
            duel_seat: Some(FrozenDuelSeat {
                player_id: 100,
                character_id: 22,
                slot: Some(0),
                class_id: 1,
                profession_id: 12,
                current_weapon_id: Some(0),
                skill_slots: delegate.shared.tables.complete_hotbar(&[]),
                profession_skill_authorization: Some(ProfessionSkillAuthorization::default()),
                appearance: Some(TownAppearance {
                    class_id: 1,
                    current_weapon_id: Some(0),
                    ..Default::default()
                }),
            }),
        };
        delegate
            .shared
            .domain
            .battle
            .bind_player_battle(100, active.clone());
        delegate.shared.domain.battle.register_battle(
            5,
            BattleRecord {
                battle_instance_id: 3,
                player_ids: vec![100, 200],
            },
        );
        delegate.shared.on_server_online(SERVICE_ID_BATTLE, 3);
        assert_eq!(delegate.validate_party_character_selection(100, 77), Ok(()));
        let (character_id, resolved) = resolve_select_character(
            77,
            delegate.shared.domain.battle.active_battle_for_player(100),
        );
        assert_eq!(character_id, 22);
        assert_eq!(resolved, Some(active.clone()));
        let previous = delegate.shared.account.selection_ref_for_session(42);

        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        delegate.shared.session.set_gateway_tx(sender);
        let running = delegate.clone();
        let task =
            tokio::spawn(async move { running.rejoin_active_battle(100, resolved.unwrap()).await });
        let data = receiver.recv().await.unwrap();
        let bind = try_extract_frame(&mut BytesMut::from(data.as_ref()))
            .unwrap()
            .unwrap();
        let MessageType::GatewayInternalBindServiceReq(request) =
            decode_message(u32::from(bind.msg_id), &bind.payload).unwrap()
        else {
            panic!("expected Battle gateway bind");
        };
        assert_eq!(
            (
                request.session_id,
                request.service_id,
                request.target_instance_id
            ),
            (42, SERVICE_ID_BATTLE, 3)
        );
        delegate.shared.session.handle_control_frame(reply_frame(
            bind.serial,
            BindServiceResp {
                session_id: 42,
                service_id: SERVICE_ID_BATTLE,
                instance_id: 3,
                ..Default::default()
            }
            .into(),
        ));

        let data = receiver.recv().await.unwrap();
        let frame = try_extract_frame(&mut BytesMut::from(data.as_ref()))
            .unwrap()
            .unwrap();
        let MessageType::GatewayInternalForwardToServerReq(forward) =
            decode_message(u32::from(frame.msg_id), &frame.payload).unwrap()
        else {
            panic!("expected forwarded Battle rejoin");
        };
        assert_eq!(
            (forward.target_service_id, forward.target_instance_id),
            (SERVICE_ID_BATTLE, 3)
        );
        let rejoin = try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
            .unwrap()
            .unwrap();
        let MessageType::BattleInternalBattleRejoinReq(request) =
            decode_message(u32::from(rejoin.msg_id), &rejoin.payload).unwrap()
        else {
            panic!("expected Battle rejoin request");
        };
        assert_eq!(
            (request.battle_id, request.player_id, request.session_id),
            (5, 100, 42)
        );
        let response = reply_frame(rejoin.serial, BattleRejoinResp::default().into());
        delegate.shared.session.handle_control_frame(reply_frame(
            0,
            ForwardToServerReq {
                target_service_id: SERVICE_ID_GAME,
                target_instance_id: 1,
                source_service_id: SERVICE_ID_BATTLE,
                source_instance_id: 3,
                payload: encode_frame(
                    BACKEND_CMD_BUSINESS,
                    response.msg_id,
                    response.serial,
                    0,
                    &response.payload,
                )
                .unwrap()
                .to_vec(),
            }
            .into(),
        ));

        let RejoinOutcome::Rejoined(attempt) = task.await.unwrap() else {
            panic!("expected successful duel rejoin");
        };
        assert_eq!(
            delegate.shared.account.selection_ref_for_session(42),
            previous
        );
        assert!(!delegate.shared.domain.battle.session_in_battle(42));
        let response =
            delegate.finish_select_character(100, 77, previous, snapshot(22), Some(attempt));
        assert_eq!(response.result, SelectionResult::DuelRejoin as i32);
        assert_eq!(response.snapshot, Some(snapshot(22)));
        let info = response.rejoin.unwrap();
        assert_eq!(info.seat, active.duel_seat);
        assert_eq!(
            (info.battle_id, info.room_id, info.class_ids),
            (5, 30002, active.class_ids)
        );
        assert_eq!(
            delegate.selected_character().unwrap().character,
            character(22)
        );
        assert!(delegate.shared.domain.battle.session_in_battle(42));
        assert!(receiver.try_recv().is_err());
        let duplicate = delegate
            .handle_select_character(SelectCharacterReq { character_id: 77 })
            .await;
        assert_eq!(duplicate.code, 405);
        assert!(duplicate.rejoin.is_none() && duplicate.snapshot.is_none());
        assert!(receiver.try_recv().is_err());
    }

    fn create_req(class_id: i32, hair_id: i32, clothes_id: i32) -> CreateCharacterReq {
        CreateCharacterReq {
            name: "Hero".to_string(),
            class_id,
            gender: 0,
            hair_id,
            clothes_id,
        }
    }

    #[tokio::test]
    async fn finish_prologue_dispatch_rejects_replaced_session_for_original_character() {
        let delegate = delegate().await;
        delegate
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 99);
        let response = delegate
            .on_client_request(
                FinishPrologueReq {
                    character_id: 11,
                    reason: PrologueFinishReason::Completed.into(),
                }
                .into(),
            )
            .await
            .unwrap();
        let MessageType::GameFinishPrologueResp(response) = response else {
            panic!("expected a dedicated prologue response");
        };
        assert_eq!(response.code, 401);
        assert_eq!(response.character_id, 11);
        assert_eq!(response.commit_status, CommitStatus::Rejected as i32);
        assert_eq!(response.terminal_reason, None);
    }

    #[tokio::test]
    async fn create_and_list_reject_replaced_session_before_database() {
        let delegate = delegate().await;
        delegate
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 99);

        let list = delegate
            .handle_fetch_character_list(FetchCharacterListReq {})
            .await;
        assert_eq!(list.code, 401);
        assert!(list.roster.is_none());

        let created = delegate
            .handle_create_character(create_req(1, 101004, 101002))
            .await;
        assert_eq!(created.code, 401);
        assert!(created.summary.is_none());
        assert_eq!(created.commit_status, CommitStatus::Rejected as i32);
        assert_eq!(created.player_id, 0);
        assert_eq!(
            delegate
                .handle_create_character(create_req(3, 0, 0))
                .await
                .code,
            401
        );
    }

    #[tokio::test]
    async fn create_character_keeps_class_and_look_errors_on_live_session() {
        let delegate = delegate().await;
        assert_eq!(
            delegate
                .handle_create_character(create_req(3, 101004, 101002))
                .await
                .code,
            4
        );
        assert_eq!(
            delegate
                .handle_create_character(create_req(1, 1, 1))
                .await
                .code,
            3
        );

        let list = delegate
            .handle_fetch_character_list(FetchCharacterListReq {})
            .await;
        assert_eq!(
            (list.code, list.message.as_str()),
            (-1, "internal server error")
        );
        let created = delegate
            .handle_create_character(create_req(1, 101004, 101002))
            .await;
        assert_eq!(
            (created.code, created.message.as_str()),
            (-1, "internal server error")
        );

        *delegate.account_id.lock().unwrap() = None;
        assert_eq!(
            delegate
                .handle_fetch_character_list(FetchCharacterListReq {})
                .await
                .code,
            401
        );
        assert_eq!(
            delegate
                .handle_create_character(create_req(1, 101004, 101002))
                .await
                .code,
            401
        );
    }

    #[tokio::test]
    #[ignore = "requires the verified disposable PostgreSQL test controller"]
    async fn duel_selection_verifies_owner_reloads_requested_after_terminal_and_reads_only_current()
    {
        crate::player::pg_test_support::with_schema(3, async |pool| {
            tokio::time::timeout(
                std::time::Duration::from_secs(20),
                exercise_duel_selection(pool),
            )
            .await
            .expect("timed out waiting for duel selection");
        })
        .await;
    }

    async fn exercise_duel_selection(pool: sqlx::PgPool) {
        let player_id: i64 = sqlx::query_scalar(
                "INSERT INTO accounts (account, password_hash) VALUES ('duelselect', 'test_hash') RETURNING id",
            ).fetch_one(&pool).await.unwrap();
        let shared = GameShared::new(
            pool.clone(),
            Arc::new(crate::tables::tests::sixteen_slot_tables()),
            BackendSession::new(SERVICE_ID_GAME, 1),
        );
        let (identity, owner) = ConnectionIdentity::issue_owned(42);
        let delegate = Arc::new(PlayerSessionDelegate::new(42, shared.clone(), identity));
        delegate.bind_fixture_identity(owner);
        *delegate.account_id.lock().unwrap() = Some(player_id);
        shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(player_id, 42);
        let mut ids = Vec::new();
        for name in ["DuelA", "DuelB"] {
            let created = delegate
                .handle_create_character(CreateCharacterReq {
                    name: name.into(),
                    ..create_req(1, 101004, 101002)
                })
                .await;
            assert_eq!(created.code, 0, "{}", created.message);
            ids.push(created.summary.unwrap().character_id);
        }
        let (a, b) = (ids[0], ids[1]);
        let active = ActivePlayerBattle {
            battle_id: 5,
            battle_instance_id: 3,
            room_id: 30002,
            character_id: a,
            class_ids: vec![1, 2],
            duel_seat: Some(FrozenDuelSeat {
                player_id,
                character_id: a,
                slot: Some(0),
                class_id: 1,
                profession_id: 1,
                current_weapon_id: Some(0),
                skill_slots: shared.tables.complete_hotbar(&[]),
                profession_skill_authorization: Some(ProfessionSkillAuthorization::default()),
                appearance: Some(TownAppearance {
                    class_id: 1,
                    current_weapon_id: Some(0),
                    ..Default::default()
                }),
            }),
        };
        shared.on_server_online(SERVICE_ID_BATTLE, 3);
        shared.domain.battle.register_battle(
            5,
            BattleRecord {
                battle_instance_id: 3,
                player_ids: vec![player_id, player_id + 1],
            },
        );
        shared
            .domain
            .battle
            .bind_player_battle(player_id, active.clone());
        let (sender, mut rx) = tokio::sync::mpsc::unbounded_channel();
        shared.session.set_gateway_tx(sender);
        let wrong = delegate.handle_select_character(request(i64::MAX)).await;
        assert_eq!(wrong.code, 2);
        assert!(wrong.snapshot.is_none() && wrong.rejoin.is_none());
        assert!(rx.try_recv().is_err());
        let choose = |id| {
            let player = delegate.clone();
            tokio::spawn(async move { player.handle_select_character(request(id)).await })
        };
        for code in [1, 2, 3, 0] {
            shared
                .domain
                .battle
                .bind_player_battle(player_id, active.clone());
            let task = choose(b);
            let next = |data: bytes::Bytes| {
                try_extract_frame(&mut BytesMut::from(data.as_ref()))
                    .unwrap()
                    .unwrap()
            };
            let bind = next(
                tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            );
            assert!(matches!(
                decode_message(u32::from(bind.msg_id), &bind.payload).unwrap(),
                MessageType::GatewayInternalBindServiceReq(_)
            ));
            shared.session.handle_control_frame(reply_frame(
                bind.serial,
                BindServiceResp {
                    session_id: 42,
                    service_id: SERVICE_ID_BATTLE,
                    instance_id: 3,
                    ..Default::default()
                }
                .into(),
            ));
            let outer = next(rx.recv().await.unwrap());
            let MessageType::GatewayInternalForwardToServerReq(forward) =
                decode_message(u32::from(outer.msg_id), &outer.payload).unwrap()
            else {
                panic!("expected forwarded rejoin")
            };
            let inner = next(forward.payload.into());
            assert!(
                matches!(decode_message(u32::from(inner.msg_id), &inner.payload).unwrap(),MessageType::BattleInternalBattleRejoinReq(x) if x.player_id == player_id && x.battle_id == 5 && x.session_id == 42)
            );
            // 在重入请求在途时改动原请求角色，用于证明终局后确实重读了它。
            sqlx::query("UPDATE characters SET gold = $1 WHERE id = $2")
                .bind(i64::from(100 + code))
                .bind(b)
                .execute(&pool)
                .await
                .unwrap();
            let reply = reply_frame(
                inner.serial,
                BattleRejoinResp {
                    code,
                    ..Default::default()
                }
                .into(),
            );
            shared.session.handle_control_frame(reply_frame(
                0,
                ForwardToServerReq {
                    target_service_id: SERVICE_ID_GAME,
                    target_instance_id: 1,
                    source_service_id: SERVICE_ID_BATTLE,
                    source_instance_id: 3,
                    payload: encode_frame(
                        BACKEND_CMD_BUSINESS,
                        reply.msg_id,
                        reply.serial,
                        0,
                        &reply.payload,
                    )
                    .unwrap()
                    .to_vec(),
                }
                .into(),
            ));
            if code != 0 {
                let unbind = next(rx.recv().await.unwrap());
                assert!(
                    matches!(decode_message(u32::from(unbind.msg_id), &unbind.payload).unwrap(), MessageType::GatewayInternalUnbindServiceReq(req) if req.session_id == 42 && req.service_id == SERVICE_ID_BATTLE)
                );
                shared.session.handle_control_frame(reply_frame(
                    unbind.serial,
                    UnbindServiceResp {
                        session_id: 42,
                        service_id: SERVICE_ID_BATTLE,
                        ..Default::default()
                    }
                    .into(),
                ));
            }
            let selected = task.await.unwrap();
            assert_eq!(selected.code, 0, "{}", selected.message);
            let selected_id = if code == 0 { a } else { b };
            let snapshot = selected.snapshot.unwrap();
            let actual = snapshot.character.as_ref().unwrap();
            assert_eq!(actual.character_id, selected_id);
            if code == 0 {
                assert_eq!(selected.result, SelectionResult::DuelRejoin as i32);
                assert_eq!(selected.rejoin.unwrap().seat, active.duel_seat);
                assert!(shared.domain.battle.session_battle_matches(42, 5, 3));
            } else {
                assert_eq!(selected.result, SelectionResult::Enter as i32);
                assert!(selected.rejoin.is_none());
                assert_eq!(actual.gold, i64::from(100 + code));
                assert!(
                    shared
                        .domain
                        .battle
                        .active_battle_for_player(player_id)
                        .is_none()
                );
            }
            let identity = shared.account.selection_ref_for_session(42);
            let read = delegate
                .handle_read_selected_character(ReadSelectedCharacterReq {
                    character_id: selected_id,
                })
                .await;
            assert_eq!(read.snapshot, Some(snapshot));
            let other = if selected_id == b { a } else { b };
            assert_eq!(
                delegate
                    .handle_read_selected_character(ReadSelectedCharacterReq {
                        character_id: other
                    })
                    .await
                    .code,
                409
            );
            assert_eq!(shared.account.selection_ref_for_session(42), identity);
            assert!(rx.try_recv().is_err());
        }
    }
}
