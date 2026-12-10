-- Confirmed artifact active slots, append-only character-owned table.
-- Only occupied positions are stored; a missing row means the slot is empty.
-- Armament ownership is validated against character_armaments by the handler.
CREATE TABLE character_artifact_slots (
    character_id BIGINT NOT NULL REFERENCES characters(id) ON DELETE CASCADE,
    slot INT NOT NULL CHECK (slot IN (1,2)),
    armament_id INT NOT NULL,
    occupation INT NOT NULL,
    star INT NOT NULL,
    PRIMARY KEY (character_id, slot)
);
