use std::collections::HashMap;
use std::sync::atomic::Ordering;

use protocol::types::{
    ArmamentInfo, ArtifactSlotInfo, CharacterInfo, DefaultSkin, EquipmentInfo, FashionInfo,
    PetInfo, SkillLevelInfo, SkillSlotInfo,
};

use super::GameShared;
use crate::tables::{CharacterClassId, GameTables, ProfessionId};

const POS_CLOTHES: i32 = 2;
const POS_HAIR: i32 = 4;
const POS_SKIN: i32 = 7;

/// id, name, class_id, gender, level, exp, gold,
/// hair, clothes, skin, armament_appearance_id, active_pet_id, profession_id
type CharacterRow = (
    i64,
    String,
    i32,
    i32,
    i32,
    i64,
    i64,
    i32,
    i32,
    i32,
    i32,
    i32,
    i32,
);

/// 只回填迁移新增的空列；已经保存但未知或跨 class 的职业必须在加载时拒绝。
pub(crate) async fn backfill_character_professions(
    pool: &sqlx::PgPool,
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

pub struct CharacterProgress {
    pub armaments: Vec<ArmamentInfo>,
    pub armament_appearance_id: i32,
    pub skill_slots: Vec<SkillSlotInfo>,
    pub skill_levels: Vec<SkillLevelInfo>,
    pub story_seen: Vec<i64>,
    /// 服务端确认的神器槽位；只含已占用位置，缺失行表示空槽，不补零。
    pub artifact_slots: Vec<ArtifactSlotInfo>,
    pub pets: Vec<PetInfo>,
    pub active_pet_id: i32,
}

impl Default for CharacterProgress {
    fn default() -> Self {
        Self {
            armaments: Vec::new(),
            armament_appearance_id: 0,
            skill_slots: Vec::new(),
            skill_levels: Vec::new(),
            story_seen: Vec::new(),
            artifact_slots: Vec::new(),
            pets: Vec::new(),
            active_pet_id: 0,
        }
    }
}

impl GameShared {
    /// 从数据库序列取下一个战斗 id：跨重启、跨 game 实例唯一。
    pub async fn next_battle_id(&self) -> Result<u32, sqlx::Error> {
        let id = sqlx::query_scalar::<_, i64>("SELECT nextval('battle_ids')")
            .fetch_one(&self.pool)
            .await?;
        u32::try_from(id).map_err(|e| sqlx::Error::Decode(Box::new(e)))
    }

    pub fn next_random_seed(&self) -> u64 {
        loop {
            let seed = self.random_seed_counter.fetch_add(1, Ordering::Relaxed);
            if seed != 0 {
                return seed;
            }
        }
    }

    /// 该设置由迁移写入；缺失视为数据错误，不回退默认值。
    pub async fn query_max_character_count(&self) -> Result<i32, sqlx::Error> {
        let v = sqlx::query_scalar::<_, i64>(
            "SELECT value_int FROM server_settings WHERE key = 'max_character_count'",
        )
        .fetch_one(&self.pool)
        .await?;
        i32::try_from(v).map_err(|e| sqlx::Error::Decode(Box::new(e)))
    }

    pub fn character_to_proto(
        character_id: i64,
        name: String,
        class_id: i32,
        profession_id: i32,
        gender: i32,
        level: i32,
        exp: i64,
        gold: i64,
        hair_id: i32,
        clothes_id: i32,
        skin_id: i32,
        fashions: Vec<FashionInfo>,
        equipments: Vec<EquipmentInfo>,
        progress: CharacterProgress,
    ) -> CharacterInfo {
        CharacterInfo {
            character_id,
            name,
            class_id,
            profession_id,
            gender,
            level,
            exp,
            gold,
            default_skins: default_skins_from_ids(hair_id, clothes_id, skin_id),
            fashions,
            equipments,
            armaments: progress.armaments,
            armament_appearance_id: progress.armament_appearance_id,
            skill_slots: progress.skill_slots,
            skill_levels: progress.skill_levels,
            story_seen: progress.story_seen,
            artifact_slots: progress.artifact_slots,
            pets: progress.pets,
            active_pet_id: progress.active_pet_id,
        }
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
        let (armament_appearance_id, active_pet_id) = sqlx::query_as::<_, (i32, i32)>(
            "SELECT armament_appearance_id, active_pet_id FROM characters WHERE id = $1",
        )
        .bind(character_id)
        .fetch_one(&self.pool)
        .await?;

        let arm_rows = sqlx::query_as::<_, (i32, i32, i32, i32, i32, i32)>(
            "SELECT config_id, level, star, grade, skin_id, skill_id FROM character_armaments \
             WHERE character_id = $1 ORDER BY config_id ASC",
        )
        .bind(character_id)
        .fetch_all(&self.pool)
        .await?;

        let slot_rows = sqlx::query_as::<_, (i32, i32)>(
            "SELECT slot, leaf_id FROM character_skill_slots WHERE character_id = $1 ORDER BY slot ASC",
        )
        .bind(character_id)
        .fetch_all(&self.pool)
        .await?;

        let pet_rows = sqlx::query_as::<_, (i32, i32, i32)>(
            "SELECT config_id, level, star FROM character_pets WHERE character_id = $1 ORDER BY config_id ASC",
        )
        .bind(character_id)
        .fetch_all(&self.pool)
        .await?;

        let skill_levels = sqlx::query_as::<_, (i32, i32)>(
            "SELECT leaf_id, level FROM character_skill_levels WHERE character_id = $1 ORDER BY leaf_id ASC",
        )
        .bind(character_id)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|(leaf_id, level)| SkillLevelInfo { leaf_id, level })
        .collect();

        let story_seen = sqlx::query_scalar::<_, i64>(
            "SELECT story_id FROM character_story_seen WHERE character_id = $1 ORDER BY story_id ASC",
        )
        .bind(character_id)
        .fetch_all(&self.pool)
        .await?;

        // 只存已占用槽位；缺失行即空槽，加载为空 vec，不补两个全零条目。
        let artifact_slots = sqlx::query_as::<_, (i32, i32, i32, i32)>(
            "SELECT slot, armament_id, occupation, star FROM character_artifact_slots \
             WHERE character_id = $1 ORDER BY slot ASC",
        )
        .bind(character_id)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|(slot, armament_id, occupation, star)| ArtifactSlotInfo {
            slot,
            armament_id,
            occupation,
            star,
        })
        .collect();

        Ok(CharacterProgress {
            armaments: arm_rows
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
            armament_appearance_id,
            skill_slots: slot_rows
                .into_iter()
                .map(|(slot, leaf_id)| SkillSlotInfo { slot, leaf_id })
                .collect(),
            skill_levels,
            story_seen,
            artifact_slots,
            pets: pet_rows
                .into_iter()
                .map(|(config_id, level, star)| PetInfo {
                    config_id,
                    level,
                    star,
                })
                .collect(),
            active_pet_id,
        })
    }

    pub async fn load_character_by_id(
        &self,
        character_id: i64,
    ) -> Result<Option<CharacterInfo>, sqlx::Error> {
        let row = sqlx::query_as::<_, CharacterRow>(
            "SELECT id, name, class_id, gender, level, exp, gold, hair_fashion_id, clothes_fashion_id, skin_fashion_id, \
             armament_appearance_id, active_pet_id, profession_id \
             FROM characters WHERE id = $1",
        )
        .bind(character_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        self.validate_character_profession(&row)?;

        let (fashions, equipments) = self.load_character_lists(character_id).await?;
        let mut progress = self.load_character_progress(character_id).await?;
        progress.skill_levels = self
            .tables
            .confirmed_skill_levels(ProfessionId(row.12), &progress.skill_levels);
        Ok(Some(row_to_character(row, fashions, equipments, progress)))
    }

    pub async fn load_characters_for_player(
        &self,
        player_id: i64,
    ) -> Result<Vec<CharacterInfo>, sqlx::Error> {
        let rows = sqlx::query_as::<_, CharacterRow>(
            "SELECT id, name, class_id, gender, level, exp, gold, hair_fashion_id, clothes_fashion_id, skin_fashion_id, \
             armament_appearance_id, active_pet_id, profession_id \
             FROM characters WHERE player_id = $1 ORDER BY id ASC",
        )
        .bind(player_id)
        .fetch_all(&self.pool)
        .await?;

        let ids: Vec<i64> = rows.iter().map(|r| r.0).collect();
        let mut lists = self.load_lists_for_ids(&ids).await?;
        let mut levels: HashMap<i64, Vec<SkillLevelInfo>> = HashMap::new();
        for (character_id, leaf_id, level) in sqlx::query_as::<_, (i64, i32, i32)>(
            "SELECT character_id, leaf_id, level FROM character_skill_levels WHERE character_id = ANY($1) ORDER BY leaf_id ASC",
        )
        .bind(&ids)
        .fetch_all(&self.pool)
        .await? {
            levels.entry(character_id).or_default().push(SkillLevelInfo { leaf_id, level });
        }
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            self.validate_character_profession(&row)?;
            let (fashions, equipments) = lists.remove(&row.0).unwrap_or_default();
            let skill_levels = self.tables.confirmed_skill_levels(
                ProfessionId(row.12),
                &levels.remove(&row.0).unwrap_or_default(),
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
            .validate_profession(CharacterClassId(row.2), ProfessionId(row.12))
            .map(|_| ())
            .map_err(|err| {
                sqlx::Error::Protocol(format!(
                    "character {} has invalid profession {} for class {}: {}",
                    row.0,
                    row.12,
                    row.2,
                    err.message(),
                ))
            })
    }

    async fn load_lists_for_ids(
        &self,
        ids: &[i64],
    ) -> Result<HashMap<i64, (Vec<FashionInfo>, Vec<EquipmentInfo>)>, sqlx::Error> {
        let mut map: HashMap<i64, (Vec<FashionInfo>, Vec<EquipmentInfo>)> = HashMap::new();
        for id in ids {
            map.insert(*id, (Vec::new(), Vec::new()));
        }
        if ids.is_empty() {
            return Ok(map);
        }

        let fashion_rows = sqlx::query_as::<_, (i64, i64, i32, i32, bool)>(
            "SELECT id, character_id, config_id, position, worn FROM character_fashions \
             WHERE character_id = ANY($1) ORDER BY id ASC",
        )
        .bind(ids)
        .fetch_all(&self.pool)
        .await?;

        for (id, character_id, config_id, position, worn) in fashion_rows {
            if let Some((fashions, _)) = map.get_mut(&character_id) {
                fashions.push(FashionInfo {
                    id,
                    config_id,
                    position,
                    worn,
                });
            }
        }

        let equip_rows = sqlx::query_as::<_, (i64, i64, i64, i32, i32, i32)>(
            "SELECT id, owner_character_id, config_id, enhance_level, refine_level, slot \
             FROM equipments WHERE owner_character_id = ANY($1) ORDER BY id ASC",
        )
        .bind(ids)
        .fetch_all(&self.pool)
        .await?;

        for (id, owner_id, config_id, enhance_level, refine_level, slot) in equip_rows {
            if let Some((_, equipments)) = map.get_mut(&owner_id) {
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

        Ok(map)
    }
}

fn default_skins_from_ids(hair_id: i32, clothes_id: i32, skin_id: i32) -> Vec<DefaultSkin> {
    let mut skins = Vec::new();
    if hair_id > 0 {
        skins.push(DefaultSkin {
            position: POS_HAIR,
            res_fashion_id: hair_id,
        });
    }
    if clothes_id > 0 {
        skins.push(DefaultSkin {
            position: POS_CLOTHES,
            res_fashion_id: clothes_id,
        });
    }
    if skin_id > 0 {
        skins.push(DefaultSkin {
            position: POS_SKIN,
            res_fashion_id: skin_id,
        });
    }
    skins
}

fn row_to_character(
    row: CharacterRow,
    fashions: Vec<FashionInfo>,
    equipments: Vec<EquipmentInfo>,
    mut progress: CharacterProgress,
) -> CharacterInfo {
    // Prefer columns from characters row when progress was not separately loaded.
    if progress.armament_appearance_id == 0 {
        progress.armament_appearance_id = row.10;
    }
    if progress.active_pet_id == 0 {
        progress.active_pet_id = row.11;
    }
    GameShared::character_to_proto(
        row.0, row.1, row.2, row.12, row.3, row.4, row.5, row.6, row.7, row.8, row.9, fashions,
        equipments, progress,
    )
}
