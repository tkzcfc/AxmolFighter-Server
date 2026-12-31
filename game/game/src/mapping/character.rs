use std::collections::HashSet;

use crate::account::SelectedCharacter;
use crate::player::character::prologue::PrologueMark;
use crate::repository::character::{BAG_SLOT, CharacterRow, EQUIPMENT_SLOT_COUNT, SummaryRow};
use crate::repository::skills;
use crate::tables::ResFashionId;
use protocol::types::{CharacterInfo, DefaultSkin, FashionInfo, TownAppearance, TownFashionItem};
use protocol::types::{CharacterSnapshot, CharacterSummary, InventoryInfo};

use crate::tables::{CharacterClassId, GameTables, ProfessionId, TransferCompletionKey, TransferQualification};
use crate::values::CharacterProgress;

/// 城镇和联网战斗共用展示外观，战斗属性由其他字段提供。
pub(crate) fn appearance_from_character(
    tables: &GameTables,
    selected: &SelectedCharacter,
) -> Result<TownAppearance, (i32, &'static str)> {
    let character = &selected.character;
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
    let fashions = selected
        .inventory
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
        pet_id: character.active_pet_id.ok_or((400, "missing active pet"))?,
        base_skins,
        current_weapon_id: Some(weapon),
    })
}

fn validate_character_loadout(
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

fn validate_base(tables: &GameTables, player_id: i64, row: &SummaryRow) -> Result<(), sqlx::Error> {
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
    )
}

