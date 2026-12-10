CREATE TABLE character_story_seen (
    character_id BIGINT NOT NULL REFERENCES characters(id) ON DELETE CASCADE,
    story_id BIGINT NOT NULL CHECK (story_id > 0),
    PRIMARY KEY (character_id, story_id)
);
