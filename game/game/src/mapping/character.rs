use crate::repository::character::SummaryRow;
use crate::tables::ResFashionId;
use protocol::types::CharacterSummary;
use protocol::types::{
    CharacterInfo, DefaultSkin, EquipmentInfo, FashionInfo, TownAppearance, TownFashionItem,
};

use crate::tables::{CharacterClassId, GameTables, ProfessionId};
use crate::values::CharacterProgress;

/// 城镇和联网战斗共用展示外观，战斗属性由其他字段提供。
pub(crate) fn appearance_from_character(
    tables: &GameTables,
    character: &CharacterInfo,
) -> Result<TownAppearance, (i32, &'static str)> {
    let profession = tables
        .validate_profession(
            CharacterClassId(character.class_id),
            ProfessionId(character.profession_id),
        )
        .map_err(|e| (e.code(), e.message()))?;
    let weapon = character
        .current_weapon_id
        .ok_or((400, "missing current weapon"))?;
    tables
        .validate_weapon_selection(character.profession_id, weapon)
        .map_err(|_| (400, "invalid current weapon"))?;
    let mut base_skins = character.default_skins.clone();
    for (position, resource) in profession.base_skins.entries() {
        if resource.0 == 0 {
            continue;
        }
        if let Some(skin) = base_skins.iter_mut().find(|skin| skin.position == position) {
            skin.res_fashion_id = resource.0;
        } else {
            base_skins.push(DefaultSkin {
                position,
                res_fashion_id: resource.0,
            });
        }
    }
    let fashions = character
        .fashions
        .iter()
        .filter(|fashion| fashion.worn)
        .map(|fashion| TownFashionItem {
            position: fashion.position,
            config_id: fashion.config_id,
        })
        .collect();
    Ok(TownAppearance {
        class_id: character.class_id,
        name: character.name.clone(),
        level: character.level,
        fashions,
        pet_id: character.active_pet_id,
        base_skins,
        current_weapon_id: Some(weapon),
    })
}

pub(crate) fn validate_character_loadout(
    tables: &GameTables,
    id: i64,
    class_id: i32,
    profession_id: i32,
    current_weapon_id: i32,
) -> Result<(), sqlx::Error> {
    tables
        .validate_profession(CharacterClassId(class_id), ProfessionId(profession_id))
        .map(|_| ())
        .map_err(|err| {
            sqlx::Error::Protocol(format!(
                "character {} has invalid profession {} for class {}: {}",
                id,
                profession_id,
                class_id,
                err.message(),
            ))
        })?;
    tables
        .validate_weapon_selection(profession_id, current_weapon_id)
        .map_err(|err| sqlx::Error::Protocol(format!("character {}: {err}", id)))
}

pub(crate) fn valid_character_identity(name: &str, gender: i32) -> bool {
    !name.trim().is_empty() && name.chars().count() <= 64 && !name.contains('\0') && gender >= 0
}

/// 仅投影初始选择与当前穿戴。职业外观覆盖由展示层处理，不能改写创角值。
pub(crate) fn character_summary(
    tables: &GameTables,
    player_id: i64,
    row: SummaryRow,
    worn_fashions: Vec<TownFashionItem>,
) -> Result<CharacterSummary, sqlx::Error> {
    let class = CharacterClassId(row.class_id);
    let invalid = || sqlx::Error::Protocol(format!("invalid character summary {}", row.id));
    if player_id <= 0
        || row.player_id != player_id
        || row.id <= 0
        || row.level <= 0
        || !valid_character_identity(&row.name, row.gender)
        || tables.creation_skin(
            class,
            ResFashionId(row.hair_fashion_id),
            ResFashionId(row.clothes_fashion_id),
        ) != Some(ResFashionId(row.skin_fashion_id))
    {
        return Err(invalid());
    }
    validate_character_loadout(
        tables,
        row.id,
        row.class_id,
        row.profession_id,
        row.current_weapon_id,
    )?;
    let mut positions = std::collections::HashSet::new();
    for item in &worn_fashions {
        if !positions.insert(item.position)
            || tables.fashion_position(class, item.config_id) != Some(item.position)
        {
            return Err(invalid());
        }
    }
    Ok(CharacterSummary {
        character_id: row.id,
        name: row.name,
        class_id: row.class_id,
        profession_id: row.profession_id,
        level: row.level,
        gender: row.gender,
        default_skins: default_skins_from_ids(
            row.hair_fashion_id,
            row.clothes_fashion_id,
            row.skin_fashion_id,
        ),
        worn_fashions,
        current_weapon_id: Some(row.current_weapon_id),
    })
}

