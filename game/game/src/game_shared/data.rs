use crate::values::CharacterProgress;
use std::collections::HashMap;
use std::sync::atomic::Ordering;

use protocol::types::{
    CharacterRoster, CharacterSnapshot, InventoryInfo, PetInfo, SkillSlotInfo, TownFashionItem,
};

use super::GameShared;
use crate::player::character::prologue;
use crate::repository::character;
use crate::repository::{self, progress, skills, transfer_completion};

/// 选角与已绑定角色的核对读需区分异常来源，二者均不允许猜测旧档进度。
#[derive(Clone, Copy, Debug)]
pub(crate) enum SnapshotLoad {
    Select,
    ReadOnly,
}

impl GameShared {
    pub async fn next_battle_id(&self) -> Result<u32, sqlx::Error> {
        repository::next_battle_id(&self.pool).await
    }

    pub fn next_random_seed(&self) -> u64 {
        loop {
            let seed = self.random_seed_counter.fetch_add(1, Ordering::Relaxed);
            if seed != 0 {
                return seed;
            }
        }
    }

    pub async fn query_max_character_count(&self) -> Result<i32, sqlx::Error> {
        character::query_max_character_count(&self.pool).await
    }

    /// 仅在决斗替换请求目标前核验请求角色，实际装载仍须独立验证归属。
    pub(crate) async fn owns_character(
        &self,
        player_id: i64,
        character_id: i64,
    ) -> Result<bool, sqlx::Error> {
        character::owns_character(&self.pool, player_id, character_id).await
    }

    pub(crate) async fn load_character_snapshot(
        &self,
        player_id: i64,
        character_id: i64,
        mode: SnapshotLoad,
    ) -> Result<Option<CharacterSnapshot>, sqlx::Error> {
        let mut tx = self
            .pool
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await?;
        let Some(keys) =
            transfer_completion::lock_and_read_transfer_completions(&mut tx, player_id, character_id)
                .await?
        else {
            return Ok(None);
        };
        let completions = skills::parse_transfer_completions(keys)?;
        let row = character::load_character_row(&mut tx, player_id, character_id).await?;
        let prologue = prologue::load_mark(&mut tx, player_id, character_id).await?;
        let rows = progress::load_progress(&mut tx, character_id).await?;
        // 历史迁移曾清空整张技能栏表，零行不能证明是新角色。
        if rows.skill_slots.is_empty() {
            return Err(sqlx::Error::Protocol(format!(
                "{mode:?}: character {character_id} has no saved skill slots and requires review"
            )));
        }
        let progress = CharacterProgress {
            skill_slots: rows
                .skill_slots
                .into_iter()
                .map(|s| SkillSlotInfo {
                    slot: s.slot,
                    leaf_id: s.leaf_id,
                })
                .collect(),
            story_seen: rows.story_seen,
            pets: rows
                .pets
                .into_iter()
                .map(|(config_id, level, star)| PetInfo {
                    config_id,
                    level,
                    star,
                })
                .collect(),
        };
        let inventory = InventoryInfo {
            items: character::load_items(&mut tx, character_id).await?,
            equipments: character::load_equipments(&mut tx, character_id).await?,
            fashions: character::load_fashions(&mut tx, character_id).await?,
        };
        let snapshot = crate::mapping::character_snapshot(
            &self.tables,
            player_id,
            row,
            progress,
            inventory,
            prologue,
            &completions,
        )?;
        tx.commit().await?;
        Ok(Some(snapshot))
    }

    pub async fn load_roster(&self, player_id: i64) -> Result<CharacterRoster, sqlx::Error> {
        let mut tx = self
            .pool
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await?;
        let max_count = character::lock_roster(&mut tx, player_id).await?;
        let rows = character::load_summary_rows(&mut tx, player_id).await?;
        if rows.len() > max_count as usize {
            return Err(sqlx::Error::Protocol(
                "character roster exceeds account limit".into(),
            ));
        }
        let mut worn = HashMap::<i64, Vec<TownFashionItem>>::new();
        if !rows.is_empty() {
            let ids: Vec<_> = rows.iter().map(|row| row.id).collect();
            for (id, position, config_id) in character::load_worn_fashions(&mut tx, &ids).await? {
                worn.entry(id).or_default().push(TownFashionItem {
                    position,
                    config_id,
                });
            }
        }
        let mut characters = Vec::with_capacity(rows.len());
        let mut previous = 0;
        for row in rows {
            if row.id <= previous {
                return Err(sqlx::Error::Protocol(
                    "invalid character roster order".into(),
                ));
            }
            previous = row.id;
            let fashions = worn.remove(&row.id).unwrap_or_default();
            characters.push(crate::mapping::character_summary(
                &self.tables,
                player_id,
                row,
                fashions,
            )?);
        }
        if !worn.is_empty() {
            return Err(sqlx::Error::Protocol("unowned fashion in roster".into()));
        }
        tx.commit().await?;
        Ok(CharacterRoster {
            player_id,
            characters,
        })
    }
}
