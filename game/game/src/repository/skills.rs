use std::collections::HashSet;

use protocol::types::{ProfessionSkillAuthorization, SkillSlotInfo};
use sqlx::{Postgres, Transaction};

use super::progress::SkillSlotRow;
use crate::account::SelectionRef;
use crate::tables::{
    CharacterClassId, GameTables, HotbarError, ProfessionId, TransferCompletionKey,
    TransferQualification,
};

#[derive(sqlx::FromRow)]
pub(crate) struct LockedProfession {
    pub class_id: i32,
    pub profession_id: i32,
    pub current_weapon_id: i32,
    pub level: i32,
}

pub(crate) async fn lock_profession(
    tx: &mut Transaction<'_, Postgres>,
    character_id: i64,
    account_id: i64,
) -> Result<Option<LockedProfession>, sqlx::Error> {
    sqlx::query_as::<_, LockedProfession>(
        "SELECT class_id, profession_id, current_weapon_id, level FROM characters WHERE id = $1 AND player_id = $2 FOR UPDATE",
    )
    .bind(character_id)
    .bind(account_id)
    .fetch_optional(&mut **tx)
    .await
}

pub(crate) fn parse_transfer_completions(
    keys: Vec<String>,
) -> Result<HashSet<TransferCompletionKey>, sqlx::Error> {
    keys.iter()
        .map(|key| {
            TransferCompletionKey::parse(key)
                .map_err(|error| sqlx::Error::Protocol(error.to_string()))
        })
        .collect()
}

pub(crate) fn confirmed_authorization(
    tables: &GameTables,
    who: &TransferQualification<'_>,
) -> ProfessionSkillAuthorization {
    ProfessionSkillAuthorization {
        confirmed_rule_ids: tables
            .confirmed_profession_skill_access_rule_ids(who)
            .into_iter()
            .map(|id| id.0)
            .collect(),
    }
}

pub(crate) fn valid_authorization_shape(authorization: &ProfessionSkillAuthorization) -> bool {
    let ids = &authorization.confirmed_rule_ids;
    ids.iter().all(|&id| id > 0) && ids.windows(2).all(|pair| pair[0] < pair[1])
}

/// Only a server-confirmed projection is accepted here, never request data.
/// Rebind the rule IDs to the exact configured branch, class and level before
/// validating room entries; an empty proof cannot synthesize a receipt.
pub(crate) fn validate_projected_loadout(
    tables: &GameTables,
    class: CharacterClassId,
    profession: ProfessionId,
    level: i32,
    authorization: &ProfessionSkillAuthorization,
    slots: &[SkillSlotInfo],
    weapon: i32,
) -> anyhow::Result<()> {
    let mut completions = HashSet::new();
    if !authorization.confirmed_rule_ids.is_empty() {
        let key = tables
            .profession_skill_completion_key(profession)
            .ok_or_else(|| anyhow::anyhow!("unexpected profession skill authorization"))?;
        completions.insert(key.clone());
    }
    let who = TransferQualification {
        base_class: class,
        current_profession: profession,
        level,
        confirmed_completions: &completions,
    };
    anyhow::ensure!(
        confirmed_authorization(tables, &who) == *authorization,
        "profession skill authorization does not match character"
    );
    tables.validate_authorized_character_loadout(&who, slots, weapon)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WeaponId(pub i32);

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Loadout {
    pub class: CharacterClassId,
    pub level: i32,
    pub profession: ProfessionId,
    pub weapon: WeaponId,
    pub slots: Vec<SkillSlotInfo>,
    pub confirmed_completions: HashSet<TransferCompletionKey>,
}

impl Loadout {
    pub(crate) fn qualification(&self) -> TransferQualification<'_> {
        TransferQualification {
            base_class: self.class,
            current_profession: self.profession,
            level: self.level,
            confirmed_completions: &self.confirmed_completions,
        }
    }
}

/// 所有装配写入先锁同一父行，再以新语句读取槽位。零行和残缺行都交给上层拒绝。
pub(crate) async fn lock_loadout(
    tx: &mut Transaction<'_, Postgres>,
    owner: SelectionRef,
) -> Result<Option<Loadout>, sqlx::Error> {
    let Some(keys) = super::transfer_completion::lock_and_read_transfer_completions(
        tx, owner.player_id, owner.character_id,
    ).await? else {
        return Ok(None);
    };
    let row = lock_profession(tx, owner.character_id, owner.player_id).await?
        .ok_or(sqlx::Error::RowNotFound)?;
    let slots = sqlx::query_as::<_, SkillSlotRow>(
        "SELECT slot, leaf_id FROM character_skill_slots WHERE character_id = $1 ORDER BY slot FOR UPDATE",
    )
    .bind(owner.character_id)
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .map(|row| SkillSlotInfo {slot: row.slot, leaf_id: row.leaf_id})
    .collect();
    Ok(Some(Loadout {
        class: CharacterClassId(row.class_id),
        level: row.level,
        profession: ProfessionId(row.profession_id),
        weapon: WeaponId(row.current_weapon_id),
        slots,
        confirmed_completions: parse_transfer_completions(keys)?,
    }))
}

/// 职业与手动保存共用整组覆盖，任一步失败由持有父行锁的调用者一起回滚。
pub(crate) async fn replace_skill_slots(
    tx: &mut Transaction<'_, Postgres>,
    character_id: i64,
    slots: &[SkillSlotInfo],
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM character_skill_slots WHERE character_id = $1")
        .bind(character_id)
        .execute(&mut **tx)
        .await?;
    let (ids, leaves): (Vec<_>, Vec<_>) = slots.iter().map(|s| (s.slot, s.leaf_id)).unzip();
    sqlx::query(
        "INSERT INTO character_skill_slots (character_id, slot, leaf_id) \
         SELECT $1, slot, leaf_id FROM unnest($2::int[], $3::int[]) AS requested(slot, leaf_id)",
    )
    .bind(character_id)
    .bind(ids)
    .bind(leaves)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// 返回锁内回读的实际值，禁止把被触发器改写或未完整写入的目标当作确认值。
pub(crate) async fn store_loadout(
    tx: &mut Transaction<'_, Postgres>,
    owner: SelectionRef,
    current: Loadout,
    target: Loadout,
) -> Result<Loadout, sqlx::Error> {
    if current == target {
        return Ok(current);
    }
    if target.profession != current.profession {
        sqlx::query("UPDATE characters SET profession_id = $2, updated_at = NOW() WHERE id = $1")
            .bind(owner.character_id)
            .bind(target.profession.0)
            .execute(&mut **tx)
            .await?;
    }
    if target.weapon != current.weapon {
        sqlx::query(
            "UPDATE characters SET current_weapon_id = $2, updated_at = NOW() WHERE id = $1",
        )
        .bind(owner.character_id)
        .bind(target.weapon.0)
        .execute(&mut **tx)
        .await?;
    }
    if target.slots != current.slots {
        replace_skill_slots(tx, owner.character_id, &target.slots).await?;
    }
    lock_loadout(tx, owner)
        .await?
        .filter(|saved| *saved == target)
        .ok_or_else(|| {
            sqlx::Error::Protocol("persisted loadout differs from requested values".into())
        })
}