pub(crate) fn character_to_proto(
    character_id: i64,
    name: String,
    class_id: i32,
    profession_id: i32,
    current_weapon_id: i32,
    active_pet_id: i32,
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
        current_weapon_id: Some(current_weapon_id),
        gender,
        level,
        exp,
        gold,
        default_skins: default_skins_from_ids(hair_id, clothes_id, skin_id),
        fashions,
        equipments,
        skill_slots: progress.skill_slots,
        story_seen: progress.story_seen,
        pets: progress.pets,
        active_pet_id,
    }
}

fn default_skins_from_ids(hair_id: i32, clothes_id: i32, skin_id: i32) -> Vec<DefaultSkin> {
    const POS_HAIR: i32 = 4;
    const POS_CLOTHES: i32 = 2;
    const POS_SKIN: i32 = 7;

    // 协议按发型、衣服、皮肤的顺序列出已有资源，不按部位编号排序。
    [
        (POS_HAIR, hair_id),
        (POS_CLOTHES, clothes_id),
        (POS_SKIN, skin_id),
    ]
    .into_iter()
    .filter(|&(_, id)| id > 0)
    .map(|(position, res_fashion_id)| DefaultSkin {
        position,
        res_fashion_id,
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tables::ProfessionError;

    #[test]
    fn repository_profession_appearance_uses_explicit_resources_and_preserves_worn_overrides() {
        // 使用实际职业与资源表的加载校验，隔离无关装配表的变化。
        let tables = crate::tables::tests::repository_profession_tables();
        for (class_id, profession_id, clothes, hair, skin) in [
            (1, 1, 0, 0, 0),
            (2, 2, 0, 0, 0),
            (4, 4, 0, 0, 0),
            (1, 11, 101162, 101164, 101167),
            (1, 12, 101172, 101174, 101177),
            (2, 21, 102162, 102164, 102167),
            (2, 22, 102172, 102174, 102177),
            (4, 41, 104162, 104164, 104167),
            (4, 42, 104172, 104174, 104177),
        ] {
            let character = CharacterInfo {
                current_weapon_id: Some(0),
                class_id,
                profession_id,
                default_skins: default_skins_from_ids(104, 102, 107),
                fashions: vec![FashionInfo {
                    position: 2,
                    config_id: 77,
                    worn: true,
                    ..Default::default()
                }],
                ..Default::default()
            };
            let original = character.clone();
            let appearance = appearance_from_character(&tables, &character).unwrap();
            let expected = if hair == 0 {
                original.default_skins.clone()
            } else {
                default_skins_from_ids(hair, clothes, skin)
            };
            assert_eq!(
                appearance.base_skins, expected,
                "profession {profession_id}"
            );
            assert_eq!(
                appearance.fashions,
                vec![TownFashionItem {
                    position: 2,
                    config_id: 77
                }]
            );
            assert_eq!(character, original);
        }
    }

    #[test]
    fn profession_appearance_switches_from_creation_and_between_siblings_without_mutating_choices()
    {
        let tables = crate::tables::tests::sample_tables();
        let mut character = CharacterInfo {
            current_weapon_id: Some(0),
            class_id: 1,
            profession_id: 1,
            default_skins: default_skins_from_ids(104, 102, 107),
            fashions: vec![
                FashionInfo {
                    position: 4,
                    config_id: 77,
                    worn: true,
                    ..Default::default()
                },
                FashionInfo {
                    position: 2,
                    config_id: 88,
                    worn: false,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let original = character.clone();
        assert_eq!(
            appearance_from_character(&tables, &character)
                .unwrap()
                .base_skins,
            original.default_skins
        );
        character.profession_id = 11;
        let advanced = appearance_from_character(&tables, &character).unwrap();
        assert_eq!(
            advanced.base_skins,
            default_skins_from_ids(1104, 1102, 1107)
        );
        assert_eq!(
            advanced.fashions,
            vec![TownFashionItem {
                position: 4,
                config_id: 77
            }]
        );
        character.profession_id = 12;
        let sibling = appearance_from_character(&tables, &character).unwrap();
        // 兄弟职业的 0 读取创建选择，不能继承上次转职的皮肤。
        assert_eq!(sibling.base_skins, default_skins_from_ids(1204, 1202, 107));
        assert_eq!(sibling.fashions, advanced.fashions);
        assert_eq!(character.default_skins, original.default_skins);
        assert_eq!(character.fashions, original.fashions);
    }

    #[test]
    fn profession_appearance_rejects_unknown_and_class_mismatch() {
        let tables = crate::tables::tests::sample_tables();
        for (profession_id, expected) in [
            (999, ProfessionError::Unknown),
            (2, ProfessionError::DifferentClass),
        ] {
            let character = CharacterInfo {
                current_weapon_id: Some(0),
                class_id: 1,
                profession_id,
                ..Default::default()
            };
            assert_eq!(
                appearance_from_character(&tables, &character),
                Err((expected.code(), expected.message()))
            );
        }
    }
}

#[cfg(test)]
mod roster_tests {
    use super::*;
    use prost::Message;
    use protocol::game::FetchCharacterListResp;
    use protocol::types::CharacterRoster;

    fn row(id: i64) -> SummaryRow {
        SummaryRow {
            id,
            player_id: 9,
            name: format!("Character{id}"),
            class_id: 1,
            profession_id: 12,
            gender: 0,
            level: 1,
            hair_fashion_id: 101004,
            clothes_fashion_id: 101002,
            skin_fashion_id: 101007,
            current_weapon_id: 0,
        }
    }

    #[test]
    fn summary_rejects_wrong_owner_invalid_skin_profession_weapon_or_worn_look() {
        let tables = crate::tables::tests::sample_tables();
        let common = TownFashionItem {
            position: 4,
            config_id: 13,
        };
        let worn = TownFashionItem {
            position: 2,
            config_id: 11,
        };
        let summary = character_summary(&tables, 9, row(1), vec![common, worn.clone()]).unwrap();
        assert_eq!(summary.profession_id, 12);
        assert_eq!(summary.current_weapon_id, Some(0));
        assert_eq!(
            summary.default_skins,
            default_skins_from_ids(101004, 101002, 101007)
        );
        for invalid in [
            row(0),
            SummaryRow {
                player_id: 10,
                ..row(1)
            },
            SummaryRow { level: 0, ..row(1) },
            SummaryRow {
                name: " ".into(),
                ..row(1)
            },
            SummaryRow {
                gender: -1,
                ..row(1)
            },
            SummaryRow {
                skin_fashion_id: 0,
                ..row(1)
            },
            SummaryRow {
                profession_id: 2,
                ..row(1)
            },
            SummaryRow {
                current_weapon_id: i32::MAX,
                ..row(1)
            },
        ] {
            assert!(character_summary(&tables, 9, invalid, vec![]).is_err());
        }
        for invalid in [
            vec![worn.clone(), worn],
            vec![TownFashionItem {
                position: 1,
                config_id: 11,
            }],
            vec![TownFashionItem {
                position: 2,
                config_id: i32::MAX,
            }],
        ] {
            assert!(character_summary(&tables, 9, row(1), invalid).is_err());
        }
    }

    #[test]
    fn measure_roster_bytes_with_the_same_character_count_and_six_empty_slots() {
        let tables = crate::tables::tests::sample_tables();
        for count in [0, 1, 10] {
            let mut characters = Vec::new();
            let mut full = Vec::new();
            for id in 1..=count {
                let row = row(id);
                let equipments = (0..6)
                    .map(|slot| EquipmentInfo {
                        id: (id - 1) * 6 + i64::from(slot) + 1,
                        slot,
                        ..Default::default()
                    })
                    .collect();
                full.push(character_to_proto(
                    id,
                    row.name.clone(),
                    row.class_id,
                    row.profession_id,
                    0,
                    0,
                    0,
                    1,
                    0,
                    0,
                    row.hair_fashion_id,
                    row.clothes_fashion_id,
                    row.skin_fashion_id,
                    vec![],
                    equipments,
                    CharacterProgress::default(),
                ));
                characters.push(character_summary(&tables, 9, row, vec![]).unwrap());
            }
            let response = FetchCharacterListResp {
                roster: Some(CharacterRoster {
                    player_id: 9,
                    characters,
                }),
                ..Default::default()
            };
            let roster = response.encoded_len();
            let full = prost::encoding::message::encoded_len_repeated(3, &full);
            eprintln!("roster size count={count} summary_bytes={roster} full_bytes={full}");
            if count > 0 {
                assert!(roster < full);
            } else {
                assert!(roster > 0);
            }
        }
    }
}
