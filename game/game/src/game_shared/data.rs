use crate::values::CharacterProgress;
use std::collections::HashMap;
use std::sync::atomic::Ordering;

use protocol::types::{
    ArmamentInfo, ArtifactSlotInfo, CharacterInfo, EquipmentInfo, FashionInfo, PetInfo,
    SkillLevelInfo, SkillSlotInfo,
};

use super::GameShared;
use crate::repository::character::{self, CharacterRow};
use crate::repository::{self, progress};
use crate::tables::{CharacterClassId, ProfessionId};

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

    pub async fn load_character_progress(
        &self,
        character_id: i64,
    ) -> Result<CharacterProgress, sqlx::Error> {
        let rows = progress::load_progress(&self.pool, character_id).await?;
        let skill_levels = rows
            .skill_levels
            .into_iter()
            .map(|row| SkillLevelInfo {
                leaf_id: row.leaf_id,
                level: row.level,
            })
            .collect();
        let artifact_slots: Vec<_> = rows
            .artifact_slots
            .into_iter()
            .map(|(slot, armament_id, occupation, star)| ArtifactSlotInfo {
                slot,
                armament_id,
                occupation,
                star,
            })
            .collect();
        crate::artifact_slots::validate_for_character(
            &self.tables,
            CharacterClassId(rows.class_id),
            ProfessionId(rows.profession_id),
            &artifact_slots,
        )
        .and_then(|()| {
            crate::artifact_slots::validate_owned(
                &artifact_slots,
                &rows.armaments.iter().map(|row| row.0).collect::<Vec<_>>(),
            )
        })
        .map_err(|err| {
            sqlx::Error::Protocol(format!("character {character_id}: {}", err.message()))
        })?;

        Ok(CharacterProgress {
            armaments: rows
                .armaments
                .into_iter()
                .map(
                    |(config_id, level, star, grade, skin_id, skill_id)| ArmamentInfo {
                        config_id,
                        level,
                        star,
                        grade,
                        skin_id,
                        skill_id,
                    },
                )
                .collect(),
            armament_appearance_id: rows.armament_appearance_id,
            skill_slots: rows
                .skill_slots
                .into_iter()
                .map(|row| SkillSlotInfo {
                    slot: row.slot,
                    leaf_id: row.leaf_id,
                })
                .collect(),
            skill_levels,
            story_seen: rows.story_seen,
            artifact_slots,
            pets: rows
                .pets
                .into_iter()
                .map(|(config_id, level, star)| PetInfo {
                    config_id,
                    level,
                    star,
                })
                .collect(),
            active_pet_id: rows.active_pet_id,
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
        self.validate_character_profession(&row)?;

        let (fashions, equipments) = self.load_character_lists(character_id).await?;
        let mut progress = self.load_character_progress(character_id).await?;
        progress.skill_levels = self
            .tables
            .confirmed_skill_levels(ProfessionId(row.profession_id), &progress.skill_levels);
        Ok(Some(row_to_character(row, fashions, equipments, progress)))
    }

    pub async fn load_characters_for_player(
        &self,
        player_id: i64,
    ) -> Result<Vec<CharacterInfo>, sqlx::Error> {
        let rows = character::load_character_rows_for_player(&self.pool, player_id).await?;

        let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
        let mut lists = self.load_lists_for_ids(&ids).await?;
        let mut levels: HashMap<i64, Vec<SkillLevelInfo>> = HashMap::new();
        for row in character::load_skill_levels(&self.pool, &ids).await? {
            levels
                .entry(row.character_id)
                .or_default()
                .push(SkillLevelInfo {
                    leaf_id: row.leaf_id,
                    level: row.level,
                });
        }
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            self.validate_character_profession(&row)?;
            let (fashions, equipments) = lists.remove(&row.id).unwrap_or_default();
            let skill_levels = self.tables.confirmed_skill_levels(
                ProfessionId(row.profession_id),
                &levels.remove(&row.id).unwrap_or_default(),
            );
            // 列表也返回确认的养成等级，其余重进度由选角加载。
            out.push(row_to_character(
                row,
                fashions,
                equipments,
                CharacterProgress {
                    skill_levels,
                    ..Default::default()
                },
            ));
        }
        Ok(out)
    }

    fn validate_character_profession(&self, row: &CharacterRow) -> Result<(), sqlx::Error> {
        self.tables
            .validate_profession(
                CharacterClassId(row.class_id),
                ProfessionId(row.profession_id),
            )
            .map(|_| ())
            .map_err(|err| {
                sqlx::Error::Protocol(format!(
                    "character {} has invalid profession {} for class {}: {}",
                    row.id,
                    row.profession_id,
                    row.class_id,
                    err.message(),
                ))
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
    mut progress: CharacterProgress,
) -> CharacterInfo {
    // Prefer columns from characters row when progress was not separately loaded.
    if progress.armament_appearance_id == 0 {
        progress.armament_appearance_id = row.armament_appearance_id;
    }
    if progress.active_pet_id == 0 {
        progress.active_pet_id = row.active_pet_id;
    }
    crate::mapping::character_to_proto(
        row.id,
        row.name,
        row.class_id,
        row.profession_id,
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
