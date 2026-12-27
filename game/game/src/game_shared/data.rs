use crate::values::CharacterProgress;
use std::collections::HashMap;
use std::sync::atomic::Ordering;

use protocol::types::{
    CharacterInfo, CharacterRoster, EquipmentInfo, FashionInfo, PetInfo, SkillSlotInfo,
    TownFashionItem,
};

use super::GameShared;
use crate::repository::character::{self, CharacterRow};
use crate::repository::{self, progress};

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

    pub async fn load_character_lists(
        &self,
        character_id: i64,
    ) -> Result<(Vec<FashionInfo>, Vec<EquipmentInfo>), sqlx::Error> {
        let mut map = self.load_lists_for_ids(&[character_id]).await?;
        Ok(map.remove(&character_id).unwrap_or_default())
    }

    async fn load_character_progress(
        &self,
        character_id: i64,
    ) -> Result<CharacterProgress, sqlx::Error> {
        let rows = progress::load_progress(&self.pool, character_id).await?;
        Ok(CharacterProgress {
            skill_slots: rows
                .skill_slots
                .into_iter()
                .map(|row| SkillSlotInfo {
                    slot: row.slot,
                    leaf_id: row.leaf_id,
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
        })
    }

    pub async fn load_character_by_id(
        &self,
        character_id: i64,
    ) -> Result<Option<CharacterInfo>, sqlx::Error> {
        let row = character::load_character_row(&self.pool, character_id).await?;
        let Some(row) = row else {
            return Ok(None);
        };
        crate::mapping::validate_character_loadout(
            &self.tables,
            row.id,
            row.class_id,
            row.profession_id,
            row.current_weapon_id,
        )?;

        let (fashions, equipments) = self.load_character_lists(character_id).await?;
        let progress = self.load_character_progress(character_id).await?;
        if !progress.skill_slots.is_empty() {
            crate::repository::skills::validate_slots(&self.tables, &progress.skill_slots)
                .map_err(|err| {
                    sqlx::Error::Protocol(format!("character {character_id}: {}", err.message()))
                })?;
        }
        Ok(Some(row_to_character(row, fashions, equipments, progress)))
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

    async fn load_lists_for_ids(
        &self,
        ids: &[i64],
    ) -> Result<HashMap<i64, (Vec<FashionInfo>, Vec<EquipmentInfo>)>, sqlx::Error> {
        let mut lists = HashMap::new();
        for id in ids {
            lists.insert(*id, (Vec::new(), Vec::new()));
        }
        if ids.is_empty() {
            return Ok(lists);
        }
        let fashion_rows = character::load_fashions(&self.pool, ids).await?;
        for (id, character_id, config_id, position, worn) in fashion_rows {
            if let Some((fashions, _)) = lists.get_mut(&character_id) {
                fashions.push(FashionInfo {
                    id,
                    config_id,
                    position,
                    worn,
                });
            }
        }
        let equip_rows = character::load_equipments(&self.pool, ids).await?;
        for (id, owner_id, config_id, enhance_level, refine_level, slot) in equip_rows {
            if let Some((_, equipments)) = lists.get_mut(&owner_id) {
                equipments.push(EquipmentInfo {
                    id,
                    config_id,
                    enhance_level,
                    refine_level,
                    enchant_props: vec![],
                    slot,
                });
            }
        }
        Ok(lists)
    }
}

fn row_to_character(
    row: CharacterRow,
    fashions: Vec<FashionInfo>,
    equipments: Vec<EquipmentInfo>,
    progress: CharacterProgress,
) -> CharacterInfo {
    crate::mapping::character_to_proto(
        row.id,
        row.name,
        row.class_id,
        row.profession_id,
        row.current_weapon_id,
        row.active_pet_id,
        row.gender,
        row.level,
        row.exp,
        row.gold,
        row.hair_fashion_id,
        row.clothes_fashion_id,
        row.skin_fashion_id,
        fashions,
        equipments,
        progress,
    )
}
