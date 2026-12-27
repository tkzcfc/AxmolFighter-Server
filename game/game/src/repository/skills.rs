use protocol::types::SkillSlotInfo;
use sqlx::{Postgres, Transaction};

use super::progress::SkillSlotRow;
use crate::account::SelectionRef;
use crate::tables::{CharacterClassId, GameTables, HotbarError, ProfessionId};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WeaponId(pub i32);

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Loadout {
    pub class: CharacterClassId,
    pub profession: ProfessionId,
    pub weapon: WeaponId,
    pub slots: Vec<SkillSlotInfo>,
}

/// 所有装配写入先锁同一父行，再以新语句读取槽位。零行和残缺行都交给上层拒绝。
pub(crate) async fn lock_loadout(
    tx: &mut Transaction<'_, Postgres>,
    owner: SelectionRef,
) -> Result<Option<Loadout>, sqlx::Error> {
    let Some(row) = lock_profession(tx, owner.character_id, owner.player_id).await? else {
        return Ok(None);
    };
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
        profession: ProfessionId(row.profession_id),
        weapon: WeaponId(row.current_weapon_id),
        slots,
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
