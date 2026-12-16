use protocol::types::{BattlePlayerSpec, CharacterInfo, SkillSlotInfo};
use tracing::warn;

use crate::mapping::town_appearance_from_character;
use crate::tables::{CharacterClassId, GameTables, ProfessionId};

/// 与属性导入使用的养成上限一致（other_level_limit.lv_max）。
pub(super) const MAX_HERO_LEVEL: i32 = 150;

/// 全部参战者职业 id，按槽位升序（下标即 slot）。
pub(super) fn class_ids_by_slot(players: &[BattlePlayerSpec]) -> Vec<i32> {
    let mut sorted: Vec<&BattlePlayerSpec> = players.iter().collect();
    sorted.sort_by_key(|p| p.slot);
    sorted.into_iter().map(|p| p.class_id).collect()
}

/// 构造 1v1 决斗的玩家描述：挑战者槽位 0（阵营 2=Our），目标槽位 1（阵营 8=Enemy）。
/// 双方必须分属互相敌对的阵营位（Our / Enemy），中立阵营的特效无法命中，战斗世界引导会拒绝。
pub(super) fn build_duel_player_specs(
    tables: &GameTables,
    challenger_session: u32,
    challenger_player_id: i64,
    challenger: &CharacterInfo,
    target_session: u32,
    target_player_id: i64,
    target: &CharacterInfo,
) -> Result<Vec<BattlePlayerSpec>, String> {
    Ok(vec![
        battle_player_spec(
            tables,
            challenger_session,
            challenger_player_id,
            challenger,
            0,
            2,
        )?,
        battle_player_spec(tables, target_session, target_player_id, target, 1, 8)?,
    ])
}

pub(super) fn battle_player_spec(
    tables: &GameTables,
    session_id: u32,
    player_id: i64,
    character: &CharacterInfo,
    slot: i32,
    camp: i32,
) -> Result<BattlePlayerSpec, String> {
    if !(1..=MAX_HERO_LEVEL).contains(&character.level) {
        warn!(
            character_id = character.character_id,
            level = character.level,
            "battle player level is outside the supported range"
        );
        return Err(format!("hero level must be in 1..={MAX_HERO_LEVEL}"));
    }
    let profession = ProfessionId(character.profession_id);
    tables
        .validate_profession(CharacterClassId(character.class_id), profession)
        .map_err(|err| err.message().to_string())?;
    crate::artifact_slots::validate_for_character(
        tables,
        CharacterClassId(character.class_id),
        profession,
        &character.artifact_slots,
    )
    .and_then(|()| {
        crate::artifact_slots::validate_owned(
            &character.artifact_slots,
            &character
                .armaments
                .iter()
                .map(|armament| armament.config_id)
                .collect::<Vec<_>>(),
        )
    })
    .map_err(|err| err.message())?;
    Ok(BattlePlayerSpec {
        session_id,
        player_id,
        character_id: character.character_id,
        name: character.name.clone(),
        class_id: character.class_id,
        slot,
        camp,
        level: character.level,
        appearance: Some(
            town_appearance_from_character(tables, character)
                .map_err(|err| err.message().to_string())?,
        ),
        profession_id: profession.0,
        hotbar: battle_hotbar(tables, profession, &character.skill_slots)?,
        click_run_mode: 0,
    })
}

