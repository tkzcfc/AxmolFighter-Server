use sqlx::PgPool;

use crate::tables::{CharacterClassId, GameTables};

#[derive(sqlx::FromRow)]
pub(crate) struct CharacterRow {
    pub id: i64,
    pub name: String,
    pub class_id: i32,
    pub gender: i32,
    pub level: i32,
    pub exp: i64,
    pub gold: i64,
    pub hair_fashion_id: i32,
    pub clothes_fashion_id: i32,
    pub skin_fashion_id: i32,
    pub armament_appearance_id: i32,
    pub active_pet_id: i32,
    pub profession_id: i32,
}

pub(crate) async fn load_character_row(
    pool: &PgPool,
    character_id: i64,
) -> Result<Option<CharacterRow>, sqlx::Error> {
    sqlx::query_as::<_, CharacterRow>(
        "SELECT id, name, class_id, gender, level, exp, gold, hair_fashion_id, clothes_fashion_id, skin_fashion_id, \
         armament_appearance_id, active_pet_id, profession_id FROM characters WHERE id = $1",
    )
    .bind(character_id)
    .fetch_optional(pool)
    .await
}

pub(crate) async fn load_character_rows_for_player(
    pool: &PgPool,
    player_id: i64,
) -> Result<Vec<CharacterRow>, sqlx::Error> {
    sqlx::query_as::<_, CharacterRow>(
        "SELECT id, name, class_id, gender, level, exp, gold, hair_fashion_id, clothes_fashion_id, skin_fashion_id, \
         armament_appearance_id, active_pet_id, profession_id FROM characters WHERE player_id = $1 ORDER BY id ASC",
    )
    .bind(player_id)
    .fetch_all(pool)
    .await
}

/// 只回填迁移新增的空列；已经保存但未知或跨 class 的职业必须在加载时拒绝。
pub(crate) async fn backfill_character_professions(
    pool: &PgPool,
    tables: &GameTables,
) -> anyhow::Result<()> {
    let mut tx = pool.begin().await?;
    let rows = sqlx::query_as::<_, (i64, i32)>(
        "SELECT id, class_id FROM characters WHERE profession_id IS NULL FOR UPDATE",
    )
    .fetch_all(&mut *tx)
    .await?;
    for (character_id, class_id) in rows {
        let profession = tables
            .base_profession(CharacterClassId(class_id))
            .ok_or_else(|| {
                anyhow::anyhow!("character {character_id}: class {class_id} has no base profession")
            })?;
        sqlx::query("UPDATE characters SET profession_id = $2 WHERE id = $1")
            .bind(character_id)
            .bind(profession.0)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("ALTER TABLE characters ALTER COLUMN profession_id SET NOT NULL")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// 该设置由迁移写入；缺失视为数据错误，不回退默认值。
pub(crate) async fn query_max_character_count(pool: &PgPool) -> Result<i32, sqlx::Error> {
    let v = sqlx::query_scalar::<_, i64>(
        "SELECT value_int FROM server_settings WHERE key = 'max_character_count'",
    )
    .fetch_one(pool)
    .await?;
    i32::try_from(v).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}

pub(crate) async fn load_fashions(
    pool: &PgPool,
    ids: &[i64],
) -> Result<Vec<(i64, i64, i32, i32, bool)>, sqlx::Error> {
    sqlx::query_as::<_, (i64, i64, i32, i32, bool)>(
        "SELECT id, character_id, config_id, position, worn FROM character_fashions \
         WHERE character_id = ANY($1) ORDER BY id ASC",
    )
    .bind(ids)
    .fetch_all(pool)
    .await
}

pub(crate) async fn load_equipments(
    pool: &PgPool,
    ids: &[i64],
) -> Result<Vec<(i64, i64, i64, i32, i32, i32)>, sqlx::Error> {
    sqlx::query_as::<_, (i64, i64, i64, i32, i32, i32)>(
        "SELECT id, owner_character_id, config_id, enhance_level, refine_level, slot \
         FROM equipments WHERE owner_character_id = ANY($1) ORDER BY id ASC",
    )
    .bind(ids)
    .fetch_all(pool)
    .await
}

#[derive(sqlx::FromRow)]
pub(crate) struct CharacterSkillLevelRow {
    pub character_id: i64,
    pub leaf_id: i32,
    pub level: i32,
}

pub(crate) async fn load_skill_levels(
    pool: &PgPool,
    ids: &[i64],
) -> Result<Vec<CharacterSkillLevelRow>, sqlx::Error> {
    sqlx::query_as::<_, CharacterSkillLevelRow>(
        "SELECT character_id, leaf_id, level FROM character_skill_levels WHERE character_id = ANY($1) ORDER BY leaf_id ASC",
    )
    .bind(ids)
    .fetch_all(pool)
    .await
}
