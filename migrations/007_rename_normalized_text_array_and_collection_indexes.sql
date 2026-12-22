-- Complete the function rename from `linger_normalized_text_array` to
-- `linlang_normalized_text_array` (in-place by OID so the dependent GIN index
-- `media_entities_normalized_tags_idx` stays valid with zero rebuild) and align
-- partial TMDB collection index predicates with `->>` equality queries.

DO $$
BEGIN
    IF EXISTS (
        SELECT 1
        FROM pg_proc p
        JOIN pg_namespace n ON n.oid = p.pronamespace
        WHERE n.nspname = 'public'
          AND p.proname = 'linger_normalized_text_array'
    ) AND NOT EXISTS (
        SELECT 1
        FROM pg_proc p
        JOIN pg_namespace n ON n.oid = p.pronamespace
        WHERE n.nspname = 'public'
          AND p.proname = 'linlang_normalized_text_array'
    ) THEN
        ALTER FUNCTION public.linger_normalized_text_array(jsonb)
            RENAME TO linlang_normalized_text_array;
    END IF;
END $$;

DROP INDEX IF EXISTS public.media_entities_tmdb_collection_idx;
CREATE INDEX media_entities_tmdb_collection_idx
    ON public.media_entities (library_id, (extra_data ->> 'TmdbCollectionId'))
    WHERE (type = 'Movie'::text AND (extra_data ->> 'TmdbCollectionId') IS NOT NULL);

DROP INDEX IF EXISTS public.collections_tmdb_id_idx;
CREATE INDEX collections_tmdb_id_idx
    ON public.collections ((provider_ids ->> 'Tmdb'))
    WHERE ((provider_ids ->> 'Tmdb') IS NOT NULL);
