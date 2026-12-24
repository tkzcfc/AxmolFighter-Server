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
    pub current_weapon_id: i32,
}

pub(crate) async fn lock_profession(
    tx: &mut Transaction<'_, Postgres>,
    character_id: i64,
    account_id: i64,
) -> Result<Option<LockedProfession>, sqlx::Error> {
    sqlx::query_as::<_, LockedProfession>(
        "SELECT class_id, profession_id, current_weapon_id FROM characters WHERE id = $1 AND player_id = $2 FOR UPDATE",
    )
    .bind(character_id)
    .bind(account_id)
    .fetch_optional(&mut **tx)
    .await
}

pub(crate) fn validate_slots(
    tables: &GameTables,
    slots: &[SkillSlotInfo],
) -> Result<(), HotbarError> {
    tables.validate_hotbar(slots)?;
    for slot in slots.iter().filter(|slot| slot.leaf_id != 0) {
        tables
            .validate_hotbar_leaf(slot.leaf_id)
            .map_err(|_| HotbarError::InvalidLeafId)?;
    }
    Ok(())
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
    InvalidWeapon,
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
    expected_weapon: Option<i32>,
    target: ProfessionId,
) -> Result<(ProfessionId, Vec<SkillSlotInfo>), ProfessionTxError> {
    let mut tx = pool.begin().await?;
    let Some(current) = lock_profession(&mut tx, character_id, account_id).await? else {
        return Err(ProfessionTxError::CharacterNotOwned);
    };

    let class_id = CharacterClassId(current.class_id);
    let weapon = current.current_weapon_id;
    if expected_weapon != Some(weapon) {
        return Err(ProfessionTxError::InvalidWeapon);
    }
    let current = ProfessionId(current.profession_id);
    let action = tables
        .profession_change(class_id, current, target)
        .map_err(ProfessionTxError::Rule)?;
    tables
        .validate_weapon_selection(target.0, weapon)
        .map_err(|_| ProfessionTxError::InvalidWeapon)?;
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

    validate_slots(tables, &slots).map_err(ProfessionTxError::Hotbar)?;
    tx.commit().await?;
    Ok((target, slots))
}
