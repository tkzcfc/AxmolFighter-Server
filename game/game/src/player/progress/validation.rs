use std::collections::HashSet;

use protocol::types::{ArmamentInfo, FashionInfo, PetInfo};

/// Generic sync-input code; Fashion/Armament/Pet responses have no dedicated enum.
const CODE_INVALID_SYNC_INPUT: i32 = 3;
/// Proposed armaments omit a config still referenced by character_artifact_slots.
const CODE_STILL_EQUIPPED: i32 = 4;

fn invalid_sync(message: &str) -> (i32, String) {
    (CODE_INVALID_SYNC_INPUT, message.to_string())
}

/// character_fashions 行以 config_id 标识装扮；config_id 必须为正。该表对 config_id / position 无唯一约束。
pub(super) fn validate_fashion_wear(fashions: &[FashionInfo]) -> Result<(), (i32, String)> {
    for fashion in fashions {
        if fashion.config_id <= 0 {
            return Err(invalid_sync("fashion config_id must be positive"));
        }
    }
    Ok(())
}

/// character_armaments 主键是 (character_id, config_id)。level 下界为 1；star、grade、skin_id、skill_id、appearance_id 下界为 0。
pub(super) fn validate_armament_sync(
    armaments: &[ArmamentInfo],
    appearance_id: i32,
) -> Result<(), (i32, String)> {
    let mut seen = HashSet::new();
    for armament in armaments {
        if armament.config_id <= 0 {
            return Err(invalid_sync("armament config_id must be positive"));
        }
        if !seen.insert(armament.config_id) {
            return Err(invalid_sync("duplicate armament config_id"));
        }
        if armament.level < 1 {
            return Err(invalid_sync("armament level is below 1"));
        }
        if armament.star < 0 {
            return Err(invalid_sync("armament star is negative"));
        }
        if armament.grade < 0 {
            return Err(invalid_sync("armament grade is negative"));
        }
        if armament.skin_id < 0 {
            return Err(invalid_sync("armament skin_id is negative"));
        }
        if armament.skill_id < 0 {
            return Err(invalid_sync("armament skill_id is negative"));
        }
    }
    if appearance_id < 0 {
        return Err(invalid_sync("armament appearance_id is negative"));
    }
    Ok(())
}

/// character_pets 主键是 (character_id, config_id)。level 下界为 1；star 与 active_pet_id 下界为 0。
pub(super) fn validate_pet_sync(
    pets: &[PetInfo],
    active_pet_id: i32,
) -> Result<(), (i32, String)> {
    let mut seen = HashSet::new();
    for pet in pets {
        if pet.config_id <= 0 {
            return Err(invalid_sync("pet config_id must be positive"));
        }
        if !seen.insert(pet.config_id) {
            return Err(invalid_sync("duplicate pet config_id"));
        }
        if pet.level < 1 {
            return Err(invalid_sync("pet level is below 1"));
        }
        if pet.star < 0 {
            return Err(invalid_sync("pet star is negative"));
        }
    }
    if active_pet_id < 0 {
        return Err(invalid_sync("active pet id is negative"));
    }
    Ok(())
}

