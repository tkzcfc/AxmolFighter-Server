use protocol::types::PetInfo;
use sqlx::{Postgres, Transaction};

pub(crate) async fn load_pets(
    tx: &mut Transaction<'_, Postgres>,
    character_id: i64,
) -> Result<Vec<(i32, i32, i32)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT config_id, level, star FROM character_pets WHERE character_id = $1 ORDER BY config_id ASC",
    )
    .bind(character_id)
    .fetch_all(&mut **tx)
    .await
}

/// 父行锁覆盖读取、合并和确认。查询和重新选角采用相同的稳定顺序。
pub(crate) async fn current(
    tx: &mut Transaction<'_, Postgres>,
    character_id: i64,
) -> Result<(Vec<PetInfo>, i32), sqlx::Error> {
    let active = sqlx::query_scalar("SELECT active_pet_id FROM characters WHERE id = $1")
        .bind(character_id)
        .fetch_one(&mut **tx)
        .await?;
    let pets = load_pets(tx, character_id)
        .await?
        .into_iter()
        .map(|(config_id, level, star)| PetInfo {
            config_id,
            level,
            star,
        })
        .collect();
    Ok((pets, active))
}

/// 只更新发生变化的已有配置行。任何目标缺失、被改写或跟随未保存都要回滚。
pub(crate) async fn update(
    tx: &mut Transaction<'_, Postgres>,
    character_id: i64,
    changed: &[PetInfo],
    active_pet_id: i32,
) -> Result<(), sqlx::Error> {
    if !changed.is_empty() {
        let mut updated: Vec<(i32, i32, i32)> = sqlx::query_as(
            "UPDATE character_pets AS p SET level = t.level, star = t.star
             FROM unnest($2::int[], $3::int[], $4::int[]) AS t(config_id, level, star)
             WHERE p.character_id = $1 AND p.config_id = t.config_id
             RETURNING p.config_id, p.level, p.star",
        )
        .bind(character_id)
        .bind(changed.iter().map(|p| p.config_id).collect::<Vec<_>>())
        .bind(changed.iter().map(|p| p.level).collect::<Vec<_>>())
        .bind(changed.iter().map(|p| p.star).collect::<Vec<_>>())
        .fetch_all(&mut **tx)
        .await?;
        updated.sort_unstable_by_key(|row| row.0);
        if !updated
            .into_iter()
            .eq(changed.iter().map(|p| (p.config_id, p.level, p.star)))
        {
            return Err(sqlx::Error::Protocol("pet update mismatch".into()));
        }
    }
    let confirmed: i32 = sqlx::query_scalar(
        "UPDATE characters SET active_pet_id = $2, updated_at = NOW() WHERE id = $1 RETURNING active_pet_id",
    )
    .bind(character_id)
    .bind(active_pet_id)
    .fetch_one(&mut **tx)
    .await?;
    if confirmed != active_pet_id {
        return Err(sqlx::Error::Protocol("active pet update mismatch".into()));
    }
    Ok(())
}
