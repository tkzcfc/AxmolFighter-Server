-- A receipt belongs to the original character-owner pair, not just the character ID.
ALTER TABLE characters ADD UNIQUE (player_id, id);

-- Only authoritative transfer-task delivery may create a receipt. No legacy backfill.
CREATE TABLE character_transfer_completions (
    player_id BIGINT NOT NULL,
    character_id BIGINT NOT NULL,
    completion_key TEXT COLLATE "C" NOT NULL CHECK (completion_key ~ '^[a-z][a-z0-9_]*$'),
    PRIMARY KEY (player_id, character_id, completion_key),
    FOREIGN KEY (player_id, character_id) REFERENCES characters(player_id, id) ON DELETE CASCADE
);
