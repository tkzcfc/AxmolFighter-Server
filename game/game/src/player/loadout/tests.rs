use super::*;
use crate::game_shared::GameShared;
use crate::tables::CharacterClassId;
use backend_framework::codec::try_extract_frame;
use backend_framework::connection_identity::ConnectionIdentity;
use backend_framework::service_id::SERVICE_ID_GAME;
use backend_framework::session::BackendSession;
use bytes::BytesMut;
use protocol::game::{ProfessionChangeReq, WeaponSelectReq};
use protocol::message_map::{MessageType, decode_message};
use protocol::types::{DefaultSkin, FashionInfo};
use sqlx::postgres::PgPoolOptions;

pub(in crate::player) async fn fixture(profession_id: i32) -> PlayerSessionDelegate {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://test:test@127.0.0.1/test")
        .unwrap();
    pool.close().await;
    let tables = crate::tables::tests::sixteen_slot_tables();
    let skill_slots = tables
        .default_hotbar_full(ProfessionId(profession_id))
        .unwrap();
    let shared = GameShared::new(
        pool,
        Arc::new(tables),
        BackendSession::new(SERVICE_ID_GAME, 1),
    );
    let (identity, owner) = ConnectionIdentity::issue_owned(42);
    let player = PlayerSessionDelegate::new(42, shared, identity);
    player.bind_fixture_identity(owner);
    *player.account_id.lock().unwrap() = Some(100);
    player
        .shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(100, 42);
    player.shared.account.seed_selection_for_test(
        100,
        42,
        SelectedCharacter::for_test(CharacterInfo {
            active_pet_id: Some(0),
            current_weapon_id: Some(0),
            character_id: 11,
            profession_id,
            class_id: 1,
            level: 10,
            skill_slots,
            ..Default::default()
        }),
    );
    player
}

fn change() -> ProfessionChangeReq {
    ProfessionChangeReq {
        profession_id: 12,
        character_id: 11,
        expected_profession_id: 1,
    }
}

async fn rejected_writes(
    player: &PlayerSessionDelegate,
    character_id: i64,
    expected: i32,
    code: i32,
) {
    let change = player
        .handle_profession_change(ProfessionChangeReq {
            character_id,
            expected_profession_id: expected,
            ..change()
        })
        .await;
    let weapon = player
        .handle_weapon_select(WeaponSelectReq {
            character_id,
            profession_id: expected,
            current_weapon_id: Some(0),
        })
        .await;
    let slots = player
        .handle_skill_slots_sync(SkillSlotsSyncReq {
            character_id,
            profession_id: expected,
            slots: player
                .shared
                .tables
                .default_hotbar_full(ProfessionId(1))
                .unwrap(),
        })
        .await;
    for (error, status, id, profession) in [
        (
            change.code,
            change.commit_status,
            change.character_id,
            change.profession_id,
        ),
        (
            weapon.code,
            weapon.commit_status,
            weapon.character_id,
            weapon.profession_id,
        ),
        (
            slots.code,
            slots.commit_status,
            slots.character_id,
            slots.profession_id,
        ),
    ] {
        assert_eq!(
            (error, status, id, profession),
            (code, CommitStatus::Rejected as i32, 0, 0)
        );
    }
    assert!(change.slots.is_empty() && slots.slots.is_empty());
    assert_eq!(
        (change.current_weapon_id, weapon.current_weapon_id),
        (None, None)
    );
}

#[tokio::test]
async fn all_writes_share_identity_profession_transition_and_battle_checks() {
    let player = fixture(1).await;
    let original = player.selected_character().unwrap();
    rejected_writes(&player, 99, 1, 2).await;
    rejected_writes(&player, 11, 12, 8).await;
    rejected_writes(&player, 11, 0, 8).await;
    let guard = player.shared.account.try_begin_transition(&[42]).unwrap();
    rejected_writes(&player, 11, 1, 409).await;
    drop(guard);
    rejected_writes(&player, 11, 1, -1).await;
    player.shared.domain.battle.bind_battle_session(42, 5, 1);
    rejected_writes(&player, 11, 1, 405).await;
    assert!(Arc::ptr_eq(
        &original,
        &player.selected_character().unwrap()
    ));
    player.shared.account.clear_selection(42);
    rejected_writes(&player, 11, 1, 2).await;
    player
        .shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(100, 99);
    rejected_writes(&player, 11, 1, 401).await;
    *player.account_id.lock().unwrap() = None;
    rejected_writes(&player, 11, 1, 401).await;
}

