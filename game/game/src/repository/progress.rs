use protocol::types::{ArmamentInfo, FashionInfo, PetInfo};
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
    pub class_id: i32,
    pub profession_id: i32,
    pub armament_appearance_id: i32,
    pub active_pet_id: i32,
    pub armaments: Vec<(i32, i32, i32, i32, i32, i32)>,
    pub skill_slots: Vec<SkillSlotRow>,
    pub pets: Vec<(i32, i32, i32)>,
    pub skill_levels: Vec<SkillLevelRow>,
    pub story_seen: Vec<i64>,
    pub artifact_slots: Vec<(i32, i32, i32, i32)>,
}

pub(crate) async fn load_progress(
    pool: &PgPool,
    character_id: i64,
) -> Result<ProgressRows, sqlx::Error> {
    let (class_id, profession_id, armament_appearance_id, active_pet_id) = sqlx::query_as::<_, (i32, i32, i32, i32)>(
        "SELECT class_id, profession_id, armament_appearance_id, active_pet_id FROM characters WHERE id = $1",
    )
    .bind(character_id)
    .fetch_one(pool)
    .await?;

    let armaments = sqlx::query_as::<_, (i32, i32, i32, i32, i32, i32)>(
        "SELECT config_id, level, star, grade, skin_id, skill_id FROM character_armaments \
         WHERE character_id = $1 ORDER BY config_id ASC",
    )
    .bind(character_id)
    .fetch_all(pool)
    .await?;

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

    let artifact_slots = sqlx::query_as::<_, (i32, i32, i32, i32)>(
        "SELECT slot, armament_id, occupation, star FROM character_artifact_slots \
         WHERE character_id = $1 ORDER BY slot ASC",
    )
    .bind(character_id)
    .fetch_all(pool)
    .await?;

    Ok(ProgressRows {
        class_id,
        profession_id,
        armament_appearance_id,
        active_pet_id,
        armaments,
        skill_slots,
        pets,
        skill_levels,
        story_seen,
        artifact_slots,
    })
}

pub(crate) async fn lock_armament_owner(
    tx: &mut Transaction<'_, Postgres>,
    character_id: i64,
    account_id: i64,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar::<_, i64>(
        "SELECT id FROM characters WHERE id = $1 AND player_id = $2 FOR UPDATE",
    )
    .bind(character_id)
    .bind(account_id)
    .fetch_optional(&mut **tx)
    .await
}

pub(crate) async fn armament_references(
    tx: &mut Transaction<'_, Postgres>,
    character_id: i64,
) -> Result<Vec<i32>, sqlx::Error> {
    sqlx::query_scalar::<_, i32>(
        "SELECT armament_id FROM character_artifact_slots WHERE character_id = $1",
    )
    .bind(character_id)
    .fetch_all(&mut **tx)
    .await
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

pub(crate) async fn replace_armaments(
    tx: &mut Transaction<'_, Postgres>,
    character_id: i64,
    armaments: &[ArmamentInfo],
    appearance_id: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM character_armaments WHERE character_id = $1")
        .bind(character_id)
        .execute(&mut **tx)
        .await
        .inspect_err(
            |e| warn!(target: PROGRESS_LOG_TARGET, "armament sync delete failed: {}", e),
        )?;
    for a in armaments {
        sqlx::query(
            "INSERT INTO character_armaments \
             (character_id, config_id, level, star, grade, skin_id, skill_id) \
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(character_id)
        .bind(a.config_id)
        .bind(a.level)
        .bind(a.star)
        .bind(a.grade)
        .bind(a.skin_id)
        .bind(a.skill_id)
        .execute(&mut **tx)
        .await
        .inspect_err(
            |e| warn!(target: PROGRESS_LOG_TARGET, "armament sync insert failed: {}", e),
        )?;
    }
    sqlx::query(
        "UPDATE characters SET armament_appearance_id = $2, updated_at = NOW() WHERE id = $1",
    )
    .bind(character_id)
    .bind(appearance_id)
    .execute(&mut **tx)
    .await
    .inspect_err(
        |e| warn!(target: PROGRESS_LOG_TARGET, "armament appearance update failed: {}", e),
    )?;
    Ok(())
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
