use std::sync::Arc;

use backend_framework::connection_identity::ConnectionIdentity;
use backend_framework::service_id::SERVICE_ID_GAME;
use backend_framework::session::BackendSession;
use protocol::game::SkillSlotsSyncReq;
use protocol::types::CharacterInfo;
use sqlx::PgPool;

use super::*;
use crate::game_shared::GameShared;

#[tokio::test]
#[ignore = "requires AXMOL_TEST_DATABASE_URL for a disposable PostgreSQL database with CREATE SCHEMA permission"]
async fn hotbar_sixteen_slots_postgres_save_restore_and_profession_defaults() {
    crate::player::pg_test_support::with_schema(1, async |pool| {
        let tables = crate::tables::tests::sixteen_slot_tables();
        let account_id: i64 = sqlx::query_scalar("INSERT INTO accounts (account, password_hash) VALUES ('hotbar16_test', 'test_hash') RETURNING id")
            .fetch_one(&pool).await.unwrap();
        let character_id: i64 = sqlx::query_scalar("INSERT INTO characters (player_id, name, class_id, profession_id, level) VALUES ($1, 'hotbar16_test', 1, 1, 100) RETURNING id")
            .bind(account_id).fetch_one(&pool).await.unwrap();
        let mut saved = tables.default_hotbar_full(ProfessionId(1)).unwrap();
        for entry in saved.iter_mut().filter(|entry| entry.slot >= 13) {
            entry.leaf_id = entry.slot * 100;
        }
        tables.validate_hotbar(&saved).unwrap();
        let mut tx = pool.begin().await.unwrap();
        assert!(skills::lock_profession(&mut tx, character_id, account_id).await.unwrap().is_some());
        if skills::replace_skill_slots(&mut tx, character_id, &saved).await.is_err() {
            panic!("failed to save sixteen skill slots");
        }
        tx.commit().await.unwrap();
        let shared = GameShared::new(pool.clone(), Arc::new(tables), BackendSession::new(SERVICE_ID_GAME, 1));
        let restored = shared.load_character_by_id(character_id).await.unwrap().unwrap();
        assert_eq!(restored.skill_slots, saved);
        let (_, defaults) = skills::change_profession_tx(&pool, &shared.tables, account_id, character_id, restored.current_weapon_id, ProfessionId(12)).await
            .unwrap_or_else(|_| panic!("failed to change profession with sixteen slots"));
        assert_eq!(defaults.len(), 16);
        assert!(defaults.iter().filter(|entry| entry.slot >= 13).all(|entry| entry.leaf_id == 0));
        let restored = shared.load_character_by_id(character_id).await.unwrap().unwrap();
        assert_eq!(restored.skill_slots, defaults);
    }).await;
}

async fn isolated(case: impl AsyncFnOnce(PlayerSessionDelegate, CharacterInfo) + Send + 'static) {
    crate::player::pg_test_support::with_schema(1, async move |db| {
        let (player, initial) = seed(db).await;
        assert_state(&player, &initial).await;
        case(player, initial).await;
    })
    .await;
}

fn slots(leaves: [i32; 3]) -> Vec<SkillSlotInfo> {
    (1..=3)
        .zip(leaves)
        .map(|(slot, leaf_id)| SkillSlotInfo { slot, leaf_id })
        .collect()
}