/// 进战斗的装配栏：有保存记录则用保存的（空栏位不下发）；从未保存过则用职业的默认装配。
/// 保存记录里只有空栏位时也是玩家的选择，按空装配下发，不回退默认装配。
fn battle_hotbar(
    tables: &GameTables,
    profession: crate::tables::ProfessionId,
    saved: &[SkillSlotInfo],
) -> Result<Vec<SkillSlotInfo>, String> {
    if saved.is_empty() {
        return tables
            .default_hotbar(profession)
            .map(<[SkillSlotInfo]>::to_vec)
            .ok_or_else(|| format!("profession {} has no default loadout", profession.0));
    }
    Ok(saved.iter().filter(|s| s.leaf_id != 0).cloned().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::types::{DefaultSkin, FashionInfo, TownFashionItem};

    #[test]
    fn hotbar_sixteen_slots_battle_output_preserves_saved_last_four_bindings() {
        let tables = crate::tables::tests::sixteen_slot_tables();
        let mut saved = tables.default_hotbar_full(ProfessionId(1)).unwrap();
        for entry in saved.iter_mut().filter(|entry| entry.slot >= 13) {
            entry.leaf_id = entry.slot * 100;
        }
        assert_eq!(tables.validate_hotbar(&saved), Ok(()));
        let character = CharacterInfo {
            class_id: 1,
            profession_id: 1,
            level: 10,
            skill_slots: saved.clone(),
            ..Default::default()
        };
        let spec = battle_player_spec(&tables, 42, 100, &character, 0, 2).unwrap();
        assert_eq!(
            spec.hotbar,
            saved
                .into_iter()
                .filter(|slot| slot.leaf_id != 0)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            spec.hotbar.last(),
            Some(&SkillSlotInfo {
                slot: 16,
                leaf_id: 1600
            })
        );
    }

    #[test]
    fn profession_appearance_is_shared_by_town_and_battle_output() {
        let tables = crate::tables::tests::sample_tables();
        let character = CharacterInfo {
            class_id: 1,
            profession_id: 12,
            level: 10,
            default_skins: vec![DefaultSkin {
                position: 7,
                res_fashion_id: 107,
            }],
            fashions: vec![FashionInfo {
                position: 2,
                config_id: 88,
                worn: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let town = town_appearance_from_character(&tables, &character).unwrap();
        let battle = battle_player_spec(&tables, 42, 100, &character, 0, 2).unwrap();
        assert_eq!(battle.appearance.as_ref(), Some(&town));
        assert_eq!(
            town.base_skins,
            vec![
                DefaultSkin {
                    position: 7,
                    res_fashion_id: 107
                },
                DefaultSkin {
                    position: 4,
                    res_fashion_id: 1204
                },
                DefaultSkin {
                    position: 2,
                    res_fashion_id: 1202
                },
            ]
        );
        assert_eq!(
            town.fashions,
            vec![TownFashionItem {
                position: 2,
                config_id: 88
            }]
        );
        for profession_id in [999, 2] {
            let invalid = CharacterInfo {
                profession_id,
                ..character.clone()
            };
            assert!(battle_player_spec(&tables, 42, 100, &invalid, 0, 2).is_err());
        }
    }

    #[test]
    fn artifact_slots_battle_use_rejects_cross_class_and_unowned_records() {
        use protocol::types::{ArmamentInfo, ArtifactSlotInfo};
        let tables = crate::tables::tests::sample_tables();
        let mut character = CharacterInfo {
            class_id: 1,
            profession_id: 12,
            level: 10,
            armaments: vec![ArmamentInfo {
                config_id: 3001,
                ..Default::default()
            }],
            artifact_slots: vec![
                ArtifactSlotInfo {
                    slot: 1,
                    armament_id: 3001,
                    occupation: 1,
                    star: 5,
                },
                ArtifactSlotInfo {
                    slot: 2,
                    armament_id: 3001,
                    occupation: 1,
                    star: 25,
                },
            ],
            ..Default::default()
        };
        assert!(battle_player_spec(&tables, 42, 100, &character, 0, 2).is_ok());
        character.artifact_slots[1].occupation = 2;
        assert_eq!(
            battle_player_spec(&tables, 42, 100, &character, 0, 2).unwrap_err(),
            "artifact slot 2 occupation 2 does not match character class 1"
        );
        character.artifact_slots[1].occupation = 1;
        character.artifact_slots[1].armament_id = 9999;
        assert_eq!(
            battle_player_spec(&tables, 42, 100, &character, 0, 2).unwrap_err(),
            "armament 9999 is not owned by this character"
        );
    }
}
