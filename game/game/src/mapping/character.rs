use protocol::types::{
    CharacterInfo, DefaultSkin, EquipmentInfo, FashionInfo, TownAppearance, TownFashionItem,
};

use crate::values::CharacterProgress;

/// 城镇和联网战斗共用展示外观，战斗属性由其他字段提供。
pub(crate) fn town_appearance_from_character(character: &CharacterInfo) -> TownAppearance {
    let fashions = character
        .fashions
        .iter()
        .filter(|fashion| fashion.worn)
        .map(|fashion| TownFashionItem {
            position: fashion.position,
            config_id: fashion.config_id,
        })
        .collect();
    TownAppearance {
        class_id: character.class_id,
        name: character.name.clone(),
        level: character.level,
        fashions,
        pet_id: character.active_pet_id,
        base_skins: character.default_skins.clone(),
        armament_id: character.armament_appearance_id,
    }
}

pub(crate) fn character_to_proto(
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
