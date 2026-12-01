-- character_skill_slots.slot now stores a HotbarSlotId instead of an EnumSkillSlot value.
-- Old rows have a different meaning, so they are cleared; characters fall back to their
-- profession's default loadout until they save a new hotbar.

DELETE FROM character_skill_slots;
