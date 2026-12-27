use sqlx::{Postgres, Transaction};

pub(crate) async fn load_seen(
    tx: &mut Transaction<'_, Postgres>,
    character_id: i64,
) -> Result<Vec<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT story_id FROM character_story_seen WHERE character_id = $1 ORDER BY story_id ASC",
    )
    .bind(character_id)
    .fetch_all(&mut **tx)
    .await
}

/// 调用方已按归属锁定角色。重复完成不能刷新角色的更新时间。
pub(crate) async fn complete(
    tx: &mut Transaction<'_, Postgres>,
    character_id: i64,
    story_id: i64,
) -> Result<Vec<i64>, sqlx::Error> {
    let inserted = sqlx::query(
        "INSERT INTO character_story_seen (character_id, story_id) VALUES ($1, $2)
         ON CONFLICT (character_id, story_id) DO NOTHING",
    )
    .bind(character_id)
    .bind(story_id)
    .execute(&mut **tx)
    .await?;
    if inserted.rows_affected() == 1 {
        sqlx::query("UPDATE characters SET updated_at = NOW() WHERE id = $1 RETURNING id")
            .bind(character_id)
            .fetch_one(&mut **tx)
            .await?;
    }
    let seen = load_seen(tx, character_id).await?;
    if seen.binary_search(&story_id).is_err() || seen.first().is_some_and(|id| *id <= 0) {
        return Err(sqlx::Error::Protocol("invalid saved story progress".into()));
    }
    Ok(seen)
}
