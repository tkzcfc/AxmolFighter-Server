use crate::account::SelectedCharacter;
use protocol::types::BattlePlayerSpec;
use tracing::warn;

use crate::mapping::appearance_from_character;
use crate::player::character::prologue::PrologueMark;
use crate::repository::skills;
use crate::tables::{CharacterClassId, GameTables, ProfessionId};

/// 与属性导入使用的养成上限一致（other_level_limit.lv_max）。
pub(super) const MAX_HERO_LEVEL: i32 = 150;

pub(super) const PROLOGUE_REQUIRED: &str = "player must finish the prologue first";

// Only new ordinary rooms use this gate. A preset is not a saved loadout,
// and a retained duel already has its own immutable seat.
pub(super) fn prologue_pending(selected: &SelectedCharacter) -> bool {
    matches!(selected.prologue, PrologueMark::Pending { .. })
}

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
    challenger: &SelectedCharacter,
    target_session: u32,
    target_player_id: i64,
    target: &SelectedCharacter,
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
    selected: &SelectedCharacter,
    slot: i32,
    camp: i32,
) -> Result<BattlePlayerSpec, String> {
    if prologue_pending(selected) {
        return Err(PROLOGUE_REQUIRED.into());
    }
    let character = &selected.character;
    if !(1..=MAX_HERO_LEVEL).contains(&character.level) {
        warn!(
            character_id = character.character_id,
            level = character.level,
            "battle player level is outside the supported range"
        );
        return Err(format!("hero level must be in 1..={MAX_HERO_LEVEL}"));
    }
    let appearance =
        appearance_from_character(tables, selected).map_err(|(_, message)| message.to_string())?;
    let weapon = character.current_weapon_id.ok_or("missing current weapon")?;
    skills::validate_projected_loadout(
        tables,
        CharacterClassId(character.class_id),
        ProfessionId(character.profession_id),
        character.level,
        &selected.profession_skill_authorization,
        &character.skill_slots,
        weapon,
    )
    .map_err(|error| format!("invalid battle loadout: {error:#}"))?;
    // 旧档和城镇可以保留未知或零骨架跟随；仅新建房逐席校验，不改写原外观。
    if !tables.valid_follower(&character.pets, appearance.pet_id) {
        return Err("active pet is unavailable for battle".into());
    }
    Ok(BattlePlayerSpec {
        current_weapon_id: character.current_weapon_id,
        session_id,
        player_id,
        character_id: character.character_id,
        name: character.name.clone(),
        class_id: character.class_id,
        slot,
        camp,
        level: character.level,
        appearance: Some(appearance),
        profession_id: character.profession_id,
        hotbar: character
            .skill_slots
            .iter()
            .filter(|s| s.leaf_id != 0)
            .cloned()
            .collect(),
        click_run_mode: 0,
        profession_skill_authorization: Some(selected.profession_skill_authorization.clone()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::types::{CharacterInfo, DefaultSkin, FashionInfo, SkillSlotInfo, TownFashionItem};

    #[test]
    fn battle_requires_exact_confirmed_access_and_freezes_the_original_projection() {
        use crate::domain::rejoin::freeze_duel_seats;
        use crate::tables::TransferQualification;

        let tables = crate::tables::tests::repository_profession_tables();
        let branch = ProfessionId(11);
        let mut hero = SelectedCharacter::for_test(CharacterInfo {
            character_id: 50,
            class_id: 1,
            profession_id: branch.0,
            level: 100,
            active_pet_id: Some(0),
            current_weapon_id: Some(0),
            skill_slots: tables.default_hotbar_full(branch).unwrap(),
            ..Default::default()
        });
        let describe = |hero: &SelectedCharacter| battle_player_spec(&tables, 42, 100, hero, 0, 2);
        assert!(describe(&hero).is_err());
        let completions = [tables.profession_skill_completion_key(branch).unwrap().clone()].into_iter().collect();
        hero.profession_skill_authorization = skills::confirmed_authorization(&tables, &TransferQualification {
            base_class: CharacterClassId(1), current_profession: branch, level: 100,
            confirmed_completions: &completions,
        });
        assert!(!hero.profession_skill_authorization.confirmed_rule_ids.is_empty());
        let first = describe(&hero).unwrap();
        let second = BattlePlayerSpec { player_id: 101, character_id: 51, slot: 1, ..first.clone() };
        let seats = freeze_duel_seats(&tables, &[first.clone(), second.clone()]).unwrap();
        for invalid in [None, Some(protocol::types::ProfessionSkillAuthorization { confirmed_rule_ids: vec![0] })] {
            let bad = BattlePlayerSpec { profession_skill_authorization: invalid, ..first.clone() };
            assert!(freeze_duel_seats(&tables, &[bad, second.clone()]).is_err());
        }
        hero.character.skill_slots = tables.default_hotbar_full(ProfessionId(12)).unwrap();
        assert!(describe(&hero).is_err());
        hero.character.skill_slots = tables.default_hotbar_full(branch).unwrap();
        hero.character.level = 1;
        assert!(describe(&hero).is_err());
        hero.character.level = 100;
        hero.profession_skill_authorization.confirmed_rule_ids = vec![i32::MAX];
        assert!(describe(&hero).is_err());
        assert_eq!(seats[0].profession_skill_authorization, first.profession_skill_authorization);
    }

    #[test]
    fn save_preflight_and_room_specs_share_weapon_and_hotbar_access() {
        use crate::repository::skills::validate_slots;
        let tables = crate::tables::selection_tables();
        let saved = vec![
            SkillSlotInfo {
                slot: 1,
                leaf_id: 201,
            },
            SkillSlotInfo {
                slot: 2,
                leaf_id: 200,
            },
            SkillSlotInfo {
                slot: 3,
                leaf_id: 207,
            },
        ];
        let hero = CharacterInfo {
            active_pet_id: Some(0),
            current_weapon_id: Some(8),
            class_id: 2,
            profession_id: 2,
            level: 10,
            skill_slots: saved.clone(),
            ..Default::default()
        };
        let other = CharacterInfo {
            class_id: 1,
            profession_id: 1,
            ..hero.clone()
        };
        // 同一把武器的两个职业变体均可进房；其中一个禁用叶还出现在双方普通栏。
        validate_slots(&tables, &saved).unwrap();
        let mut hero = SelectedCharacter::for_test(hero);
        let other = SelectedCharacter::for_test(other);
        let duel = build_duel_player_specs(&tables, 42, 100, &hero, 43, 101, &other).unwrap();
        hero.character.current_weapon_id = Some(0);
        let next = battle_player_spec(&tables, 42, 100, &hero, 0, 2).unwrap();
        assert_eq!(next.current_weapon_id, Some(0));
        assert_eq!(next.hotbar, saved);
        for frozen in duel {
            assert_eq!(frozen.current_weapon_id, Some(8));
            assert_eq!(frozen.appearance.unwrap().current_weapon_id, Some(8));
            assert_eq!(frozen.hotbar, saved);
        }
        for leaf in [204, 205] {
            hero.character.skill_slots[0].leaf_id = leaf;
            assert!(validate_slots(&tables, &hero.character.skill_slots).is_err());
            assert!(battle_player_spec(&tables, 42, 100, &hero, 0, 2).is_err());
            assert!(build_duel_player_specs(&tables, 42, 100, &other, 43, 101, &hero).is_err());
        }
    }

    #[test]
    fn hotbar_sixteen_slots_battle_output_preserves_saved_last_four_bindings() {
        let tables = crate::tables::tests::sixteen_slot_tables();
        let mut saved = tables.default_hotbar_full(ProfessionId(1)).unwrap();
        for entry in saved.iter_mut().filter(|entry| entry.slot >= 13) {
            entry.leaf_id = entry.slot * 100;
        }
        assert_eq!(tables.validate_hotbar(&saved), Ok(()));
        let character = CharacterInfo {
            active_pet_id: Some(0),
            current_weapon_id: Some(0),
            class_id: 1,
            profession_id: 1,
            level: 10,
            skill_slots: saved.clone(),
            ..Default::default()
        };
        let character = SelectedCharacter::for_test(character);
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
            active_pet_id: Some(0),
            current_weapon_id: Some(0),
            class_id: 1,
            profession_id: 12,
            level: 10,
            default_skins: vec![DefaultSkin {
                position: 7,
                res_fashion_id: 107,
            }],
            skill_slots: tables.default_hotbar_full(ProfessionId(12)).unwrap(),
            ..Default::default()
        };
        let mut character = SelectedCharacter::for_test(character);
        character.inventory.fashions = vec![FashionInfo {
            position: 2,
            config_id: 88,
            worn: true,
            ..Default::default()
        }];
        let town = appearance_from_character(&tables, &character).unwrap();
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
            let mut invalid = character.clone();
            invalid.character.profession_id = profession_id;
            assert!(battle_player_spec(&tables, 42, 100, &invalid, 0, 2).is_err());
        }
    }

    #[test]
    fn reject_missing_or_invalid_weapon_and_invalid_saved_hotbar() {
        let tables = crate::tables::tests::sample_tables();
        let mut c = SelectedCharacter::for_test(CharacterInfo {
            active_pet_id: Some(0),
            class_id: 1,
            profession_id: 12,
            level: 10,
            skill_slots: tables.default_hotbar_full(ProfessionId(12)).unwrap(),
            ..Default::default()
        });
        for weapon in [None, Some(-1), Some(i32::MAX)] {
            c.character.current_weapon_id = weapon;
            assert!(battle_player_spec(&tables, 42, 100, &c, 0, 2).is_err());
        }
        c.character.current_weapon_id = Some(3001);
        let spec = battle_player_spec(&tables, 42, 100, &c, 0, 2).unwrap();
        assert_eq!(spec.current_weapon_id, Some(3001));
        assert_eq!(spec.appearance.unwrap().current_weapon_id, Some(3001));
        let full = std::mem::take(&mut c.character.skill_slots);
        assert!(battle_player_spec(&tables, 42, 100, &c, 0, 2).is_err());
        c.character.skill_slots = full;
        for entry in &mut c.character.skill_slots {
            entry.leaf_id = 0;
        }
        assert!(
            battle_player_spec(&tables, 42, 100, &c, 0, 2)
                .unwrap()
                .hotbar
                .is_empty()
        );
        c.character.skill_slots[0].leaf_id = i32::MAX;
        assert!(battle_player_spec(&tables, 42, 100, &c, 0, 2).is_err());
        c.character.skill_slots[0].leaf_id = 0;
        c.character.skill_slots.pop();
        assert!(battle_player_spec(&tables, 42, 100, &c, 0, 2).is_err());
    }

    #[test]
    fn legacy_followers_are_readable_but_block_either_new_duel_seat_until_replaced() {
        use crate::mapping::character_snapshot;
        use crate::repository::character::{CharacterRow, SummaryRow};
        use crate::values::CharacterProgress;
        use protocol::types::{InventoryInfo, PetInfo};

        let tables = crate::tables::selection_tables();
        let read = |player_id, active_pet_id| {
            let mut pets = tables.initial_pets();
            pets.push(PetInfo {
                config_id: 99,
                level: 111,
                star: 40,
            });
            let snapshot = character_snapshot(
                &tables,
                player_id,
                CharacterRow {
                    summary: SummaryRow {
                        id: player_id + 1,
                        player_id,
                        name: format!("Hero{player_id}"),
                        class_id: 1,
                        profession_id: 1,
                        gender: 0,
                        level: 10,
                        hair_fashion_id: 1,
                        clothes_fashion_id: 2,
                        skin_fashion_id: 3,
                        current_weapon_id: 0,
                    },
                    active_pet_id,
                    exp: 0,
                    gold: 0,
                },
                CharacterProgress {
                    skill_slots: tables.complete_hotbar(&[]),
                    pets: pets.clone(),
                    ..Default::default()
                },
                InventoryInfo::default(),
                crate::player::character::prologue::PrologueMark::NotApplicable,
                &std::collections::HashSet::new(),
            )
            .unwrap();
            let character = snapshot.character.unwrap();
            assert_eq!(character.active_pet_id, Some(active_pet_id));
            assert_eq!(character.pets, pets);
            let selected = SelectedCharacter::for_test(character);
            let town = appearance_from_character(&tables, &selected).unwrap();
            assert_eq!(town.pet_id, active_pet_id);
            selected
        };
        let duel = |a: &SelectedCharacter, b: &SelectedCharacter| {
            build_duel_player_specs(&tables, 42, 100, a, 43, 200, b)
        };
        let first = read(100, 10);
        let second = read(200, 20);
        let frozen = duel(&first, &second).unwrap();
        for active in [30, 99] {
            let mut invalid = read(100, active);
            let original = invalid.clone();
            assert!(battle_player_spec(&tables, 42, 100, &invalid, 0, 2).is_err());
            assert!(duel(&invalid, &second).is_err());
            assert!(duel(&first, &read(200, active)).is_err());
            assert_eq!(invalid, original);
            for replacement in [0, 20] {
                invalid.character.active_pet_id = Some(replacement);
                let next = duel(&invalid, &second).unwrap();
                assert_eq!(next[0].appearance.as_ref().unwrap().pet_id, replacement);
                assert_eq!(next[1].appearance.as_ref().unwrap().pet_id, 20);
            }
        }
        assert_eq!(frozen[0].appearance.as_ref().unwrap().pet_id, 10);
        assert_eq!(frozen[1].appearance.as_ref().unwrap().pet_id, 20);
    }

    #[test]
    fn battle_and_duel_require_a_real_owned_follower_or_explicit_zero() {
        let tables = crate::tables::tests::sample_tables();
        let mut hero = SelectedCharacter::for_test(CharacterInfo {
            active_pet_id: Some(0),
            current_weapon_id: Some(0),
            class_id: 1,
            profession_id: 12,
            level: 10,
            skill_slots: tables.default_hotbar_full(ProfessionId(12)).unwrap(),
            ..Default::default()
        });
        let other = hero.clone();
        let spec = |hero: &SelectedCharacter| battle_player_spec(&tables, 42, 100, hero, 0, 2);
        hero.character.active_pet_id = Some(10);
        assert!(spec(&hero).is_err());
        hero.character.pets = tables.initial_pets();
        assert_eq!(spec(&hero).unwrap().appearance.unwrap().pet_id, 10);
        hero.character.pets[0].level = 101;
        assert!(spec(&hero).is_err());
        hero.character.pets[0].config_id = 99;
        hero.character.active_pet_id = Some(99);
        assert!(spec(&hero).is_err());
        assert!(build_duel_player_specs(&tables, 42, 100, &other, 43, 101, &hero).is_err());
        hero.character.active_pet_id = Some(0);
        assert_eq!(spec(&hero).unwrap().appearance.unwrap().pet_id, 0);
    }
}
