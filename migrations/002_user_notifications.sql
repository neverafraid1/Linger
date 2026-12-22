-- Emby-compatible user notifications / webhooks configuration table.
CREATE TABLE IF NOT EXISTS user_notifications (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    notifier_key TEXT NOT NULL DEFAULT 'webhooks',
    friendly_name TEXT NOT NULL,
    enabled BOOLEAN NOT NULL DEFAULT TRUE,
    user_id UUID REFERENCES users(id) ON DELETE CASCADE,
    user_ids UUID[] NOT NULL DEFAULT '{}',
    device_ids TEXT[] NOT NULL DEFAULT '{}',
    library_ids UUID[] NOT NULL DEFAULT '{}',
    event_ids TEXT[] NOT NULL DEFAULT '{}',
    is_self_notification BOOLEAN NOT NULL DEFAULT FALSE,
    group_items BOOLEAN NOT NULL DEFAULT TRUE,
    options JSONB NOT NULL DEFAULT '{}'::jsonb,
    custom_headers JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CONSTRAINT chk_user_notifications_self_owner
        CHECK (NOT is_self_notification OR user_id IS NOT NULL)
);

CREATE INDEX IF NOT EXISTS idx_user_notifications_notifier_enabled
    ON user_notifications (notifier_key, enabled);
