use super::super::battle_spec::{MAX_HERO_LEVEL, class_ids_by_slot};
use crate::domain::rejoin::resolve_select_character;
use crate::tables::{CharacterClassId, GameTables};
use protocol::types::SkillSlotInfo;
mod duel_start;
use std::sync::Arc;

use backend_framework::codec::{BackendFrame, encode_frame, try_extract_frame};
use backend_framework::connection_identity::ConnectionIdentity;
use backend_framework::service_id::SERVICE_ID_GAME;
use backend_framework::session::BackendSession;
use backend_framework::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};
use bytes::BytesMut;
use protocol::battle_internal::{BattleCancelResp, BattleCreateResp};
use protocol::gateway_internal::{ForwardToServerReq, UnbindServiceResp};
use protocol::message_map::{decode_message, encode_message};
use sqlx::postgres::PgPoolOptions;

use super::*;

fn tables() -> GameTables {
    crate::tables::tests::sample_tables()
}

fn character(id: i64, name: &str, class_id: i32, level: i32) -> SelectedCharacter {
    let tables = tables();
    let profession = tables.base_profession(CharacterClassId(class_id));
    SelectedCharacter::for_test(protocol::types::CharacterInfo {
        active_pet_id: Some(0),
        skill_slots: profession
            .and_then(|id| tables.default_hotbar_full(id))
            .unwrap_or_default(),
        current_weapon_id: Some(0),
        character_id: id,
        name: name.to_string(),
        class_id,
        profession_id: profession.map_or(0, |id| id.0),
        level,
        ..Default::default()
    })
}

fn active(battle_id: u32, character_id: i64) -> ActivePlayerBattle {
    let alice = character(11, "Alice", 2, 42);
    let bob = character(22, "Bob", 4, 37);
    let specs = build_duel_player_specs(&tables(), 7, 100, &alice, 8, 200, &bob).unwrap();
    let seats = freeze_duel_seats(&tables(), &specs).unwrap();
    ActivePlayerBattle {
        duel_seat: Some(
            seats
                .into_iter()
                .find(|seat| seat.character_id == character_id)
                .unwrap(),
        ),
        battle_id,
        battle_instance_id: 1,
        room_id: PVP_DUEL_ROOM_ID,
        character_id,
        class_ids: vec![2, 4],
    }
}

fn pending_duel() -> PendingDuel {
    PendingDuel {
        challenger_session: 7,
        challenger_player_id: 100,
        target_session: 8,
        target_player_id: 200,
        created_at: std::time::Instant::now(),
    }
}

async fn rollback_fixture(player: &PlayerSessionDelegate) {
    let shared = &player.shared;
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .extend([(100, 7), (200, 8)]);
    let start = shared
        .prepare_duel(
            shared.domain.battle.battle_enrollment_epoch(),
            &pending_duel(),
            [active(9, 11), active(9, 22)],
        )
        .unwrap();
    assert!(start.commit_bind(0) && start.commit_bind(1));
    start.rollback(None).await;
}

fn lazy_shared() -> Arc<crate::game_shared::GameShared> {
    crate::game_shared::GameShared::new(
        PgPoolOptions::new()
            .connect_lazy("postgres://test:test@127.0.0.1/test")
            .unwrap(),
        Arc::new(tables()),
        BackendSession::new(SERVICE_ID_GAME, 1),
    )
}

fn login_town_player(
    shared: &Arc<crate::game_shared::GameShared>,
    session_id: u32,
    account_id: i64,
    character: SelectedCharacter,
) -> PlayerSessionDelegate {
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(account_id, session_id);
    shared.domain.town.bind_town_session(session_id, 7);
    shared
        .account
        .seed_selection_for_test(account_id, session_id, character);
    let (identity, owner) = ConnectionIdentity::issue_owned(session_id);
    let player = PlayerSessionDelegate::new(session_id, shared.clone(), identity);
    player.bind_fixture_identity(owner);
    *player.account_id.lock().unwrap() = Some(account_id);
    player
}