/// character_artifact_slots.armament_id > 0 是仍装备的武装 config_id；提议集合必须保留这些正数引用。
pub(super) fn validate_armament_refs_preserved(
    proposed: &[ArmamentInfo],
    referenced_armament_ids: &[i32],
) -> Result<(), (i32, String)> {
    for &referenced in referenced_armament_ids {
        // armament_id > 0 才是占用引用；空槽不入库，0 不是装备引用。
        if referenced <= 0 {
            continue;
        }
        if !proposed.iter().any(|armament| armament.config_id == referenced) {
            return Err((
                CODE_STILL_EQUIPPED,
                format!("cannot delete still-equipped armament {referenced}"),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fashion(config_id: i32, position: i32) -> FashionInfo {
        FashionInfo {
            config_id,
            position,
            worn: true,
            ..Default::default()
        }
    }

    fn armament(
        config_id: i32,
        level: i32,
        star: i32,
        grade: i32,
        skin_id: i32,
        skill_id: i32,
    ) -> ArmamentInfo {
        ArmamentInfo {
            config_id,
            level,
            star,
            grade,
            skin_id,
            skill_id,
        }
    }

    fn pet(config_id: i32, level: i32, star: i32) -> PetInfo {
        PetInfo {
            config_id,
            level,
            star,
        }
    }

    fn valid_armament(config_id: i32) -> ArmamentInfo {
        armament(config_id, 1, 0, 0, 0, 0)
    }

    #[test]
    fn fashion_preflight_accepts_empty_exact_i32_max_and_unconstrained_position() {
        assert!(validate_fashion_wear(&[]).is_ok());
        assert!(validate_fashion_wear(&[fashion(1, 0)]).is_ok());
        assert!(validate_fashion_wear(&[fashion(i32::MAX, i32::MAX)]).is_ok());
        // character_fashions 没有 config_id/position 唯一约束，不发明槽位归属。
        assert!(validate_fashion_wear(&[fashion(1, -3), fashion(1, i32::MIN)]).is_ok());
    }

    #[test]
    fn fashion_preflight_rejects_non_positive_config_id_including_mixed_collection() {
        assert_eq!(
            validate_fashion_wear(&[fashion(0, 1)]).unwrap_err(),
            (3, "fashion config_id must be positive".to_string())
        );
        assert_eq!(
            validate_fashion_wear(&[fashion(-1, 1)]).unwrap_err(),
            (3, "fashion config_id must be positive".to_string())
        );
        assert_eq!(
            validate_fashion_wear(&[fashion(1, 2), fashion(0, 3)]).unwrap_err(),
            (3, "fashion config_id must be positive".to_string())
        );
    }

    #[test]
    fn armament_preflight_accepts_empty_exact_lower_bounds_and_i32_max() {
        assert!(validate_armament_sync(&[], 0).is_ok());
        assert!(validate_armament_sync(&[valid_armament(1)], 0).is_ok());
        assert!(validate_armament_sync(
            &[armament(i32::MAX, i32::MAX, i32::MAX, i32::MAX, i32::MAX, i32::MAX)],
            i32::MAX
        )
        .is_ok());
        // appearance_id 不要求出现在本次武装集合里。
        assert!(validate_armament_sync(&[valid_armament(7)], 99).is_ok());
    }

    #[test]
    fn armament_preflight_rejects_below_bounds_duplicates_and_mixed_collection() {
        let valid = valid_armament(7);
        for (items, appearance_id, message) in [
            (vec![armament(0, 1, 0, 0, 0, 0)], 0, "armament config_id must be positive"),
            (vec![armament(-1, 1, 0, 0, 0, 0)], 0, "armament config_id must be positive"),
            (vec![armament(7, 0, 0, 0, 0, 0)], 0, "armament level is below 1"),
            (vec![armament(7, 1, -1, 0, 0, 0)], 0, "armament star is negative"),
            (vec![armament(7, 1, 0, -1, 0, 0)], 0, "armament grade is negative"),
            (vec![armament(7, 1, 0, 0, -1, 0)], 0, "armament skin_id is negative"),
            (vec![armament(7, 1, 0, 0, 0, -1)], 0, "armament skill_id is negative"),
            (vec![valid.clone()], -1, "armament appearance_id is negative"),
            (
                vec![valid.clone(), armament(8, 0, 0, 0, 0, 0)],
                0,
                "armament level is below 1",
            ),
            (
                vec![valid.clone(), valid_armament(7)],
                0,
                "duplicate armament config_id",
            ),
        ] {
            assert_eq!(
                validate_armament_sync(&items, appearance_id).unwrap_err(),
                (3, message.to_string()),
                "expected {message} for appearance_id={appearance_id}"
            );
        }
    }

    #[test]
    fn pet_preflight_accepts_empty_exact_lower_bounds_and_i32_max() {
        assert!(validate_pet_sync(&[], 0).is_ok());
        assert!(validate_pet_sync(&[pet(1, 1, 0)], 0).is_ok());
        assert!(validate_pet_sync(&[pet(i32::MAX, i32::MAX, i32::MAX)], i32::MAX).is_ok());
        // active_pet_id 不要求出现在本次宠物集合里。
        assert!(validate_pet_sync(&[pet(3, 1, 0)], 99).is_ok());
    }

    #[test]
    fn pet_preflight_rejects_below_bounds_duplicates_and_mixed_collection() {
        let valid = pet(3, 1, 0);
        for (items, active_pet_id, message) in [
            (vec![pet(0, 1, 0)], 0, "pet config_id must be positive"),
            (vec![pet(-1, 1, 0)], 0, "pet config_id must be positive"),
            (vec![pet(3, 0, 0)], 0, "pet level is below 1"),
            (vec![pet(3, 1, -1)], 0, "pet star is negative"),
            (vec![valid.clone()], -1, "active pet id is negative"),
            (vec![valid.clone(), pet(4, 0, 0)], 0, "pet level is below 1"),
            (vec![valid.clone(), pet(3, 2, 0)], 0, "duplicate pet config_id"),
        ] {
            assert_eq!(
                validate_pet_sync(&items, active_pet_id).unwrap_err(),
                (3, message.to_string()),
                "expected {message} for active_pet_id={active_pet_id}"
            );
        }
    }

    #[test]
    fn armament_ref_preservation_allows_empty_and_nonreferenced_deletion() {
        // 本函数只证明去留策略，不打开连接、不发 SQL。
        assert!(validate_armament_refs_preserved(&[], &[]).is_ok());
        assert!(validate_armament_refs_preserved(&[valid_armament(3002)], &[]).is_ok());
        // 0 不是占用引用；没有正数引用时清空提议集合合法。
        assert!(validate_armament_refs_preserved(&[], &[0]).is_ok());
        assert!(validate_armament_refs_preserved(&[valid_armament(3002)], &[0]).is_ok());
    }

    #[test]
    fn armament_ref_preservation_keeps_referenced_and_rejects_omit() {
        // 仍装备的必须留在提议集合；未引用的可以删。不是 SQL 集成。
        assert!(validate_armament_refs_preserved(
            &[valid_armament(3001), valid_armament(3002)],
            &[3001]
        )
        .is_ok());
        assert_eq!(
            validate_armament_refs_preserved(&[valid_armament(3002)], &[3001]).unwrap_err(),
            (4, "cannot delete still-equipped armament 3001".to_string())
        );
        assert_eq!(
            validate_armament_refs_preserved(&[], &[3001]).unwrap_err(),
            (4, "cannot delete still-equipped armament 3001".to_string())
        );
        assert_eq!(
            validate_armament_refs_preserved(&[valid_armament(3001)], &[3001, 3002]).unwrap_err(),
            (4, "cannot delete still-equipped armament 3002".to_string())
        );
    }
}
