-- SQLx holds this lock through the drop, excluding writes after the check.
LOCK TABLE character_skill_levels IN ACCESS EXCLUSIVE MODE;

-- Filtered rows or a pre-lock snapshot must not be mistaken for an empty table.
SET LOCAL row_security = off;
DO $$
BEGIN
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'Skill level migration requires READ COMMITTED isolation';
    END IF;
    IF EXISTS (SELECT FROM character_skill_levels) THEN
        RAISE EXCEPTION 'Non-empty character_skill_levels requires approved offline handling';
    END IF;
END;
$$;

DROP TABLE character_skill_levels RESTRICT;
