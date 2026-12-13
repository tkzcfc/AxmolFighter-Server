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
    Ok(BattlePlayerSpec {
        session_id,
        player_id,
        character_id: character.character_id,
        name: character.name.clone(),
        class_id: character.class_id,
        slot,
        camp,
        level: character.level,
        appearance: Some(town_appearance_from_character(character)),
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
