use protocol::types::{ArmamentInfo, ArtifactSlotInfo, PetInfo, SkillLevelInfo, SkillSlotInfo};

pub struct CharacterProgress {
    pub armaments: Vec<ArmamentInfo>,
    pub armament_appearance_id: i32,
    pub skill_slots: Vec<SkillSlotInfo>,
    pub skill_levels: Vec<SkillLevelInfo>,
    pub story_seen: Vec<i64>,
    /// 服务端确认的神器槽位；只含已占用位置，缺失行表示空槽，不补零。
    pub artifact_slots: Vec<ArtifactSlotInfo>,
    pub pets: Vec<PetInfo>,
    pub active_pet_id: i32,
}

impl Default for CharacterProgress {
    fn default() -> Self {
        Self {
            armaments: Vec::new(),
            armament_appearance_id: 0,
            skill_slots: Vec::new(),
            skill_levels: Vec::new(),
            story_seen: Vec::new(),
            artifact_slots: Vec::new(),
            pets: Vec::new(),
            active_pet_id: 0,
        }
    }
}
