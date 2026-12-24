ALTER TABLE media_entities
    ADD COLUMN scrape_status TEXT CHECK (scrape_status IN ('ok', 'no_match', 'failed')),
    ADD COLUMN scrape_error TEXT,
    ADD COLUMN scrape_attempted_at TIMESTAMPTZ,
    ADD COLUMN scrape_next_retry_at TIMESTAMPTZ;

CREATE INDEX IF NOT EXISTS media_entities_scrape_issues_idx
    ON media_entities (library_id, type, sort_name)
    WHERE scrape_status IN ('no_match', 'failed');

CREATE TABLE metadata_scrape_queue (
    item_id BIGINT PRIMARY KEY REFERENCES media_versions(id) ON DELETE CASCADE,
    library_id BIGINT NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
    item_type TEXT NOT NULL,
    name TEXT NOT NULL,
    production_year INT,
    media_path TEXT,
    nfo_path TEXT,
    image_paths JSONB NOT NULL DEFAULT '[]'::jsonb,
    force_title_search BOOLEAN NOT NULL DEFAULT FALSE,
    is_new BOOLEAN NOT NULL DEFAULT FALSE,
    attempts INT NOT NULL DEFAULT 0,
    next_retry_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    last_error TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS metadata_scrape_queue_due_idx
    ON metadata_scrape_queue (next_retry_at, library_id, item_id);