fn rpc_response(serial: i32, message: MessageType) -> BackendFrame {
    let (msg_id, payload) = encode_message(&message).unwrap();
    BackendFrame {
        cmd: BACKEND_CMD_CONTROL,
        msg_id: msg_id as u16,
        serial: -serial,
        session_id: 0,
        payload: payload.into(),
    }
}

#[tokio::test]
async fn duel_rollback_cancels_owner_before_unbinding_and_clearing_records() {
    // 成功、不存在、拒绝和错误响应都必须继续清理本地状态。
    let responses = [0, 1, 2, 3, 4]
        .map(|code| MessageType::BattleInternalBattleCancelResp(BattleCancelResp { code }));
    for response in responses
        .into_iter()
        .chain([MessageType::GameDuelRespondResp(DuelRespondResp {
            code: -1,
            message: "unexpected response".to_string(),
        })])
    {
        let shared = lazy_shared();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        shared.session.set_gateway_tx(tx);
        let (identity, owner) = ConnectionIdentity::issue_owned(8);
        let player = PlayerSessionDelegate::new(8, shared.clone(), identity);
        player.bind_fixture_identity(owner);
        let rollback = tokio::spawn(async move {
            rollback_fixture(&player).await;
        });

        let frame = try_extract_frame(&mut BytesMut::from(rx.recv().await.unwrap().as_ref()))
            .unwrap()
            .unwrap();
        let MessageType::GatewayInternalForwardToServerReq(forward) =
            decode_message(frame.msg_id as u32, &frame.payload).unwrap()
        else {
            panic!("expected cancel forwarded to battle server");
        };
        assert_eq!(
            (forward.target_service_id, forward.target_instance_id),
            (SERVICE_ID_BATTLE, 1)
        );
        let cancel = try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
            .unwrap()
            .unwrap();
        assert!(matches!(
            decode_message(cancel.msg_id as u32, &cancel.payload).unwrap(),
            MessageType::BattleInternalBattleCancelReq(req) if req.battle_id == 9
        ));
        assert!(
            shared.domain.battle.session_in_battle(7) && shared.domain.battle.session_in_battle(8)
        );
        assert_eq!(
            shared.domain.battle.active_battle_for_player(100),
            Some(active(9, 11))
        );
        assert!(
            rx.try_recv().is_err(),
            "local rollback waits for cancellation"
        );

        let response = rpc_response(cancel.serial, response);
        let forwarded = MessageType::GatewayInternalForwardToServerReq(ForwardToServerReq {
            target_service_id: SERVICE_ID_GAME,
            target_instance_id: 1,
            source_service_id: SERVICE_ID_BATTLE,
            source_instance_id: 1,
            payload: encode_frame(
                BACKEND_CMD_BUSINESS,
                response.msg_id,
                response.serial,
                0,
                &response.payload,
            )
            .unwrap()
            .to_vec(),
        });
        let mut outer = rpc_response(0, forwarded);
        outer.serial = 0;
        shared.session.handle_control_frame(outer);

        for session_id in [7, 8] {
            let frame = try_extract_frame(&mut BytesMut::from(rx.recv().await.unwrap().as_ref()))
                .unwrap()
                .unwrap();
            assert!(matches!(
                decode_message(frame.msg_id as u32, &frame.payload).unwrap(),
                MessageType::GatewayInternalUnbindServiceReq(req)
                    if req.session_id == session_id && req.service_id == SERVICE_ID_BATTLE
            ));
            shared.session.handle_control_frame(rpc_response(
                frame.serial,
                MessageType::GatewayInternalUnbindServiceResp(UnbindServiceResp {
                    session_id,
                    service_id: SERVICE_ID_BATTLE,
                    code: 0,
                    message: String::new(),
                }),
            ));
        }
        rollback.await.unwrap();
        assert!(
            !shared.domain.battle.session_in_battle(7)
                && !shared.domain.battle.session_in_battle(8)
        );
        assert_eq!(shared.domain.battle.active_battle_for_player(100), None);
        assert_eq!(shared.domain.battle.active_battle_for_player(200), None);
    }
}

