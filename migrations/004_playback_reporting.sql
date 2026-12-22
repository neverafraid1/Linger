-- Playback reporting activity log and ignored-user exclusions.

CREATE TABLE IF NOT EXISTS playback_activity (
    id BIGSERIAL PRIMARY KEY,
    started_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    user_id UUID REFERENCES users(id) ON DELETE SET NULL,
    user_id_raw TEXT NOT NULL,
    user_name_snapshot TEXT NOT NULL DEFAULT '',
    item_id UUID,
    item_public_id TEXT NOT NULL DEFAULT '',
    entity_id UUID,
    series_id UUID,
    series_name TEXT,
    item_type TEXT NOT NULL,
    item_name TEXT NOT NULL,
    playback_method TEXT NOT NULL DEFAULT 'DirectPlay',
    transcode_reasons TEXT NOT NULL DEFAULT '',
    client_name TEXT NOT NULL DEFAULT '',
    device_id TEXT NOT NULL DEFAULT '',
    device_name TEXT NOT NULL DEFAULT '',
    remote_address TEXT NOT NULL DEFAULT '',
    play_duration_secs INTEGER NOT NULL DEFAULT 0 CHECK (play_duration_secs >= 0),
    pause_duration_secs INTEGER NOT NULL DEFAULT 0
        CHECK (pause_duration_secs >= 0 AND pause_duration_secs <= play_duration_secs)
);

CREATE INDEX IF NOT EXISTS idx_playback_activity_started_at
    ON playback_activity (started_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_playback_activity_user_id
    ON playback_activity (user_id)
    WHERE user_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_playback_activity_user_raw_started
    ON playback_activity (user_id_raw, started_at DESC);
CREATE INDEX IF NOT EXISTS idx_playback_activity_type_started
    ON playback_activity (item_type, started_at DESC);

CREATE TABLE IF NOT EXISTS playback_reporting_ignored_users (
    user_id_raw TEXT PRIMARY KEY,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
