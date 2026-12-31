use sqlx::{Postgres, Transaction};

use super::character::lock_character;

/// Lock the original owned character and read its delivery receipts in the same
/// transaction. `None` means no such owned character; an empty vector means the
/// parent was locked but has no receipts. Neither result grants anything.
///
/// Parse the persisted keys as `TransferCompletionKey`s and require exact membership
/// of the configured task key in the qualification rule. A lock, a receipt for any
/// other key, and existing profession/story/progress are not authorization.
pub(crate) async fn lock_and_read_transfer_completions(
    tx: &mut Transaction<'_, Postgres>,
    player_id: i64,
    character_id: i64,
) -> Result<Option<Vec<String>>, sqlx::Error> {
    if !lock_character(tx, player_id, character_id).await? {
        return Ok(None);
    }

    // At READ COMMITTED, a separate statement sees receipts committed by the
    // transaction we may have waited for while acquiring the parent lock.
    let keys = sqlx::query_scalar(
        "SELECT completion_key FROM character_transfer_completions \
         WHERE player_id = $1 AND character_id = $2 ORDER BY completion_key FOR SHARE",
    )
    .bind(player_id)
    .bind(character_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(Some(keys))
}

// Reuse the controller's attestation and schema isolation without widening the
// player module's test-only visibility.
#[cfg(test)]
#[path = "../player/pg_test_support.rs"]
mod pg_test_support;

#[cfg(test)]
#[path = "transfer_completion/pg_tests.rs"]
mod pg_tests;