/// 仅投影初始选择与当前穿戴。职业外观覆盖由展示层处理，不能改写创角值。
pub(crate) fn character_summary(
    tables: &GameTables,
    player_id: i64,
    row: SummaryRow,
    worn_fashions: Vec<TownFashionItem>,
) -> Result<CharacterSummary, sqlx::Error> {
    validate_base(tables, player_id, &row)?;
    let class = CharacterClassId(row.class_id);
    let invalid =
        || sqlx::Error::Protocol(format!("invalid worn fashion for character {}", row.id));
    let mut positions = HashSet::new();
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

/// 同一款可有多个独立实例，穿戴部位则必须唯一。读取与穿戴提交使用相同校验。
pub(crate) fn validate_wardrobe(
    tables: &GameTables,
    class: CharacterClassId,
    fashions: &[FashionInfo],
) -> Result<(), sqlx::Error> {
    let mut instances = HashSet::new();
    let mut worn = HashSet::new();
    for item in fashions {
        if item.id <= 0
            || !instances.insert(item.id)
            || tables.fashion_position(class, item.config_id) != Some(item.position)
            || (item.worn && !worn.insert(item.position))
        {
            return Err(sqlx::Error::Protocol(format!(
                "invalid fashion instance {}",
                item.id
            )));
        }
    }
    Ok(())
}

pub(crate) fn character_snapshot(
    tables: &GameTables,
    player_id: i64,
    row: CharacterRow,
    progress: CharacterProgress,
    inventory: InventoryInfo,
    prologue: PrologueMark,
    confirmed_completions: &HashSet<TransferCompletionKey>,
) -> Result<CharacterSnapshot, sqlx::Error> {
    let base = row.summary;
    validate_base(tables, player_id, &base)?;
    let who = TransferQualification {
        base_class: CharacterClassId(base.class_id),
        current_profession: ProfessionId(base.profession_id),
        level: base.level,
        confirmed_completions,
    };
    tables.validate_authorized_character_loadout(&who, &progress.skill_slots, base.current_weapon_id)
        .map_err(|e| sqlx::Error::Protocol(format!("invalid loadout for character {}: {e:#}", base.id)))?;
    let invalid =
        |domain: &str| sqlx::Error::Protocol(format!("invalid {domain} for character {}", base.id));
    let mut pets = HashSet::new();
    if progress
        .pets
        .iter()
        .any(|p| !tables.valid_saved_pet(p) || !pets.insert(p.config_id))
        || (row.active_pet_id != 0 && !pets.contains(&row.active_pet_id))
    {
        return Err(invalid("pet progress"));
    }
    let mut stories = HashSet::new();
    if progress
        .story_seen
        .iter()
        .any(|&id| id <= 0 || !stories.insert(id))
    {
        return Err(invalid("story progress"));
    }
    let mut items = HashSet::new();
    if inventory.items.iter().any(|item| {
        item.id <= 0 || item.config_id <= 0 || item.count <= 0 || !items.insert(item.id)
    }) {
        return Err(invalid("inventory item"));
    }
    // 创角空位的配置为 0，仍有独立主键并占用对应槽位。只有背包实例能共用槽值。
    let mut equipment_ids = HashSet::new();
    let mut occupied_slots = HashSet::new();
    for item in &inventory.equipments {
        if item.id <= 0 || item.config_id < 0 || !equipment_ids.insert(item.id) {
            return Err(invalid("equipment"));
        }
        if item.slot != BAG_SLOT
            && (!(0..EQUIPMENT_SLOT_COUNT).contains(&item.slot)
                || !occupied_slots.insert(item.slot))
        {
            return Err(invalid("equipment slot"));
        }
    }
    validate_wardrobe(tables, CharacterClassId(base.class_id), &inventory.fashions)?;
    Ok(CharacterSnapshot {
        player_id,
        character: Some(CharacterInfo {
            character_id: base.id,
            name: base.name,
            class_id: base.class_id,
            profession_id: base.profession_id,
            current_weapon_id: Some(base.current_weapon_id),
            gender: base.gender,
            level: base.level,
            exp: row.exp,
            gold: row.gold,
            default_skins: default_skins_from_ids(
                base.hair_fashion_id,
                base.clothes_fashion_id,
                base.skin_fashion_id,
            ),
            skill_slots: progress.skill_slots,
            story_seen: progress.story_seen,
            pets: progress.pets,
            active_pet_id: Some(row.active_pet_id),
        }),
        inventory: Some(inventory),
        prologue: Some(prologue.into()),
        profession_skill_authorization: Some(skills::confirmed_authorization(tables, &who)),
    })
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
            let character = SelectedCharacter {
                character: CharacterInfo {
                    active_pet_id: Some(0),
                    current_weapon_id: Some(0),
                    class_id,
                    profession_id,
                    default_skins: default_skins_from_ids(104, 102, 107),
                    ..Default::default()
                },
                inventory: InventoryInfo {
                    fashions: vec![FashionInfo {
                        position: 2,
                        config_id: 77,
                        worn: true,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                prologue: PrologueMark::NotApplicable,
                profession_skill_authorization: Default::default(),
            };
            let original = character.clone();
            let appearance = appearance_from_character(&tables, &character).unwrap();
            let expected = if hair == 0 {
                original.character.default_skins.clone()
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
        let mut character = SelectedCharacter {
            character: CharacterInfo {
                active_pet_id: Some(0),
                current_weapon_id: Some(0),
                class_id: 1,
                profession_id: 1,
                default_skins: default_skins_from_ids(104, 102, 107),
                ..Default::default()
            },
            inventory: InventoryInfo {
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
            },
            prologue: PrologueMark::NotApplicable,
            profession_skill_authorization: Default::default(),
        };
        let original = character.clone();
        assert_eq!(
            appearance_from_character(&tables, &character)
                .unwrap()
                .base_skins,
            original.character.default_skins
        );
        character.character.profession_id = 11;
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
        character.character.profession_id = 12;
        let sibling = appearance_from_character(&tables, &character).unwrap();
        // 兄弟职业的 0 读取创建选择，不能继承上次转职的皮肤。
        assert_eq!(sibling.base_skins, default_skins_from_ids(1204, 1202, 107));
        assert_eq!(sibling.fashions, advanced.fashions);
        assert_eq!(
            character.character.default_skins,
            original.character.default_skins
        );
        assert_eq!(character.inventory.fashions, original.inventory.fashions);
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
                appearance_from_character(&tables, &SelectedCharacter::for_test(character)),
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
    use protocol::types::{CharacterRoster, EquipmentInfo, ItemInfo, PetInfo};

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
    fn snapshot_only_grants_the_confirmed_current_branch() {
        let tables = crate::tables::tests::repository_profession_tables();
        let target = ProfessionId(11);
        let build = |level, profession: ProfessionId, slots, keys: &HashSet<TransferCompletionKey>| {
            character_snapshot(
                &tables,
                9,
                CharacterRow {
                    summary: SummaryRow { profession_id: profession.0, level, ..row(1) },
                    exp: 0,
                    gold: 0,
                    active_pet_id: 0,
                },
                CharacterProgress { skill_slots: slots, ..Default::default() },
                InventoryInfo::default(),
                PrologueMark::NotApplicable,
                keys,
            )
        };
        let slots = tables.default_hotbar_full(target).unwrap();
        assert!(build(100, target, slots.clone(), &HashSet::new()).is_err());
        let keys = HashSet::from([tables.profession_skill_completion_key(target).unwrap().clone()]);
        assert!(build(1, target, slots.clone(), &keys).is_err());
        assert!(build(100, ProfessionId(12), slots.clone(), &keys).is_err());
        let authorized = build(100, target, slots, &keys).unwrap();
        assert!(!authorized.profession_skill_authorization.unwrap().confirmed_rule_ids.is_empty());
        let base = ProfessionId(1);
        let base_slots = tables.default_hotbar_full(base).unwrap();
        let no_grant = build(100, base, base_slots, &keys).unwrap();
        assert!(no_grant.profession_skill_authorization.unwrap().confirmed_rule_ids.is_empty());
    }

    #[test]
    fn snapshot_requires_complete_slots_and_matching_owner_without_repairing_saved_progress() {
        let tables = crate::tables::tests::sixteen_slot_tables();
        let mut slots = tables.complete_hotbar(&[]);
        let build = |owner, active_pet_id, skill_slots, pets, story_seen| {
            character_snapshot(
                &tables,
                owner,
                CharacterRow {
                    summary: row(1),
                    exp: 7,
                    gold: 5,
                    active_pet_id,
                },
                CharacterProgress {
                    skill_slots,
                    pets,
                    story_seen,
                },
                InventoryInfo::default(),
                PrologueMark::NotApplicable,
                &HashSet::new(),
            )
        };
        let unknown = PetInfo {
            config_id: 90,
            level: 77,
            star: 6,
        };
        let snapshot = build(9, 0, slots.clone(), vec![unknown.clone()], vec![2, 8]).unwrap();
        assert_eq!(snapshot.inventory, Some(InventoryInfo::default()));
        let character = snapshot.character.unwrap();
        assert_eq!(character.active_pet_id, Some(0));
        assert_eq!(character.skill_slots, slots);
        assert_eq!(character.pets, [unknown.clone()]);
        assert_eq!(character.story_seen, [2, 8]);
        assert_eq!((character.exp, character.gold), (7, 5));
        assert!(build(8, 0, slots.clone(), vec![], vec![]).is_err());
        assert!(build(9, 90, slots.clone(), vec![], vec![]).is_err());
        assert!(build(9, 90, slots.clone(), vec![unknown.clone(), unknown], vec![]).is_err());
        assert!(build(9, 0, slots.clone(), vec![], vec![1, 1]).is_err());
        for count in 0..16 {
            assert!(build(9, 0, slots[..count].to_vec(), vec![], vec![]).is_err());
        }
        slots[2].slot = slots[1].slot;
        assert!(build(9, 0, slots, vec![], vec![]).is_err());
    }

    #[test]
    fn snapshot_keeps_distinct_instances_and_rejects_ambiguous_equipment_or_fashions() {
        let tables = crate::tables::tests::sixteen_slot_tables();
        let build = |inventory| {
            character_snapshot(
                &tables,
                9,
                CharacterRow {
                    summary: row(1),
                    exp: 0,
                    gold: 0,
                    active_pet_id: 0,
                },
                CharacterProgress {
                    skill_slots: tables.complete_hotbar(&[]),
                    ..Default::default()
                },
                inventory,
                PrologueMark::NotApplicable,
                &HashSet::new(),
            )
        };
        let worn = FashionInfo {
            id: 1,
            config_id: 11,
            position: 2,
            worn: true,
        };
        let inventory = InventoryInfo {
            items: vec![ItemInfo {
                id: 1,
                config_id: 42,
                count: 3,
            }],
            equipments: vec![
                EquipmentInfo {
                    id: 1,
                    config_id: 0,
                    slot: 0,
                    ..Default::default()
                },
                EquipmentInfo {
                    id: 2,
                    config_id: 9,
                    slot: 5,
                    ..Default::default()
                },
                EquipmentInfo {
                    id: 3,
                    config_id: 9,
                    slot: -1,
                    ..Default::default()
                },
                EquipmentInfo {
                    id: 4,
                    config_id: 9,
                    slot: -1,
                    ..Default::default()
                },
            ],
            fashions: vec![
                worn.clone(),
                FashionInfo {
                    id: 2,
                    worn: false,
                    ..worn
                },
            ],
        };
        assert_eq!(
            build(inventory.clone()).unwrap().inventory.as_ref(),
            Some(&inventory)
        );
        // 背包中同款可重复，但不能覆盖非空装备位或创角预留的空位。
        for slot in [0, 5, -2, 6] {
            let mut invalid = inventory.clone();
            invalid.equipments[3].slot = slot;
            assert!(
                build(invalid).is_err(),
                "accepted invalid equipment slot {slot}"
            );
        }
        for change in 0..6 {
            let mut invalid = inventory.clone();
            match change {
                0 => invalid.items.push(invalid.items[0].clone()),
                1 => invalid.equipments[3].id = invalid.equipments[2].id,
                2 => invalid.fashions[1].id = 1,
                3 => invalid.fashions[1].worn = true,
                4 => invalid.fashions[1].position = 4,
                _ => invalid.fashions[1].config_id = -1,
            }
            assert!(build(invalid).is_err());
        }
    }

    #[test]
    fn measure_roster_bytes_with_the_same_character_count_and_six_empty_slots() {
        let tables = crate::tables::tests::sample_tables();
        for count in [0, 1, 10] {
            let mut characters = Vec::new();
            let mut full = Vec::new();
            for id in 1..=count {
                let equipments = (0..6)
                    .map(|slot| EquipmentInfo {
                        id: (id - 1) * 6 + i64::from(slot) + 1,
                        slot,
                        ..Default::default()
                    })
                    .collect();
                let base = row(id);
                full.push(
                    character_snapshot(
                        &tables,
                        9,
                        CharacterRow {
                            summary: base,
                            exp: 0,
                            gold: 0,
                            active_pet_id: 0,
                        },
                        CharacterProgress {
                            skill_slots: tables.default_hotbar_full(ProfessionId(12)).unwrap(),
                            ..Default::default()
                        },
                        InventoryInfo {
                            equipments,
                            ..Default::default()
                        },
                        PrologueMark::NotApplicable,
                        &HashSet::new(),
                    )
                    .unwrap(),
                );
                characters.push(character_summary(&tables, 9, row(id), vec![]).unwrap());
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
