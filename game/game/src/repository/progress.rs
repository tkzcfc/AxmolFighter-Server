use protocol::types::{FashionInfo, PetInfo};
use sqlx::{PgPool, Postgres, Transaction};
use tracing::warn;

// 保持按调用方模块筛选日志时，事务各阶段的告警仍在同一目标下。
const PROGRESS_LOG_TARGET: &str = concat!(env!("CARGO_CRATE_NAME"), "::player::progress");

#[derive(sqlx::FromRow)]
pub(crate) struct SkillSlotRow {
    pub slot: i32,
    pub leaf_id: i32,
}

#[derive(sqlx::FromRow)]
pub(crate) struct SkillLevelRow {
    pub leaf_id: i32,
    pub level: i32,
}

pub(crate) struct ProgressRows {
    pub skill_slots: Vec<SkillSlotRow>,
    pub pets: Vec<(i32, i32, i32)>,
    pub skill_levels: Vec<SkillLevelRow>,
    pub story_seen: Vec<i64>,
}

pub(crate) async fn load_progress(
    pool: &PgPool,
    character_id: i64,
) -> Result<ProgressRows, sqlx::Error> {
    let skill_slots = sqlx::query_as::<_, SkillSlotRow>(
        "SELECT slot, leaf_id FROM character_skill_slots WHERE character_id = $1 ORDER BY slot ASC",
    )
    .bind(character_id)
    .fetch_all(pool)
    .await?;

    let pets = sqlx::query_as::<_, (i32, i32, i32)>(
        "SELECT config_id, level, star FROM character_pets WHERE character_id = $1 ORDER BY config_id ASC",
    )
    .bind(character_id)
    .fetch_all(pool)
    .await?;

    let skill_levels = sqlx::query_as::<_, SkillLevelRow>(
        "SELECT leaf_id, level FROM character_skill_levels WHERE character_id = $1 ORDER BY leaf_id ASC",
    )
    .bind(character_id)
    .fetch_all(pool)
    .await?;

    let story_seen = sqlx::query_scalar::<_, i64>(
        "SELECT story_id FROM character_story_seen WHERE character_id = $1 ORDER BY story_id ASC",
    )
    .bind(character_id)
    .fetch_all(pool)
    .await?;

    Ok(ProgressRows {
        skill_slots,
        pets,
        skill_levels,
        story_seen,
    })
}

pub(crate) async fn replace_fashions(
    pool: &PgPool,
    character_id: i64,
    fashions: &[FashionInfo],
) -> Result<Vec<FashionInfo>, sqlx::Error> {
    let mut tx = pool
        .begin()
        .await
        .inspect_err(|e| warn!(target: PROGRESS_LOG_TARGET, "fashion wear begin failed: {}", e))?;
    sqlx::query("DELETE FROM character_fashions WHERE character_id = $1")
        .bind(character_id)
        .execute(&mut *tx)
        .await
        .inspect_err(|e| warn!(target: PROGRESS_LOG_TARGET, "fashion wear delete failed: {}", e))?;
    let mut confirmed_fashions = Vec::with_capacity(fashions.len());
    for f in fashions {
        let id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO character_fashions (character_id, config_id, position, worn) \
             VALUES ($1, $2, $3, $4) RETURNING id",
        )
        .bind(character_id)
        .bind(f.config_id)
        .bind(f.position)
        .bind(f.worn)
        .fetch_one(&mut *tx)
        .await
        .inspect_err(|e| warn!(target: PROGRESS_LOG_TARGET, "fashion wear insert failed: {}", e))?;
        // 整表替换会生成新的实例标识，确认缓存必须使用已持久化的标识。
        confirmed_fashions.push(FashionInfo { id, ..f.clone() });
    }
    tx.commit()
        .await
        .inspect_err(|e| warn!(target: PROGRESS_LOG_TARGET, "fashion wear commit failed: {}", e))?;
    Ok(confirmed_fashions)
}

pub(crate) async fn replace_pets(
    pool: &PgPool,
    character_id: i64,
    pets: &[PetInfo],
    active_pet_id: i32,
) -> Result<(), sqlx::Error> {
    let mut tx = pool
        .begin()
        .await
        .inspect_err(|e| warn!(target: PROGRESS_LOG_TARGET, "pet sync begin failed: {}", e))?;
    sqlx::query("DELETE FROM character_pets WHERE character_id = $1")
        .bind(character_id)
        .execute(&mut *tx)
        .await
        .inspect_err(|e| warn!(target: PROGRESS_LOG_TARGET, "pet sync delete failed: {}", e))?;
    for p in pets {
        sqlx::query(
            "INSERT INTO character_pets (character_id, config_id, level, star) VALUES ($1, $2, $3, $4)",
        )
        .bind(character_id)
        .bind(p.config_id)
        .bind(p.level)
        .bind(p.star)
        .execute(&mut *tx)
        .await
        .inspect_err(|e| warn!(target: PROGRESS_LOG_TARGET, "pet sync insert failed: {}", e))?;
    }
    sqlx::query("UPDATE characters SET active_pet_id = $2, updated_at = NOW() WHERE id = $1")
        .bind(character_id)
        .bind(active_pet_id)
        .execute(&mut *tx)
        .await
        .inspect_err(|e| warn!(target: PROGRESS_LOG_TARGET, "active pet update failed: {}", e))?;
    tx.commit()
        .await
        .inspect_err(|e| warn!(target: PROGRESS_LOG_TARGET, "pet sync commit failed: {}", e))?;
    Ok(())
}