async fn seed(pool: PgPool) -> (PlayerSessionDelegate, CharacterInfo) {
    let account_id: i64 = sqlx::query_scalar("INSERT INTO accounts (account, password_hash) VALUES ('profession_test', 'test_hash') RETURNING id")
        .fetch_one(&pool).await.unwrap();
    let character_id: i64 = sqlx::query_scalar("INSERT INTO characters (player_id, name, class_id, profession_id, level) VALUES ($1, 'profession_test', 1, 1, 100) RETURNING id")
        .bind(account_id).fetch_one(&pool).await.unwrap();
    sqlx::query("INSERT INTO character_skill_slots (character_id, slot, leaf_id) VALUES ($1, 1, 100), ($1, 2, 0), ($1, 3, 300)")
        .bind(character_id).execute(&pool).await.unwrap();
    let tables = Arc::new(crate::tables::tests::sample_tables());
    sqlx::query("UPDATE characters SET current_weapon_id=3001 WHERE id=$1")
        .bind(character_id)
        .execute(&pool)
        .await
        .unwrap();
    let initial = CharacterInfo {
        current_weapon_id: Some(3001),
        character_id,
        class_id: 1,
        profession_id: 1,
        level: 100,
        skill_slots: slots([100, 0, 300]),
        skill_levels: tables.confirmed_skill_levels(ProfessionId(1), &[]),
        ..Default::default()
    };
    let shared = GameShared::new(pool, tables, BackendSession::new(SERVICE_ID_GAME, 1));
    let (identity, owner) = ConnectionIdentity::issue_owned(42);
    let player = PlayerSessionDelegate::new(42, shared, identity);
    player.bind_fixture_identity(owner);
    *player.account_id.lock().unwrap() = Some(account_id);
    player
        .shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(account_id, 42);
    *player.selected_character.lock().unwrap() = Some(initial.clone());
    player
        .shared
        .account
        .set_selected_character_for_session(42, initial.clone());
    (player, initial)
}

#[tokio::test]
#[ignore = "requires AXMOL_TEST_DATABASE_URL for a disposable PostgreSQL database with CREATE SCHEMA permission"]
async fn weapon_postgres_rejects_invalid_records_and_preserves_manual_slots() {
    isolated(async |player, mut expected| {
        let id = expected.character_id;
        let account = player.account_id().unwrap();
        for weapon in [0, 3001, 3001] {
            let response = player
                .handle_weapon_select(protocol::game::WeaponSelectReq {
                    character_id: id,
                    profession_id: 1,
                    current_weapon_id: Some(weapon),
                })
                .await;
            assert_eq!(
                (
                    response.code,
                    response.character_id,
                    response.profession_id,
                    response.current_weapon_id
                ),
                (0, id, 1, Some(weapon))
            );
            expected.current_weapon_id = Some(weapon);
            assert_state(&player, &expected).await;
            let loaded = player
                .shared
                .load_character_by_id(id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(loaded.current_weapon_id, Some(weapon));
            assert_eq!(loaded.skill_slots, expected.skill_slots);
            assert_eq!(
                player
                    .shared
                    .load_characters_for_player(account)
                    .await
                    .unwrap()[0]
                    .current_weapon_id,
                Some(weapon)
            );
        }
        sqlx::query("UPDATE characters SET current_weapon_id=$2 WHERE id=$1")
            .bind(id)
            .bind(i32::MAX)
            .execute(&player.shared.pool)
            .await
            .unwrap();
        assert!(player.shared.load_character_by_id(id).await.is_err());
        assert!(
            player
                .shared
                .load_characters_for_player(account)
                .await
                .is_err()
        );
        assert_eq!(
            player
                .handle_profession_change(ProfessionChangeReq { profession_id: 12 })
                .await
                .code,
            9
        );
        assert_eq!(player.selected_character().unwrap(), expected);
        let row: (i32, i32) =
            sqlx::query_as("SELECT profession_id,current_weapon_id FROM characters WHERE id=$1")
                .bind(id)
                .fetch_one(&player.shared.pool)
                .await
                .unwrap();
        assert_eq!(row, (1, i32::MAX));
    })
    .await;
}

async fn assert_state(player: &PlayerSessionDelegate, expected: &CharacterInfo) {
    let pool = &player.shared.pool;
    let profession: i32 = sqlx::query_scalar("SELECT profession_id FROM characters WHERE id = $1")
        .bind(expected.character_id)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(profession, expected.profession_id);
    let weapon: i32 = sqlx::query_scalar("SELECT current_weapon_id FROM characters WHERE id=$1")
        .bind(expected.character_id)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(Some(weapon), expected.current_weapon_id);
    let saved: Vec<(i32, i32)> = sqlx::query_as(
        "SELECT slot, leaf_id FROM character_skill_slots WHERE character_id = $1 ORDER BY slot",
    )
    .bind(expected.character_id)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        saved,
        expected
            .skill_slots
            .iter()
            .map(|s| (s.slot, s.leaf_id))
            .collect::<Vec<_>>()
    );
    assert_eq!(player.selected_character().as_ref(), Some(expected));
    assert_eq!(
        player.shared.account.character_for_session(42).as_ref(),
        Some(expected)
    );
}

