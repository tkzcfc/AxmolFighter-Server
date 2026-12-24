use std::collections::HashSet;

use protocol::types::{FashionInfo, PetInfo};

/// Generic sync-input code; Fashion/Pet responses have no dedicated enum.
const CODE_INVALID_SYNC_INPUT: i32 = 3;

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

/// character_pets 主键是 (character_id, config_id)。level 下界为 1；star 与 active_pet_id 下界为 0。
pub(super) fn validate_pet_sync(pets: &[PetInfo], active_pet_id: i32) -> Result<(), (i32, String)> {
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

    fn pet(config_id: i32, level: i32, star: i32) -> PetInfo {
        PetInfo {
            config_id,
            level,
            star,
        }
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
            (
                vec![valid.clone(), pet(3, 2, 0)],
                0,
                "duplicate pet config_id",
            ),
        ] {
            assert_eq!(
                validate_pet_sync(&items, active_pet_id).unwrap_err(),
                (3, message.to_string()),
                "expected {message} for active_pet_id={active_pet_id}"
            );
        }
    }
}
