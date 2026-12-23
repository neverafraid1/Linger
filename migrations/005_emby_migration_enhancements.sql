-- Emby full migration enhancements:
-- 1. Server-managed source user identity for safe retry/resume on created accounts.
-- 2. Source identity on playlists for per-user idempotent sync.
-- 3. Idempotent event fingerprint on playback_activity for Playback Reporting history import.
-- 4. Structured per-module summary JSON on emby_import_jobs.

ALTER TABLE users
    ADD COLUMN IF NOT EXISTS source_server_id TEXT,
    ADD COLUMN IF NOT EXISTS source_user_id TEXT;

CREATE UNIQUE INDEX IF NOT EXISTS users_source_identity_unique
    ON users (source_server_id, source_user_id)
    WHERE source_server_id IS NOT NULL AND source_user_id IS NOT NULL;

ALTER TABLE playlists
    ADD COLUMN IF NOT EXISTS source_server_id TEXT,
    ADD COLUMN IF NOT EXISTS source_item_id TEXT;

CREATE UNIQUE INDEX IF NOT EXISTS playlists_source_identity_unique
    ON playlists (user_id, source_server_id, source_item_id)
    WHERE source_server_id IS NOT NULL AND source_item_id IS NOT NULL;

ALTER TABLE playback_activity
    ADD COLUMN IF NOT EXISTS source_import_key TEXT;

CREATE UNIQUE INDEX IF NOT EXISTS playback_activity_source_import_key_unique
    ON playback_activity (source_import_key)
    WHERE source_import_key IS NOT NULL;

ALTER TABLE emby_import_jobs
    ADD COLUMN IF NOT EXISTS summary_json JSONB NOT NULL DEFAULT '{}'::jsonb;

-- Expression index backing Emby migration marker lookups (`version_candidates_by_emby_import`).
-- Uses `IS NOT NULL` on the exact extracted text expression so PostgreSQL infers
-- partial-index eligibility directly from `= $1` without requiring a redundant `?` check.
CREATE INDEX IF NOT EXISTS media_entities_emby_import_idx
    ON media_entities (
        (extra_data->'LinlangEmbyImport'->>'ServerId'),
        (extra_data->'LinlangEmbyImport'->>'ItemId')
    )
    WHERE primary_version_id IS NOT NULL
      AND (extra_data->'LinlangEmbyImport'->>'ServerId') IS NOT NULL;