#[tokio::test]
async fn duel_rollback_continues_when_cancel_cannot_be_sent() {
    let shared = lazy_shared();
    let (identity, owner) = ConnectionIdentity::issue_owned(8);
    let player = PlayerSessionDelegate::new(8, shared.clone(), identity);
    player.bind_fixture_identity(owner);
    rollback_fixture(&player).await;
    assert!(
        !shared.domain.battle.session_in_battle(7) && !shared.domain.battle.session_in_battle(8)
    );
    assert_eq!(shared.domain.battle.active_battle_for_player(100), None);
    assert_eq!(shared.domain.battle.active_battle_for_player(200), None);
}

#[tokio::test]
async fn duel_invite_rejects_retained_active_during_start_bind_window() {
    let shared = lazy_shared();
    let alice = character(11, "Alice", 2, 42);
    let bob = character(22, "Bob", 4, 37);
    let carol = character(33, "Carol", 2, 40);
    let starter = login_town_player(&shared, 7, 100, alice.clone());
    let target = login_town_player(&shared, 8, 200, bob.clone());
    let third = login_town_player(&shared, 9, 300, carol);

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(tx);
    let _transition = shared.account.try_begin_transition(&[7, 8]).unwrap();

    let specs = build_duel_player_specs(&tables(), 7, 100, &alice, 8, 200, &bob).unwrap();
    let seats = freeze_duel_seats(&tables(), &specs).unwrap();
    let pending = PendingDuel {
        challenger_session: 7,
        challenger_player_id: 100,
        target_session: 8,
        target_player_id: 200,
        created_at: std::time::Instant::now(),
    };
    let continuation = tokio::spawn(async move {
        target
            .continue_duel_battle_after_create(
                &pending,
                seats,
                9,
                target.shared.domain.battle.battle_enrollment_epoch(),
                BattleCreateResp {
                    code: 0,
                    message: String::new(),
                    battle_id: 9,
                    battle_instance_id: 1,
                },
            )
            .await
    });

    let frame = try_extract_frame(&mut BytesMut::from(rx.recv().await.unwrap().as_ref()))
        .unwrap()
        .unwrap();
    assert!(matches!(
        decode_message(frame.msg_id as u32, &frame.payload).unwrap(),
        MessageType::GatewayInternalBindServiceReq(req)
            if req.session_id == 7
                && req.service_id == SERVICE_ID_BATTLE
                && req.target_instance_id == 1
    ));
    assert!(
        shared.domain.town.session_in_town(7)
            && shared.domain.town.session_in_town(8)
            && shared.domain.town.session_in_town(9)
    );
    assert!(
        !shared.domain.battle.session_in_battle(7) && !shared.domain.battle.session_in_battle(8)
    );
    assert_eq!(
        shared.domain.battle.active_battle_for_player(100),
        Some(active(9, 11))
    );
    assert_eq!(
        shared.domain.battle.active_battle_for_player(200),
        Some(active(9, 22))
    );
    assert_eq!(shared.domain.battle.active_battle_for_player(300), None);

    let to_held = third
        .handle_duel_invite(DuelInviteReq {
            target_player_id: 200,
        })
        .await;
    assert_eq!(to_held.code, 405);
    assert_eq!(to_held.message, "player already in battle");
    assert!(!shared.domain.duel.has_pending_duel_from(9));
    assert!(shared.domain.duel.find_pending_duel_for_target(8).is_none());

    let from_held = starter
        .handle_duel_invite(DuelInviteReq {
            target_player_id: 300,
        })
        .await;
    assert_eq!(from_held.code, 405);
    assert_eq!(from_held.message, "player already in battle");
    assert!(!shared.domain.duel.has_pending_duel_from(7));
    assert!(shared.domain.duel.find_pending_duel_for_target(9).is_none());
    assert!(
        rx.try_recv().is_err(),
        "invite must not push while start bind is withheld"
    );

    continuation.abort();
    assert!(continuation.await.unwrap_err().is_cancelled());
    assert!(
        shared
            .domain
            .duel
            .preparing_duels
            .lock()
            .unwrap()
            .is_empty()
    );
    assert_eq!(shared.domain.battle.active_battle_for_player(100), None);
}

