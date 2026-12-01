/// 与客户端 FashionDefaults / FashionPosition 对齐的创角外观表。
/// 可选职业仅 1/2/4（剑士/游侠/法师）；3/5/6/7 已废弃且不回退。

pub const POS_CLOTHES: i32 = 2;
pub const POS_HAIR: i32 = 4;
pub const POS_SKIN: i32 = 7;

const VARIANT_COUNT: usize = 5;

struct ClassAppearance {
    hair: [i32; VARIANT_COUNT],
    clothes: [i32; VARIANT_COUNT],
    skin: [i32; VARIANT_COUNT],
}

const SWORDMAN: ClassAppearance = ClassAppearance {
    hair: [101004, 101044, 101054, 101064, 101074],
    clothes: [101002, 101042, 101052, 101062, 101072],
    skin: [101007, 101047, 101057, 101067, 101077],
};

const RANGER: ClassAppearance = ClassAppearance {
    hair: [102004, 102044, 102054, 102064, 102074],
    clothes: [102002, 102042, 102052, 102062, 102072],
    skin: [102007, 102047, 102057, 102067, 102077],
};

const MAGE: ClassAppearance = ClassAppearance {
    hair: [104004, 104044, 104054, 104064, 104074],
    clothes: [104002, 104042, 104052, 104062, 104072],
    skin: [104007, 104047, 104057, 104067, 104077],
};

pub struct CreateAppearance {
    pub hair_id: i32,
    pub clothes_id: i32,
    pub skin_id: i32,
}

/// 可选职业仅 1/2/4。
pub fn is_selectable_class(class_id: i32) -> bool {
    appearance_for_class(class_id).is_some()
}

fn appearance_for_class(class_id: i32) -> Option<&'static ClassAppearance> {
    match class_id {
        1 => Some(&SWORDMAN),
        2 => Some(&RANGER),
        4 => Some(&MAGE),
        _ => None,
    }
}

fn find_variant(ids: &[i32; VARIANT_COUNT], id: i32) -> Option<usize> {
    ids.iter().position(|v| *v == id)
}

/// 校验创角头发/衣服 id，并按衣服方案下标得到皮肤 id。
/// 未知职业直接拒绝，不回退。
pub fn resolve_create_appearance(
    class_id: i32,
    hair_id: i32,
    clothes_id: i32,
) -> Option<CreateAppearance> {
    let appearance = appearance_for_class(class_id)?;
    if find_variant(&appearance.hair, hair_id).is_none() {
        return None;
    }
    let clothes_variant = find_variant(&appearance.clothes, clothes_id)?;
    Some(CreateAppearance {
        hair_id,
        clothes_id,
        skin_id: appearance.skin[clothes_variant],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swordman_accepts_known_hair_and_clothes() {
        let appearance =
            resolve_create_appearance(1, 101004, 101002).expect("swordman appearance");
        assert_eq!(appearance.hair_id, 101004);
        assert_eq!(appearance.clothes_id, 101002);
        assert_eq!(appearance.skin_id, 101007);
    }

    #[test]
    fn ranger_and_mage_accept_known_ids() {
        let ranger = resolve_create_appearance(2, 102004, 102002).expect("ranger appearance");
        assert_eq!(ranger.skin_id, 102007);
        let mage = resolve_create_appearance(4, 104004, 104002).expect("mage appearance");
        assert_eq!(mage.skin_id, 104007);
    }

    #[test]
    fn base_class_rejects_invalid_hair_or_clothes() {
        assert!(resolve_create_appearance(1, 0, 101002).is_none());
        assert!(resolve_create_appearance(1, 101004, 0).is_none());
    }

    #[test]
    fn retired_and_unknown_classes_rejected() {
        for class_id in [0, 3, 5, 6, 7, 8, i32::MAX] {
            assert!(
                !is_selectable_class(class_id),
                "class {class_id} must be rejected"
            );
            assert!(resolve_create_appearance(class_id, 0, 0).is_none());
            assert!(resolve_create_appearance(class_id, 101004, 101002).is_none());
        }
    }
}
