-- A qualification references the already committed personal win. Neither the
-- release nor the participation mode creates a new qualification namespace.
ALTER TABLE phase_one_personal_clears
    ADD CONSTRAINT phase_one_clear_original_target
    UNIQUE (battle_id, party_dungeon_id, character_id, copy_id, difficulty);

CREATE TABLE phase_one_first_clears (
    character_id BIGINT NOT NULL,
    copy_id INTEGER NOT NULL,
    difficulty TEXT NOT NULL,
    battle_id BIGINT NOT NULL,
    party_dungeon_id BIGINT NOT NULL,
    PRIMARY KEY (character_id, copy_id, difficulty),
    FOREIGN KEY (battle_id, party_dungeon_id, character_id, copy_id, difficulty)
        REFERENCES phase_one_personal_clears
            (battle_id, party_dungeon_id, character_id, copy_id, difficulty)
        ON DELETE RESTRICT
);