#[tokio::test]
async fn duel_invite_pending_pushes_when_both_in_town_without_battle() {
    let shared = lazy_shared();
    let challenger = login_town_player(&shared, 7, 100, character(11, "Alice", 2, 42));
    let _target = login_town_player(&shared, 8, 200, character(22, "Bob", 4, 37));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(tx);

    let resp = challenger
        .handle_duel_invite(DuelInviteReq {
            target_player_id: 200,
        })
        .await;
    assert_eq!(resp.code, 0);
    assert!(resp.message.is_empty());
    assert!(shared.domain.duel.has_pending_duel_from(7));
    let pending = shared
        .domain
        .duel
        .find_pending_duel_for_target(8)
        .expect("pending invite");
    assert_eq!(
        (
            pending.challenger_session,
            pending.challenger_player_id,
            pending.target_session,
            pending.target_player_id
        ),
        (7, 100, 8, 200)
    );

    let frame = try_extract_frame(&mut BytesMut::from(rx.recv().await.unwrap().as_ref()))
        .unwrap()
        .unwrap();
    assert_eq!(frame.session_id, 8);
    assert_eq!(frame.serial, 0);
    assert!(matches!(
        decode_message(frame.msg_id as u32, &frame.payload).unwrap(),
        MessageType::GameDuelInvitePush(push)
            if push.from_player_id == 100
                && push.from_name == "Alice"
                && push.from_class_id == 2
    ));
}

#[tokio::test]
async fn duel_invite_rejects_when_target_has_battle_session_route() {
    let shared = lazy_shared();
    let challenger = login_town_player(&shared, 7, 100, character(11, "Alice", 2, 42));
    let _target = login_town_player(&shared, 8, 200, character(22, "Bob", 4, 37));
    shared.domain.battle.bind_battle_session(8, 9, 1);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(tx);

    let resp = challenger
        .handle_duel_invite(DuelInviteReq {
            target_player_id: 200,
        })
        .await;
    assert_eq!(resp.code, 405);
    assert_eq!(resp.message, "player already in battle");
    assert!(!shared.domain.duel.has_pending_duel_from(7));
    assert!(shared.domain.duel.find_pending_duel_for_target(8).is_none());
    assert!(rx.try_recv().is_err(), "rejected invite must not push");
}

#[test]
fn select_character_without_active_battle_keeps_requested_character() {
    let (character_id, rejoin) = resolve_select_character(7, None);
    assert_eq!(character_id, 7);
    assert!(rejoin.is_none());
}

#[test]
fn select_character_in_active_battle_rejoins_with_battle_character() {
    let battle = active(9, 11);
    let (character_id, rejoin) = resolve_select_character(7, Some(battle.clone()));
    assert_eq!(
        character_id, 11,
        "must select the character that is in the battle"
    );
    assert_eq!(rejoin, Some(battle));
}

