-- Trakt & DuckLog per-user OAuth bindings and bidirectional sync state.

CREATE TABLE IF NOT EXISTS user_scrobble_accounts (
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    provider TEXT NOT NULL CHECK (provider IN ('trakt', 'ducklog')),
    enabled BOOLEAN NOT NULL DEFAULT TRUE,
    remote_username TEXT,
    access_token TEXT NOT NULL,
    refresh_token TEXT NOT NULL,
    token_expires_at TIMESTAMPTZ NOT NULL,
    scrobble_enabled BOOLEAN NOT NULL DEFAULT TRUE,
    sync_manual_playstate BOOLEAN NOT NULL DEFAULT TRUE,
    sync_favorites BOOLEAN NOT NULL DEFAULT FALSE,
    sync_collection BOOLEAN NOT NULL DEFAULT FALSE,
    import_watched_enabled BOOLEAN NOT NULL DEFAULT TRUE,
    import_playback_progress BOOLEAN NOT NULL DEFAULT TRUE,
    skip_unwatched_import BOOLEAN NOT NULL DEFAULT TRUE,
    excluded_library_ids UUID[] NOT NULL DEFAULT '{}',
    binding_version BIGINT NOT NULL DEFAULT 1,
    last_activities JSONB NOT NULL DEFAULT '{}'::jsonb,
    last_etags JSONB NOT NULL DEFAULT '{}'::jsonb,
    last_sync_at TIMESTAMPTZ,
    last_error TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (user_id, provider)
);

CREATE INDEX IF NOT EXISTS idx_user_scrobble_accounts_provider_enabled
    ON user_scrobble_accounts (provider, enabled);
