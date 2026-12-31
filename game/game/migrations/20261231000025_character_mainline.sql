-- Only new actions create rows; no legacy completion or rewards are inferred.
CREATE TABLE character_mainline (
    character_id BIGINT PRIMARY KEY REFERENCES characters(id) ON DELETE CASCADE,
    rule_version BIGINT NOT NULL CHECK (rule_version BETWEEN 1 AND 4294967295),
    tracked_task_id BIGINT CHECK (tracked_task_id BETWEEN 1 AND 4294967295),
    UNIQUE (character_id, rule_version)
);

CREATE TABLE character_mainline_receipts (
    character_id BIGINT NOT NULL REFERENCES characters(id) ON DELETE CASCADE,
    operation_id BIGINT NOT NULL CHECK (operation_id > 0),
    rule_version BIGINT NOT NULL CHECK (rule_version BETWEEN 1 AND 4294967295),
    kind TEXT NOT NULL CHECK (kind IN ('accept', 'submit', 'track')),
    task_id BIGINT CHECK (task_id BETWEEN 1 AND 4294967295),
    requested_acceptance_id BIGINT CHECK (requested_acceptance_id > 0),
    npc_town_id BIGINT CHECK (npc_town_id BETWEEN 1 AND 4294967295),
    npc_slot BIGINT CHECK (npc_slot BETWEEN 1 AND 4294967295),
    npc_id BIGINT CHECK (npc_id BETWEEN 1 AND 4294967295),
    accepted_enter_id BIGINT CHECK (accepted_enter_id > 0),
    result TEXT NOT NULL,
    accepted_id BIGINT CHECK (accepted_id > 0),
    PRIMARY KEY (character_id, operation_id),
    CHECK ((npc_town_id IS NULL) = (npc_slot IS NULL) AND (npc_slot IS NULL) = (npc_id IS NULL)),
    CHECK ((npc_id IS NULL) = (accepted_enter_id IS NULL)),
    CHECK ((kind = 'submit') = (requested_acceptance_id IS NOT NULL)),
    CHECK (kind = 'track' OR task_id IS NOT NULL),
    CHECK (kind <> 'submit' OR npc_id IS NOT NULL),
    CHECK (kind <> 'track' OR npc_id IS NULL),
    CHECK ((result = 'accepted') = (accepted_id IS NOT NULL)),
    CHECK (
        (result = 'accepted' AND kind = 'accept') OR
        (result IN ('submitted_no_reward', 'submitted_exp') AND kind = 'submit') OR
        (result = 'tracked' AND kind = 'track') OR
        result IN ('wrong_npc', 'version_mismatch', 'level_required', 'task_unavailable',
                   'already_accepted', 'not_accepted', 'wrong_acceptance', 'already_submitted',
                   'goal_incomplete', 'experience_unavailable', 'experience_carry_failed')
    )
);

CREATE TABLE character_mainline_tasks (
    character_id BIGINT NOT NULL,
    rule_version BIGINT NOT NULL,
    task_id BIGINT NOT NULL CHECK (task_id BETWEEN 1 AND 4294967295),
    previous_task_id BIGINT CHECK (previous_task_id <> task_id),
    acceptance_id BIGINT NOT NULL CHECK (acceptance_id > 0),
    accepted_operation_id BIGINT NOT NULL,
    submitted_operation_id BIGINT CHECK (submitted_operation_id <> accepted_operation_id),
    PRIMARY KEY (character_id, task_id),
    UNIQUE (character_id, acceptance_id),
    UNIQUE (character_id, accepted_operation_id),
    UNIQUE (character_id, submitted_operation_id),
    UNIQUE (character_id, acceptance_id, submitted_operation_id),
    FOREIGN KEY (character_id, rule_version)
        REFERENCES character_mainline(character_id, rule_version) ON DELETE CASCADE,
    FOREIGN KEY (character_id, previous_task_id)
        REFERENCES character_mainline_tasks(character_id, task_id),
    FOREIGN KEY (character_id, accepted_operation_id)
        REFERENCES character_mainline_receipts(character_id, operation_id),
    FOREIGN KEY (character_id, submitted_operation_id)
        REFERENCES character_mainline_receipts(character_id, operation_id)
);

CREATE UNIQUE INDEX character_mainline_single_root
    ON character_mainline_tasks (character_id) WHERE previous_task_id IS NULL;
CREATE UNIQUE INDEX character_mainline_single_successor
    ON character_mainline_tasks (character_id, previous_task_id) WHERE previous_task_id IS NOT NULL;
CREATE UNIQUE INDEX character_mainline_single_active
    ON character_mainline_tasks (character_id) WHERE submitted_operation_id IS NULL;

-- Success with no reward has a receipt and submission source, but no reward row.
CREATE TABLE character_mainline_exp_grants (
    character_id BIGINT NOT NULL,
    acceptance_id BIGINT NOT NULL,
    operation_id BIGINT NOT NULL,
    amount BIGINT NOT NULL CHECK (amount BETWEEN 1 AND 4294967295),
    level_before INT NOT NULL CHECK (level_before > 0),
    exp_before BIGINT NOT NULL CHECK (exp_before >= 0),
    level_after INT NOT NULL CHECK (level_after >= level_before),
    exp_after BIGINT NOT NULL CHECK (exp_after >= 0),
    PRIMARY KEY (character_id, acceptance_id),
    UNIQUE (character_id, operation_id),
    FOREIGN KEY (character_id, acceptance_id, operation_id)
        REFERENCES character_mainline_tasks(character_id, acceptance_id, submitted_operation_id)
        ON DELETE CASCADE,
    CHECK (level_after > level_before OR exp_after - exp_before = amount)
);
