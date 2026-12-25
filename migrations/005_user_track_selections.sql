CREATE TABLE IF NOT EXISTS user_track_selections (
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    scope_type TEXT NOT NULL CHECK (scope_type IN ('item', 'series')),
    scope_id BIGINT NOT NULL,
    track_type TEXT NOT NULL CHECK (track_type IN ('audio', 'subtitle')),
    selection JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (user_id, scope_type, scope_id, track_type)
);

CREATE INDEX IF NOT EXISTS idx_user_track_selections_user_type
    ON user_track_selections (user_id, track_type);