#[tokio::test]
#[ignore = "requires AXMOL_TEST_DATABASE_URL for a disposable PostgreSQL database with CREATE SCHEMA permission"]
async fn profession_postgres_rolls_back_both_slot_replacements() {
    isolated(async |player, initial| {
        let pool = &player.shared.pool;
        // Sequence increments survive rollback. Reaching the second INSERT proves the
        // first reused an occupied primary key successfully after DELETE.
        sqlx::query("CREATE SEQUENCE slot_insert_attempt").execute(pool).await.unwrap();
        sqlx::query("ALTER TABLE character_skill_slots ADD CONSTRAINT reject_second_insert CHECK (nextval('slot_insert_attempt') % 2 = 1) NOT VALID")
            .execute(pool).await.unwrap();
        let transfer = player.handle_profession_change(ProfessionChangeReq { profession_id: 12 }).await;
        assert_eq!(transfer.code, -1);
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT last_value FROM slot_insert_attempt").fetch_one(pool).await.unwrap(), 2);
        assert_state(&player, &initial).await;

        let save = player.handle_skill_slots_sync(SkillSlotsSyncReq { profession_id: 1, slots: slots([300, 100, 0]) }).await;
        assert_eq!(save.code, -1);
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT last_value FROM slot_insert_attempt").fetch_one(pool).await.unwrap(), 4);
        assert_state(&player, &initial).await;
    }).await;
}

#[tokio::test]
#[ignore = "requires AXMOL_TEST_DATABASE_URL for a disposable PostgreSQL database with CREATE SCHEMA permission"]
async fn profession_postgres_retry_preserves_manual_slots_and_rejects_stale_save() {
    isolated(async |player, mut expected| {
        let transfer = player
            .handle_profession_change(ProfessionChangeReq { profession_id: 12 })
            .await;
        assert_eq!((transfer.code, transfer.profession_id), (0, 12));
        expected.profession_id = 12;
        expected.skill_slots = slots([0, 1200, 0]);
        expected.skill_levels = player
            .shared
            .tables
            .confirmed_skill_levels(ProfessionId(12), &expected.skill_levels);
        assert_eq!(transfer.slots, expected.skill_slots);
        assert_state(&player, &expected).await;

        expected.skill_slots = slots([1200, 300, 100]);
        let save = player
            .handle_skill_slots_sync(SkillSlotsSyncReq {
                profession_id: 12,
                slots: expected.skill_slots.clone(),
            })
            .await;
        assert_eq!(save.code, 0);
        assert_state(&player, &expected).await;

        let retry = player
            .handle_profession_change(ProfessionChangeReq { profession_id: 12 })
            .await;
        assert_eq!((retry.code, retry.profession_id), (0, 12));
        assert_eq!(retry.slots, expected.skill_slots);
        assert_state(&player, &expected).await;

        let stale = player
            .handle_skill_slots_sync(SkillSlotsSyncReq {
                profession_id: 1,
                slots: slots([100, 0, 300]),
            })
            .await;
        assert_eq!(stale.code, 8);
        assert_state(&player, &expected).await;
    })
    .await;
}
