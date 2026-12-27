use protocol::types::{PetInfo, SkillSlotInfo};
use sqlx::{Postgres, Transaction};

#[derive(sqlx::FromRow)]
pub(crate) struct SkillSlotRow {
    pub slot: i32,
    pub leaf_id: i32,
}

pub(crate) struct ProgressRows {
    pub skill_slots: Vec<SkillSlotRow>,
    pub pets: Vec<(i32, i32, i32)>,
    pub story_seen: Vec<i64>,
}

pub(crate) async fn load_progress(
    tx: &mut Transaction<'_, Postgres>,
    character_id: i64,
) -> Result<ProgressRows, sqlx::Error> {
    let skill_slots = sqlx::query_as::<_, SkillSlotRow>(
        "SELECT slot, leaf_id FROM character_skill_slots WHERE character_id = $1 ORDER BY slot ASC",
    )
    .bind(character_id)
    .fetch_all(&mut **tx)
    .await?;

    let pets = super::pets::load_pets(tx, character_id).await?;
    let story_seen = super::story::load_seen(tx, character_id).await?;

    Ok(ProgressRows {
        skill_slots,
        pets,
        story_seen,
    })
}

/// 只用于新建角色，冲突必须回滚整次创建，不覆盖已经存在的进度。
pub(crate) async fn insert_initial_progress(
    tx: &mut Transaction<'_, Postgres>,
    character_id: i64,
    slots: &[SkillSlotInfo],
    pets: &[PetInfo],
) -> Result<(), sqlx::Error> {
    let (slot_ids, leaves): (Vec<_>, Vec<_>) = slots.iter().map(|s| (s.slot, s.leaf_id)).unzip();
    let inserted = sqlx::query(
        "INSERT INTO character_skill_slots (character_id, slot, leaf_id) \
         SELECT $1, slot, leaf_id FROM unnest($2::int[], $3::int[]) AS initial(slot, leaf_id)",
    )
    .bind(character_id)
    .bind(slot_ids)
    .bind(leaves)
    .execute(&mut **tx)
    .await?;
    if inserted.rows_affected() != slots.len() as u64 {
        return Err(sqlx::Error::Protocol(
            "incomplete initial skill slots".into(),
        ));
    }
    let inserted = sqlx::query(
        "INSERT INTO character_pets (character_id, config_id, level, star) \
         SELECT $1, config_id, level, star FROM unnest($2::int[], $3::int[], $4::int[]) AS initial(config_id, level, star)",
    )
    .bind(character_id)
    .bind(pets.iter().map(|p| p.config_id).collect::<Vec<_>>())
    .bind(pets.iter().map(|p| p.level).collect::<Vec<_>>())
    .bind(pets.iter().map(|p| p.star).collect::<Vec<_>>())
    .execute(&mut **tx)
    .await?;
    if inserted.rows_affected() != pets.len() as u64 {
        return Err(sqlx::Error::Protocol("incomplete initial pets".into()));
    }
    Ok(())
}
