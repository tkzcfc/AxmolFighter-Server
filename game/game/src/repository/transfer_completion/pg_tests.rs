use super::{lock_and_read_transfer_completions, pg_test_support};
use sqlx::PgPool;

const TASK: &str = "test_transfer_delivery";
const OTHER_TASK: &str = "test_other_delivery";

async fn player(pool: &PgPool, name: &str) -> i64 {
    sqlx::query_scalar("INSERT INTO accounts (account, password_hash) VALUES ($1, 'test_hash') RETURNING id")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn character(pool: &PgPool, player: i64, name: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO characters (player_id, name, class_id, profession_id, level, \
         hair_fashion_id, clothes_fashion_id, skin_fashion_id) \
         VALUES ($1, $2, 1, 12, 100, 101004, 101002, 101007) RETURNING id",
    )
    .bind(player)
    .bind(name)
    .fetch_one(pool)
    .await
    .unwrap()
}

// Synthetic deliveries exist only inside the attested, isolated test schema.
async fn seed_receipt(
    connection: &mut sqlx::PgConnection,
    player: i64,
    character: i64,
    key: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO character_transfer_completions (player_id, character_id, completion_key) \
         VALUES ($1, $2, $3)",
    )
    .bind(player)
    .bind(character)
    .bind(key)
    .execute(connection)
    .await?;
    Ok(())
}

async fn read(pool: &PgPool, player: i64, character: i64) -> Option<Vec<String>> {
    let mut tx = pool.begin().await.unwrap();
    let result = lock_and_read_transfer_completions(&mut tx, player, character)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    result
}

fn assert_sqlstate(error: sqlx::Error, code: &str) {
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some(code),
    );
}

#[tokio::test]
#[ignore = "requires the controller-attested isolated PostgreSQL fixture"]
async fn only_original_owner_and_exact_delivery_key_supply_evidence() {
    pg_test_support::with_schema(2, async |pool| {
        let owner = player(&pool, "transfer_owner").await;
        let other = player(&pool, "transfer_other").await;
        let target = character(&pool, owner, "transfer_target").await;
        let sibling = character(&pool, owner, "transfer_sibling").await;
        let foreign = character(&pool, other, "transfer_foreign").await;

        sqlx::query(
            "INSERT INTO character_prologue (character_id, preset_id, state) \
             VALUES ($1, 1, 'completed')",
        )
            .bind(target)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO character_mainline (character_id, rule_version) VALUES ($1, 1)")
            .bind(target)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO character_mainline_receipts \
             (character_id, operation_id, rule_version, kind, task_id, requested_acceptance_id, \
              npc_town_id, npc_slot, npc_id, accepted_enter_id, result, accepted_id) \
             VALUES ($1, 1, 1, 'accept', 1, NULL, NULL, NULL, NULL, NULL, 'accepted', 1), \
                    ($1, 2, 1, 'submit', 1, 1, 1, 1, 1, 1, 'submitted_no_reward', NULL)",
        )
        .bind(target)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO character_mainline_tasks \
             (character_id, rule_version, task_id, acceptance_id, accepted_operation_id, submitted_operation_id) \
             VALUES ($1, 1, 1, 1, 1, 2)",
        )
        .bind(target)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(read(&pool, owner, target).await, Some(Vec::new()));

        let mut connection = pool.acquire().await.unwrap();
        for (player, character, key) in [
            (owner, sibling, TASK),
            (other, foreign, TASK),
            (owner, target, OTHER_TASK),
        ] {
            seed_receipt(&mut connection, player, character, key)
                .await
                .unwrap();
        }
        assert_sqlstate(
            seed_receipt(&mut connection, other, target, TASK)
                .await
                .unwrap_err(),
            "23503",
        );
        for invalid in ["", "Test_transfer_delivery", "test_transfer_delivery\n", "test_é"] {
            assert_sqlstate(
                seed_receipt(&mut connection, owner, target, invalid)
                    .await
                    .unwrap_err(),
                "23514",
            );
        }
        assert_eq!(
            read(&pool, owner, target).await,
            Some(vec![OTHER_TASK.to_owned()]),
        );
        assert_eq!(read(&pool, other, target).await, None);
        assert_eq!(read(&pool, owner, foreign).await, None);

        seed_receipt(&mut connection, owner, target, TASK)
            .await
            .unwrap();
        assert_eq!(
            read(&pool, owner, target).await,
            Some(vec![OTHER_TASK.to_owned(), TASK.to_owned()]),
        );
        assert_sqlstate(
            seed_receipt(&mut connection, owner, target, TASK)
                .await
                .unwrap_err(),
            "23505",
        );
        let reassigned = sqlx::query("UPDATE characters SET player_id = $1 WHERE id = $2")
            .bind(other)
            .bind(target)
            .execute(&mut *connection)
            .await;
        assert_sqlstate(reassigned.unwrap_err(), "23503");

        sqlx::query("DELETE FROM accounts WHERE id = $1")
            .bind(owner)
            .execute(&mut *connection)
            .await
            .unwrap();
        assert_eq!(read(&pool, owner, target).await, None);
        let remaining: Vec<i64> = sqlx::query_scalar("SELECT character_id FROM character_transfer_completions")
            .fetch_all(&mut *connection)
            .await
            .unwrap();
        assert_eq!(remaining, [foreign]);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires the controller-attested isolated PostgreSQL fixture"]
async fn receipt_read_waits_for_parent_then_sees_committed_delivery() {
    pg_test_support::with_schema(3, async |pool| {
        let owner = player(&pool, "transfer_lock_owner").await;
        let target = character(&pool, owner, "transfer_lock_target").await;
        let mut writer = pool.begin().await.unwrap();
        assert!(super::lock_character(&mut writer, owner, target).await.unwrap());
        seed_receipt(&mut writer, owner, target, TASK).await.unwrap();

        let mut reader = pool.begin().await.unwrap();
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *reader)
            .await
            .unwrap();
        let reader_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *reader)
            .await
            .unwrap();
        let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *writer)
            .await
            .unwrap();
        let read_task = tokio::spawn(async move {
            let keys = lock_and_read_transfer_completions(&mut reader, owner, target).await;
            (reader, keys)
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let blockers: Vec<i32> = sqlx::query_scalar("SELECT pg_blocking_pids($1)")
                    .bind(reader_pid)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                if blockers.contains(&writer_pid) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("receipt reader must wait for the character writer");
        writer.commit().await.unwrap();

        let (reader, keys) = read_task.await.unwrap();
        assert_eq!(keys.unwrap(), Some(vec![TASK.to_owned()]));
        let lock = sqlx::query("SELECT id FROM characters WHERE id = $1 FOR UPDATE NOWAIT")
            .bind(target)
            .execute(&pool)
            .await;
        assert_sqlstate(lock.unwrap_err(), "55P03");
        reader.commit().await.unwrap();
    })
    .await;
}
