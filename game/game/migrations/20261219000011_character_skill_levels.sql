CREATE TABLE character_skill_levels (
    character_id BIGINT NOT NULL REFERENCES characters(id) ON DELETE CASCADE,
    leaf_id INTEGER NOT NULL CHECK (leaf_id > 0),
    level INTEGER NOT NULL CHECK (level >= 1),
    PRIMARY KEY (character_id, leaf_id)
);
