-- High-impact indexes for 100k+ catalog pinyin sorting, automatic TMDB
-- movie collections, and episode catch-up refresh pagination.

-- Replace the plain pinyin_sort_name B-tree with an expression index matching
-- the exact fallback sort expression used in `items::sort` and `items::query`
-- so PostgreSQL can satisfy ORDER BY and A-Z range bounds directly from the index.
DROP INDEX IF EXISTS public.media_entities_pinyin_sort_idx;
CREATE INDEX media_entities_pinyin_sort_idx
    ON public.media_entities (
        library_id,
        type,
        (COALESCE(NULLIF(pinyin_sort_name, ''), LOWER(COALESCE(NULLIF(BTRIM(sort_name), ''), name))))
    )
    WHERE (primary_version_id IS NOT NULL);

-- Accelerate per-library movie lookup by TMDB collection ID during automatic
-- movie collection grouping.
CREATE INDEX IF NOT EXISTS media_entities_tmdb_collection_idx
    ON public.media_entities (library_id, (extra_data ->> 'TmdbCollectionId'))
    WHERE (type = 'Movie'::text AND extra_data ? 'TmdbCollectionId');

-- Accelerate TMDB collection deduplication lookup.
CREATE INDEX IF NOT EXISTS collections_tmdb_id_idx
    ON public.collections ((provider_ids ->> 'Tmdb'))
    WHERE (provider_ids ? 'Tmdb');

-- Accelerate recent episode catch-up keyset pagination per TV library.
CREATE INDEX IF NOT EXISTS media_entities_recent_episodes_idx
    ON public.media_entities (library_id, date_created DESC, primary_version_id)
    WHERE (type = 'Episode'::text AND primary_version_id IS NOT NULL);