#[tokio::test]
async fn stale_loadout_only_blocks_the_original_live_selection() {
    let player = fixture(1).await;
    let (original, selected) = player.ready_selection().unwrap();
    player
        .shared
        .account
        .seed_selection_for_test(100, 42, (*selected).clone());
    let (latest, current) = player.ready_selection().unwrap();
    assert_ne!(latest, original);
    player.reject_stale_loadout(original);
    assert!(Arc::ptr_eq(&current, &player.selected_character().unwrap()));

    let error = player.reject_stale_loadout(latest);
    assert_eq!(
        (error.code, error.status, error.character_id),
        (412, CommitStatus::Rejected, 0)
    );
    assert_eq!(player.captured_selection(), Some(latest));
    assert!(player.ready_selection().is_none());
    assert!(player.shared.account.character_for_session(42).is_none());
    assert!(player.build_town_appearance().is_err());
    assert!(!player.confirm_loadout(latest, &current, None, &advanced(&player)));
    rejected_writes(&player, 11, 1, 2).await;
}

#[tokio::test]
async fn slot_requests_require_sixteen_unique_slots_and_eligible_leaves() {
    let player = fixture(1).await;
    let before = player.selected_character().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    player.shared.session.set_gateway_tx(tx);
    player.shared.domain.town.bind_town_session(42, 7);
    for (case, code) in [(0, 7), (1, 7), (2, 4), (3, 5), (4, 6), (5, 3), (6, -1)] {
        let mut slots = before.character.skill_slots.clone();
        match case {
            0 => slots.clear(),
            1 => slots.truncate(15),
            2 => slots[15].slot = slots[0].slot,
            3 => slots[15].leaf_id = i32::MAX,
            4 => slots[15].leaf_id = slots[0].leaf_id,
            5 => slots[15].slot = i32::MAX,
            6 => slots.iter_mut().for_each(|s| s.leaf_id = 0),
            _ => unreachable!(),
        }
        let resp = player
            .handle_skill_slots_sync(SkillSlotsSyncReq {
                character_id: 11,
                profession_id: 1,
                slots,
            })
            .await;
        assert_eq!(
            (resp.code, resp.commit_status),
            (code, CommitStatus::Rejected as i32)
        );
        assert!(resp.slots.is_empty());
        assert_eq!((resp.character_id, resp.profession_id), (0, 0));
    }
    assert!(Arc::ptr_eq(&before, &player.selected_character().unwrap()));
    assert!(rx.try_recv().is_err());
}

fn advanced(player: &PlayerSessionDelegate) -> Loadout {
    Loadout {
        class: CharacterClassId(1),
        profession: ProfessionId(12),
        weapon: WeaponId(3001),
        slots: player
            .shared
            .tables
            .default_hotbar_full(ProfessionId(12))
            .unwrap(),
    }
}

