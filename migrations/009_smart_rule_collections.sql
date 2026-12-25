CREATE TABLE IF NOT EXISTS public.smart_collections (
    collection_id BIGINT PRIMARY KEY REFERENCES public.collections(id) ON DELETE CASCADE,
    collection_type TEXT NOT NULL DEFAULT 'mixed' CHECK (collection_type IN ('movies', 'tvshows', 'mixed')),
    config JSONB NOT NULL DEFAULT '{}'::jsonb,
    matched_count INTEGER NOT NULL DEFAULT 0,
    last_synced_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_smart_collections_created_at
    ON public.smart_collections (created_at ASC, collection_id ASC);
