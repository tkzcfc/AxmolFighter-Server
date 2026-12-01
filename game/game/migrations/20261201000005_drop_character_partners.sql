-- Drop retired partner progression storage. Class ids 3/5/6/7 are no longer used.

DROP TABLE IF EXISTS character_partners;

ALTER TABLE characters
    DROP COLUMN IF EXISTS active_partner_id;
