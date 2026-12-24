-- SQLx owns the transaction. Take all locks before reading legacy state and
-- keep them through DDL so no writer can populate a checked table or column.
LOCK TABLE characters, character_artifact_slots, character_armaments
    IN ACCESS EXCLUSIVE MODE;

-- Never interpret filtered rows or a pre-lock transaction snapshot as empty.
SET LOCAL row_security = off;
DO $$
BEGIN
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'Weapon migration requires READ COMMITTED isolation';
    END IF;

    IF EXISTS (SELECT FROM characters WHERE armament_appearance_id IS DISTINCT FROM 0) THEN
        RAISE EXCEPTION 'Non-default characters.armament_appearance_id requires approved offline handling';
    END IF;
    IF EXISTS (SELECT FROM character_artifact_slots) THEN
        RAISE EXCEPTION 'Non-empty character_artifact_slots requires approved offline handling';
    END IF;
    IF EXISTS (SELECT FROM character_armaments) THEN
        RAISE EXCEPTION 'Non-empty character_armaments requires approved offline handling';
    END IF;
END;
$$;

DROP TABLE character_artifact_slots RESTRICT;
DROP TABLE character_armaments RESTRICT;
ALTER TABLE characters
    DROP COLUMN armament_appearance_id RESTRICT,
    ADD COLUMN current_weapon_id INT NOT NULL DEFAULT 0 CHECK (current_weapon_id >= 0);
