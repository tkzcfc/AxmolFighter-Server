use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use backend_framework::connection_identity::ConnectionIdentity;
use backend_framework::service_id::SERVICE_ID_GAME;
use backend_framework::session::BackendSession;
use protocol::game::SkillSlotsSyncReq;
use protocol::types::CharacterInfo;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

use super::*;
use crate::game_shared::GameShared;

async fn isolated(case: impl AsyncFnOnce(PlayerSessionDelegate, CharacterInfo) + Send + 'static) {
    let url = std::env::var("AXMOL_TEST_DATABASE_URL").expect("set AXMOL_TEST_DATABASE_URL");
    assert!(!url.trim().is_empty());
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    let schema = format!(
        "profession_test_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let search_path = format!("SET search_path TO {schema}");
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |connection, _| {
            let sql = search_path.clone();
            Box::pin(async move {
                sqlx::query(&sql).execute(connection).await?;
                Ok(())
            })
        })
        .connect_lazy(&url)
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    let db = pool.clone();
    let result = tokio::task::LocalSet::new()
        .run_until(async move {
            tokio::task::spawn_local(async move {
                sqlx::migrate!("./migrations").run(&db).await.unwrap();
                let (player, initial) = seed(db).await;
                assert_state(&player, &initial).await;
                case(player, initial).await;
            })
            .await
        })
        .await;
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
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
    let initial = CharacterInfo {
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

async fn assert_state(player: &PlayerSessionDelegate, expected: &CharacterInfo) {
    let pool = &player.shared.pool;
    let profession: i32 = sqlx::query_scalar("SELECT profession_id FROM characters WHERE id = $1")
        .bind(expected.character_id)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(profession, expected.profession_id);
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
