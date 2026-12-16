use protocol::types::ArtifactSlotInfo;

use crate::tables::{CharacterClassId, GameTables, ProfessionError, ProfessionId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArtifactSlotError {
    InvalidShape,
    Profession(ProfessionError),
    DifferentClass {
        slot: i32,
        occupation: i32,
        class_id: i32,
    },
    ArmamentNotOwned(i32),
}

impl ArtifactSlotError {
    pub(crate) fn code(self) -> i32 {
        match self {
            Self::InvalidShape => 3,
            Self::Profession(_) | Self::DifferentClass { .. } => 4,
            Self::ArmamentNotOwned(_) => 5,
        }
    }

    pub(crate) fn message(self) -> String {
        match self {
            Self::InvalidShape => "invalid artifact slot shape".to_string(),
            Self::Profession(err) => {
                format!("invalid artifact character profession: {}", err.message())
            }
            Self::DifferentClass {
                slot,
                occupation,
                class_id,
            } => format!(
                "artifact slot {slot} occupation {occupation} does not match character class {class_id}"
            ),
            Self::ArmamentNotOwned(id) => format!("armament {id} is not owned by this character"),
        }
    }
}

/// 请求中的全零位置表示清除；确认集合只保留占用位置并按位置排序。
pub(crate) fn validate_shape(
    slots: &[ArtifactSlotInfo],
) -> Result<Vec<ArtifactSlotInfo>, ArtifactSlotError> {
    if slots.len() > 2 {
        return Err(ArtifactSlotError::InvalidShape);
    }
    let mut seen = [false; 2];
    let mut occupied = Vec::new();
    for slot in slots {
        let index = match slot.slot {
            1 => 0,
            2 => 1,
            _ => return Err(ArtifactSlotError::InvalidShape),
        };
        if seen[index] {
            return Err(ArtifactSlotError::InvalidShape);
        }
        seen[index] = true;
        if slot.armament_id == 0 {
            if slot.occupation != 0 || slot.star != 0 {
                return Err(ArtifactSlotError::InvalidShape);
            }
            continue;
        }
        if slot.armament_id < 0
            || !(1..=4).contains(&slot.occupation)
            || !(1..=25).contains(&slot.star)
        {
            return Err(ArtifactSlotError::InvalidShape);
        }
        occupied.push(slot.clone());
    }
    occupied.sort_by_key(|slot| slot.slot);
    Ok(occupied)
}

/// occupation 是角色基础职业表索引，与武装厂商无关；两个位置均属于同一角色。
pub(crate) fn validate_for_character(
    tables: &GameTables,
    class_id: CharacterClassId,
    profession_id: ProfessionId,
    slots: &[ArtifactSlotInfo],
) -> Result<(), ArtifactSlotError> {
    tables
        .validate_profession(class_id, profession_id)
        .map_err(ArtifactSlotError::Profession)?;
    for slot in validate_shape(slots)? {
        if slot.occupation != class_id.0 {
            return Err(ArtifactSlotError::DifferentClass {
                slot: slot.slot,
                occupation: slot.occupation,
                class_id: class_id.0,
            });
        }
    }
    Ok(())
}

pub(crate) fn validate_owned(
    slots: &[ArtifactSlotInfo],
    owned: &[i32],
) -> Result<(), ArtifactSlotError> {
    for slot in slots.iter().filter(|slot| slot.armament_id != 0) {
        if !owned.contains(&slot.armament_id) {
            return Err(ArtifactSlotError::ArmamentNotOwned(slot.armament_id));
        }
    }
    Ok(())
}
