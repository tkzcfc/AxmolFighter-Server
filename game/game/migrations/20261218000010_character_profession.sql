-- The game startup fills legacy rows from the configured parentless profession for
-- each class, then enforces NOT NULL before accepting client requests.
ALTER TABLE characters ADD COLUMN profession_id INT CHECK (profession_id > 0);
