use protocol::types::SkillSlotInfo;
use sqlx::{PgPool, Postgres, Transaction};

use super::progress::SkillSlotRow;
use crate::tables::{
    CharacterClassId, GameTables, HotbarError, ProfessionChange, ProfessionError, ProfessionId,
};

#[derive(sqlx::FromRow)]
pub(crate) struct LockedProfession {
    pub class_id: i32,
    pub profession_id: i32,
}

pub(crate) async fn lock_profession(
    tx: &mut Transaction<'_, Postgres>,
    character_id: i64,
    account_id: i64,
) -> Result<Option<LockedProfession>, sqlx::Error> {
    sqlx::query_as::<_, LockedProfession>(
        "SELECT class_id, profession_id FROM characters WHERE id = $1 AND player_id = $2 FOR UPDATE",
    )
    .bind(character_id)
    .bind(account_id)
    .fetch_optional(&mut **tx)
    .await
}

pub(crate) enum SkillSlotsReplaceError {
    Delete(sqlx::Error),
    Insert(sqlx::Error),
}

/// 职业变更和手动保存都须持有当前角色行锁，替换失败时由调用方的事务一起回滚。
pub(crate) async fn replace_skill_slots(
    tx: &mut Transaction<'_, Postgres>,
    character_id: i64,
    slots: &[SkillSlotInfo],
) -> Result<(), SkillSlotsReplaceError> {
    sqlx::query("DELETE FROM character_skill_slots WHERE character_id = $1")
        .bind(character_id)
        .execute(&mut **tx)
        .await
        .map_err(SkillSlotsReplaceError::Delete)?;
    for slot in slots {
        sqlx::query(
            "INSERT INTO character_skill_slots (character_id, slot, leaf_id) VALUES ($1, $2, $3)",
        )
        .bind(character_id)
        .bind(slot.slot)
        .bind(slot.leaf_id)
        .execute(&mut **tx)
        .await
        .map_err(SkillSlotsReplaceError::Insert)?;
    }
    Ok(())
}

pub(crate) enum ProfessionTxError {
    Rule(ProfessionError),
    Hotbar(HotbarError),
    CharacterNotOwned,
    Database(sqlx::Error),
}

impl From<sqlx::Error> for ProfessionTxError {
    fn from(value: sqlx::Error) -> Self {
        Self::Database(value)
    }
}

impl From<SkillSlotsReplaceError> for ProfessionTxError {
    fn from(error: SkillSlotsReplaceError) -> Self {
        match error {
            SkillSlotsReplaceError::Delete(e) | SkillSlotsReplaceError::Insert(e) => {
                Self::Database(e)
            }
        }
    }
}

pub(crate) async fn change_profession_tx(
    pool: &PgPool,
    tables: &GameTables,
    account_id: i64,
    character_id: i64,
    target: ProfessionId,
) -> Result<(ProfessionId, Vec<SkillSlotInfo>), ProfessionTxError> {
    let mut tx = pool.begin().await?;
    let Some(current) = lock_profession(&mut tx, character_id, account_id).await? else {
        return Err(ProfessionTxError::CharacterNotOwned);
    };

    let class_id = CharacterClassId(current.class_id);
    let current = ProfessionId(current.profession_id);
    let action = tables
        .profession_change(class_id, current, target)
        .map_err(ProfessionTxError::Rule)?;
    let slots = match action {
        ProfessionChange::Unchanged => {
            let saved = sqlx::query_as::<_, SkillSlotRow>(
                "SELECT slot, leaf_id FROM character_skill_slots WHERE character_id = $1 ORDER BY slot ASC",
            )
            .bind(character_id)
            .fetch_all(&mut *tx)
            .await?;
            let saved: Vec<SkillSlotInfo> = saved
                .into_iter()
                .map(|row| SkillSlotInfo {
                    slot: row.slot,
                    leaf_id: row.leaf_id,
                })
                .collect();
            if saved.is_empty() {
                tables
                    .default_hotbar_full(current)
                    .ok_or(ProfessionTxError::Rule(ProfessionError::MissingLoadout))?
            } else {
                tables
                    .validate_hotbar(&saved)
                    .map_err(ProfessionTxError::Hotbar)?;
                saved
            }
        }
        ProfessionChange::Replace(defaults) => {
            sqlx::query(
                "UPDATE characters SET profession_id = $2, updated_at = NOW() WHERE id = $1",
            )
            .bind(character_id)
            .bind(target.0)
            .execute(&mut *tx)
            .await?;
            replace_skill_slots(&mut tx, character_id, &defaults).await?;
            defaults
        }
    };

    tx.commit().await?;
    Ok((target, slots))
}
