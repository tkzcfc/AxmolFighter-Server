-- Game only. No Battle-store access, delivery subscription or migration of
-- legacy room results. Positive record IDs identify evidence, not chronology.
CREATE TABLE phase_one_admissions (
    admission_record BIGINT PRIMARY KEY CHECK (admission_record > 0),
    battle_id BIGINT NOT NULL CHECK (battle_id BETWEEN 1 AND 4294967295),
    party_dungeon_id BIGINT NOT NULL CHECK (party_dungeon_id > 0),
    player_id BIGINT NOT NULL CHECK (player_id > 0),
    character_id BIGINT NOT NULL REFERENCES characters(id),
    occupancy_generation BIGINT NOT NULL CHECK (occupancy_generation > 0),
    release_version BIGINT NOT NULL CHECK (release_version > 0),
    release_fingerprint BYTEA NOT NULL CHECK (octet_length(release_fingerprint) = 32),
    -- Exact PhaseOneOpening: original route, slot, target, seed, inputs,
    -- create/spec, run generation and full first/predecessor reference.
    opening BYTEA NOT NULL CHECK (octet_length(opening) > 0),
    first_record BIGINT CHECK (first_record > 0),
    previous_release BIGINT UNIQUE CHECK (previous_release > 0),
    clear_battle_id BIGINT,
    clear_party_dungeon_id BIGINT,
    clear_commit_record BIGINT CHECK (clear_commit_record > 0),
    CHECK ((first_record IS NULL) <> (previous_release IS NULL)),
    CHECK ((clear_battle_id IS NULL) = (clear_party_dungeon_id IS NULL)
       AND (clear_battle_id IS NULL) = (clear_commit_record IS NULL)
       AND (clear_battle_id IS NULL OR previous_release IS NOT NULL)),
    UNIQUE (battle_id, party_dungeon_id),
    UNIQUE (character_id, occupancy_generation),
    UNIQUE (admission_record, character_id, occupancy_generation),
    UNIQUE (admission_record, battle_id, party_dungeon_id),
    FOREIGN KEY (clear_battle_id, clear_party_dungeon_id, character_id)
        REFERENCES phase_one_personal_clears (battle_id, party_dungeon_id, character_id)
);

CREATE UNIQUE INDEX phase_one_single_root ON phase_one_admissions (character_id)
    WHERE first_record IS NOT NULL;

CREATE TABLE phase_one_occupancies (
    character_id BIGINT PRIMARY KEY,
    admission_record BIGINT NOT NULL UNIQUE,
    occupancy_generation BIGINT NOT NULL,
    FOREIGN KEY (admission_record, character_id, occupancy_generation)
        REFERENCES phase_one_admissions (admission_record, character_id, occupancy_generation)
);

-- Limited proof reference only. No outcome, lock frame, presence or results.
CREATE TABLE phase_one_releases (
    release_record BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY CHECK (release_record > 0),
    admission_record BIGINT NOT NULL UNIQUE,
    character_id BIGINT NOT NULL,
    occupancy_generation BIGINT NOT NULL,
    close_record BIGINT NOT NULL CHECK (close_record > 0),
    UNIQUE (release_record, character_id),
    FOREIGN KEY (admission_record, character_id, occupancy_generation)
        REFERENCES phase_one_admissions (admission_record, character_id, occupancy_generation)
);

ALTER TABLE phase_one_admissions ADD CONSTRAINT phase_one_previous_release_owner
    FOREIGN KEY (previous_release, character_id)
    REFERENCES phase_one_releases (release_record, character_id);

-- Store the exact delivered original and Game receipt as one indivisible row.
-- Nothing in the occupancy/closure role needs access to this relation.
CREATE TABLE phase_one_result_inbox (
    battle_id BIGINT NOT NULL,
    party_dungeon_id BIGINT NOT NULL,
    admission_record BIGINT NOT NULL,
    fact TEXT NOT NULL CHECK (fact IN ('terminal', 'seal', 'wrap')),
    -- Producer record, not an outbox row ID. Seal/wrap IDs are uint64.
    original_record BYTEA NOT NULL CHECK (octet_length(original_record) = 8
        AND original_record <> decode('0000000000000000', 'hex')),
    receipt_record BIGINT GENERATED ALWAYS AS IDENTITY UNIQUE CHECK (receipt_record > 0),
    writer_xid BIGINT NOT NULL DEFAULT txid_current() CHECK (writer_xid > 0),
    original BYTEA NOT NULL CHECK (octet_length(original) > 0),
    PRIMARY KEY (battle_id, party_dungeon_id, fact),
    FOREIGN KEY (admission_record, battle_id, party_dungeon_id)
        REFERENCES phase_one_admissions (admission_record, battle_id, party_dungeon_id)
);

REVOKE ALL ON phase_one_admissions, phase_one_occupancies, phase_one_releases,
    phase_one_result_inbox FROM PUBLIC;
