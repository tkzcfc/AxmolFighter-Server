use protocol::types::{PetInfo, SkillSlotInfo};

#[derive(Default)]
pub struct CharacterProgress {
    pub skill_slots: Vec<SkillSlotInfo>,
    pub story_seen: Vec<i64>,
    pub pets: Vec<PetInfo>,
}