#[tokio::test]
async fn cache_and_town_confirm_only_a_live_matching_loadout_and_keep_the_wardrobe() {
    let player = fixture(1).await;
    let (identity, previous) = player.ready_selection().unwrap();
    assert!(player.confirm_selection(identity, &previous, |next| {
        next.character.default_skins = vec![DefaultSkin {
            position: 7,
            res_fashion_id: 107,
        }];
        next.inventory.fashions = vec![FashionInfo {
            position: 4,
            config_id: 77,
            worn: true,
            ..Default::default()
        }];
    }));
    let original = player.selected_character().unwrap();
    player.shared.domain.town.bind_town_session(42, 7);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    player.shared.session.set_gateway_tx(tx);
    let target = advanced(&player);
    let mut mismatch = identity;
    mismatch.character_id = 99;
    assert!(!player.confirm_loadout(mismatch, &original, None, &target));
    assert!(!player.confirm_loadout(identity, &previous, None, &target));
    player
        .shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(100, 99);
    assert!(!player.confirm_loadout(identity, &original, None, &target));
    assert!(player.selected_character().is_none());
    player
        .shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(100, 42);
    assert_ne!(
        player
            .handle_profession_change(ProfessionChangeReq {
                profession_id: 999,
                ..change()
            })
            .await
            .code,
        0
    );
    assert!(rx.try_recv().is_err());
    assert!(Arc::ptr_eq(
        &original,
        &player.selected_character().unwrap()
    ));
    assert!(player.confirm_loadout(identity, &original, None, &target));
    let confirmed = player.selected_character().unwrap();
    assert_eq!(
        confirmed.character.default_skins,
        original.character.default_skins
    );
    assert_eq!(confirmed.inventory, original.inventory);
    assert_eq!(confirmed.character.profession_id, 12);
    assert_eq!(confirmed.character.current_weapon_id, Some(3001));
    assert_eq!(confirmed.character.skill_slots, target.slots);
    assert!(Arc::ptr_eq(
        &confirmed,
        &player.shared.account.character_for_session(42).unwrap()
    ));
    let outer = try_extract_frame(&mut BytesMut::from(rx.try_recv().unwrap().as_ref()))
        .unwrap()
        .unwrap();
    let MessageType::GatewayInternalForwardToServerReq(forward) =
        decode_message(outer.msg_id as u32, &outer.payload).unwrap()
    else {
        panic!("expected forwarded Town appearance update");
    };
    let inner = try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
        .unwrap()
        .unwrap();
    let MessageType::TownInternalTownUpdateAppearanceReq(update) =
        decode_message(inner.msg_id as u32, &inner.payload).unwrap()
    else {
        panic!("expected Town appearance update");
    };
    assert_eq!(
        update.appearance,
        Some(player.build_town_appearance().unwrap())
    );
    let appearance = update.appearance.unwrap();
    assert_eq!(appearance.current_weapon_id, Some(3001));
    assert!(
        appearance
            .base_skins
            .iter()
            .any(|skin| skin.position == 4 && skin.res_fashion_id == 1204)
    );
    assert!(player.confirm_loadout(identity, &confirmed, None, &target));
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn late_loadout_commit_on_the_same_revision_cannot_republish_an_old_arc() {
    let player = fixture(1).await;
    let (key, original) = player.ready_selection().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    player.shared.session.set_gateway_tx(tx);
    player.shared.domain.town.bind_town_session(42, 7);
    let saved = player
        .finish_loadout(key, &original, None, advanced(&player), Ok(()))
        .await
        .unwrap();
    let (current, selected) = player.ready_selection().unwrap();
    assert_eq!(current, key);
    assert!(!Arc::ptr_eq(&original, &selected));
    assert_eq!(selected.character.skill_slots, saved.slots);
    assert!(rx.try_recv().is_ok());

    let late = player
        .finish_loadout(key, &original, None, saved, Ok(()))
        .await
        .unwrap_err();
    assert_eq!(late.status, CommitStatus::CommittedNeedsReload);
    assert_eq!((late.code, late.character_id), (409, key.character_id));
    assert_eq!(late.message, "loadout committed; reload character");
    assert_eq!(player.captured_selection(), Some(key));
    assert!(player.ready_selection().is_none());
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn lost_commit_with_failed_read_keeps_the_record_unusable_until_relogin() {
    let player = fixture(1).await;
    let (identity, before) = player.ready_selection().unwrap();
    let error = player
        .finish_loadout(
            identity,
            &before,
            None,
            advanced(&player),
            Err(sqlx::Error::Protocol("commit reply lost".into())),
        )
        .await
        .unwrap_err();
    assert_eq!(
        (error.code, error.status, error.character_id),
        (409, CommitStatus::Unknown, 11)
    );
    assert_eq!(error.message, "loadout commit outcome unknown");
    assert_eq!(player.captured_selection(), Some(identity));
    assert!(player.selected_character().is_none());
    assert!(player.shared.account.character_for_session(42).is_none());
    assert!(player.build_town_appearance().is_err());
    rejected_writes(&player, 11, 1, 2).await;
}