#[test]
fn duel_specs_carry_each_players_appearance() {
    let mut challenger = character(11, "Alice", 2, 42);
    challenger.character.pets = tables().initial_pets();
    let active = challenger.character.pets[0].config_id;
    challenger.character.active_pet_id = Some(active);
    challenger
        .inventory
        .fashions
        .push(protocol::types::FashionInfo {
            position: 2,
            config_id: 900,
            worn: true,
            ..Default::default()
        });
    challenger
        .inventory
        .fashions
        .push(protocol::types::FashionInfo {
            position: 3,
            config_id: 901,
            worn: false,
            ..Default::default()
        });
    let target = character(22, "Bob", 4, 37);

    let specs =
        build_duel_player_specs(&tables(), 100, 1000, &challenger, 200, 2000, &target).unwrap();

    let a = specs[0].appearance.as_ref().expect("challenger appearance");
    assert_eq!(a.class_id, 2);
    assert_eq!(a.name, "Alice");
    assert_eq!(a.pet_id, active);
    assert_eq!(a.current_weapon_id, Some(0));
    assert_eq!(specs[0].current_weapon_id, a.current_weapon_id);
    assert_eq!(a.fashions.len(), 1, "only worn fashions are carried");
    assert_eq!((a.fashions[0].position, a.fashions[0].config_id), (2, 900));

    let b = specs[1].appearance.as_ref().expect("target appearance");
    assert_eq!(b.class_id, 4);
    assert_eq!(b.name, "Bob");
    assert!(b.fashions.is_empty());
}

#[test]
fn duel_player_specs_assign_slots_camps_and_attributes() {
    let challenger = character(11, "Alice", 2, 42);
    let target = character(22, "Bob", 4, 37);

    let specs =
        build_duel_player_specs(&tables(), 100, 1000, &challenger, 200, 2000, &target).unwrap();

    assert_eq!(specs.len(), 2);
    assert_eq!(class_ids_by_slot(&specs), vec![2, 4]);

    assert_eq!(specs[0].session_id, 100);
    assert_eq!(specs[0].player_id, 1000);
    assert_eq!(specs[0].character_id, 11);
    assert_eq!(specs[0].name, "Alice");
    assert_eq!(specs[0].class_id, 2);
    assert_eq!(specs[0].slot, 0);
    assert_eq!(specs[0].camp, 2);
    assert_ne!(specs[0].camp, specs[1].camp);
    assert_eq!(specs[0].level, 42);

    assert_eq!(specs[1].session_id, 200);
    assert_eq!(specs[1].player_id, 2000);
    assert_eq!(specs[1].character_id, 22);
    assert_eq!(specs[1].name, "Bob");
    assert_eq!(specs[1].class_id, 4);
    assert_eq!(specs[1].slot, 1);
    assert_eq!(specs[1].camp, 8);
    assert_eq!(specs[1].level, 37);
}

#[test]
fn duel_specs_validate_both_players_level_boundaries() {
    let tables = tables();
    let challenger = character(11, "Alice", 2, 1);
    let target = character(22, "Bob", 4, MAX_HERO_LEVEL);
    assert!(build_duel_player_specs(&tables, 100, 1000, &challenger, 200, 2000, &target).is_ok());
    for invalid in [i32::MIN, -1, 0, MAX_HERO_LEVEL + 1, i32::MAX] {
        let mut bad_challenger = challenger.clone();
        bad_challenger.character.level = invalid;
        let mut bad_target = target.clone();
        bad_target.character.level = invalid;
        for result in [
            build_duel_player_specs(&tables, 100, 1000, &bad_challenger, 200, 2000, &target),
            build_duel_player_specs(&tables, 100, 1000, &challenger, 200, 2000, &bad_target),
        ] {
            assert_eq!(result.unwrap_err(), "hero level must be in 1..=150");
        }
    }
}

fn slot(slot: i32, leaf_id: i32) -> SkillSlotInfo {
    SkillSlotInfo { slot, leaf_id }
}

#[test]
fn duel_specs_use_persisted_loadout_and_reject_missing_slots() {
    let challenger = character(11, "Alice", 2, 42);
    let target = character(22, "Bob", 4, 37);

    let specs =
        build_duel_player_specs(&tables(), 100, 1000, &challenger, 200, 2000, &target).unwrap();

    assert_eq!(specs[0].profession_id, 2);
    assert_eq!(specs[0].hotbar, vec![slot(2, 200)]);
    assert_eq!(specs[1].profession_id, 4);
    assert_eq!(
        specs[1].hotbar,
        vec![slot(1, 400), slot(2, 401), slot(3, 402)]
    );
    let mut incomplete = challenger;
    incomplete.character.skill_slots.clear();
    assert!(
        build_duel_player_specs(&tables(), 100, 1000, &incomplete, 200, 2000, &target).is_err()
    );
}

