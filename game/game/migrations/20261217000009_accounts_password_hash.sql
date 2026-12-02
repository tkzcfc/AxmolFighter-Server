-- Existing accounts store plaintext passwords that cannot be converted to Argon2 hashes.
-- characters.player_id REFERENCES accounts(id) ON DELETE CASCADE, and downstream tables
-- cascade from characters, so deleting accounts is enough.
DELETE FROM accounts;

ALTER TABLE accounts RENAME COLUMN password TO password_hash;
ALTER TABLE accounts ALTER COLUMN password_hash TYPE VARCHAR(255);
