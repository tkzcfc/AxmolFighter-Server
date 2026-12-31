-- 仅明确启用序章的创角事务写入；不回填既有角色。
CREATE TABLE character_prologue (
    character_id BIGINT PRIMARY KEY REFERENCES characters(id) ON DELETE CASCADE,
    preset_id INTEGER NOT NULL CHECK (preset_id > 0),
    state TEXT NOT NULL CHECK (state IN ('pending', 'completed', 'skipped'))
);