#[test]
fn duel_specs_use_saved_hotbar_without_empty_slots() {
    let mut challenger = character(11, "Alice", 1, 42);
    challenger.character.skill_slots = vec![slot(1, 0), slot(2, 200), slot(3, 0)];
    let mut target = character(22, "Bob", 4, 37);
    target.character.skill_slots = vec![slot(1, 0), slot(2, 0), slot(3, 0)];

    let specs =
        build_duel_player_specs(&tables(), 100, 1000, &challenger, 200, 2000, &target).unwrap();

    assert_eq!(specs[0].profession_id, 1);
    assert_eq!(specs[0].hotbar, vec![slot(2, 200)]);
    assert!(
        specs[1].hotbar.is_empty(),
        "an all-empty saved hotbar stays empty"
    );
}

#[test]
fn duel_specs_reject_unknown_or_cross_class_professions() {
    let tables = tables();
    let mut challenger = character(11, "Alice", 1, 42);
    let target = character(22, "Bob", 4, 37);

    challenger.character.profession_id = 999;
    assert!(build_duel_player_specs(&tables, 100, 1000, &challenger, 200, 2000, &target).is_err());

    challenger.character.profession_id = 2;
    assert!(build_duel_player_specs(&tables, 100, 1000, &challenger, 200, 2000, &target).is_err());
}

#[test]
fn duel_specs_use_configured_advanced_profession_and_its_loadout() {
    let mut challenger = character(11, "Alice", 1, 42);
    challenger.character.profession_id = 12;
    challenger.character.skill_slots = vec![slot(1, 0), slot(2, 1200), slot(3, 0)];

    let specs = build_duel_player_specs(
        &tables(),
        100,
        1000,
        &challenger,
        200,
        2000,
        &character(22, "Bob", 4, 37),
    )
    .unwrap();

    assert_eq!(specs[0].profession_id, 12);
    assert_eq!(specs[0].hotbar, vec![slot(2, 1200)]);
}

#[test]
fn duel_specs_reject_class_without_base_profession() {
    let challenger = character(11, "Alice", 3, 42);
    let target = character(22, "Bob", 4, 37);

    assert!(
        build_duel_player_specs(&tables(), 100, 1000, &challenger, 200, 2000, &target).is_err()
    );
}

#[test]
fn frozen_duel_seats_use_room_specs_preserving_zero_weapon_and_empty_slots() {
    let tables = crate::tables::tests::sixteen_slot_tables();
    let mut a = character(11, "Alice", 1, 42);
    a.character.profession_id = 12;
    a.character.skill_slots = tables.complete_hotbar(&[slot(16, 1200)]);
    let mut b = character(22, "Bob", 2, 37);
    b.character.skill_slots = tables.complete_hotbar(&[]);
    let mut specs = build_duel_player_specs(&tables, 100, 1000, &a, 200, 2000, &b).unwrap();
    let frozen = freeze_duel_seats(&tables, &specs).unwrap();
    assert_eq!(frozen[0].slot, Some(0));
    assert_eq!(frozen[0].player_id, 1000);
    assert_eq!(frozen[0].character_id, 11);
    assert_eq!((frozen[0].class_id, frozen[0].profession_id), (1, 12));
    assert_eq!(frozen[0].current_weapon_id, Some(0));
    assert_eq!(frozen[0].appearance, specs[0].appearance);
    assert_eq!(frozen[0].skill_slots, a.character.skill_slots);
    assert_eq!(frozen[1].skill_slots.len(), 16);
    assert!(frozen[1].skill_slots.iter().all(|slot| slot.leaf_id == 0));
    specs[0].current_weapon_id = None;
    assert!(freeze_duel_seats(&tables, &specs).is_err());
    specs[0].current_weapon_id = Some(0);
    specs[1].slot = 0;
    assert!(freeze_duel_seats(&tables, &specs).is_err());
}
