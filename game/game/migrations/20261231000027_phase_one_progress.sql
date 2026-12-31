-- Game business projections only, not Battle originals, handoff ACKs, occupancy
-- releases or FirstClear ordering. There is no import from prior battle results.
CREATE TABLE phase_one_personal_clears (
    battle_id BIGINT NOT NULL CHECK (battle_id BETWEEN 1 AND 4294967295),
    party_dungeon_id BIGINT NOT NULL CHECK (party_dungeon_id > 0),
    player_id BIGINT NOT NULL CHECK (player_id > 0),
    character_id BIGINT NOT NULL REFERENCES characters(id) ON DELETE CASCADE,
    slot INTEGER NOT NULL CHECK (slot = 0),
    source_service BIGINT NOT NULL CHECK (source_service BETWEEN 0 AND 4294967295),
    source_instance INTEGER NOT NULL CHECK (source_instance >= 0),
    -- The opaque generation in the original opening, producer record IDs and
    -- frame counters are nonzero uint64 in network byte order. Game admission
    -- and receipt identities remain positive signed BIGINTs.
    run_generation BYTEA NOT NULL CHECK (octet_length(run_generation) = 8
        AND run_generation <> decode('0000000000000000', 'hex')),
    release_version BIGINT NOT NULL CHECK (release_version > 0),
    release_fingerprint BYTEA NOT NULL CHECK (octet_length(release_fingerprint) = 32),
    inputs_digest BYTEA NOT NULL CHECK (octet_length(inputs_digest) = 32),
    admission_record BIGINT NOT NULL CHECK (admission_record > 0),
    terminal_record BYTEA NOT NULL CHECK (octet_length(terminal_record) = 8
        AND terminal_record <> decode('0000000000000000', 'hex')),
    receipt_record BIGINT NOT NULL CHECK (receipt_record > 0),
    copy_id INTEGER NOT NULL CHECK (copy_id > 0),
    difficulty TEXT NOT NULL CHECK (difficulty = 'normal'),
    lock_frame BYTEA NOT NULL CHECK (octet_length(lock_frame) = 8 AND lock_frame <> decode('0000000000000000', 'hex')),
    PRIMARY KEY (battle_id, party_dungeon_id),
    UNIQUE (battle_id, party_dungeon_id, character_id)
);

CREATE INDEX phase_one_personal_history
    ON phase_one_personal_clears (character_id, copy_id, difficulty);

CREATE TABLE phase_one_personal_seals (
    battle_id BIGINT NOT NULL,
    party_dungeon_id BIGINT NOT NULL,
    character_id BIGINT NOT NULL,
    seal_record BYTEA NOT NULL CHECK (octet_length(seal_record) = 8
        AND seal_record <> decode('0000000000000000', 'hex')),
    seal_receipt BIGINT NOT NULL CHECK (seal_receipt > 0),
    seal_frame BYTEA NOT NULL CHECK (octet_length(seal_frame) = 8 AND seal_frame <> decode('0000000000000000', 'hex')),
    final_entry BIGINT NOT NULL CHECK (final_entry = 0),
    PRIMARY KEY (battle_id, party_dungeon_id, character_id),
    FOREIGN KEY (battle_id, party_dungeon_id, character_id)
        REFERENCES phase_one_personal_clears (battle_id, party_dungeon_id, character_id) ON DELETE CASCADE
);

-- One fixed character-XP line per eligible original seat. The immutable line
-- is also the completion receipt. No partial, zero, coin or mail settlement.
CREATE TABLE phase_one_stage_exp_grants (
    battle_id BIGINT NOT NULL,
    party_dungeon_id BIGINT NOT NULL,
    character_id BIGINT NOT NULL,
    reward_id BIGINT NOT NULL CHECK (reward_id BETWEEN 1 AND 4294967295),
    line_id BIGINT NOT NULL CHECK (line_id BETWEEN 1 AND 4294967295),
    order_version BIGINT NOT NULL CHECK (order_version > 0),
    amount BIGINT NOT NULL CHECK (amount BETWEEN 1 AND 4294967295),
    level_before INTEGER NOT NULL CHECK (level_before > 0),
    exp_before BIGINT NOT NULL CHECK (exp_before >= 0),
    level_after INTEGER NOT NULL CHECK (level_after >= level_before),
    exp_after BIGINT NOT NULL CHECK (exp_after >= 0),
    PRIMARY KEY (battle_id, party_dungeon_id, character_id),
    FOREIGN KEY (battle_id, party_dungeon_id, character_id)
        REFERENCES phase_one_personal_seals ON DELETE CASCADE,
    CHECK (level_after > level_before OR exp_after - exp_before = amount)
);
