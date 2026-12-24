use protocol::types::{PetInfo, SkillLevelInfo, SkillSlotInfo};

#[derive(Default)]
pub struct CharacterProgress {
    pub skill_slots: Vec<SkillSlotInfo>,
    pub skill_levels: Vec<SkillLevelInfo>,
    pub story_seen: Vec<i64>,
    pub pets: Vec<PetInfo>,
}
