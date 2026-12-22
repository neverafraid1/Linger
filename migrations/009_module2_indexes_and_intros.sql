-- Module 2 database & multi-version consolidation:
-- 1. Replace single-column `media_versions_library_idx` with composite `(library_id, id)`
--    so keyset scan reconciliation (`list_library_physical_paths_after`) stays O(N) instead
--    of re-scanning/sorting the entire library per page.
-- 2. Drop the dead `media_versions_strm_target_recent_idx` (whose predicate referenced
--    `extra_data ? 'StrmTarget'` stripped by migration 008).
-- 3. Backfill any `media_versions` skip-marker typed columns from `chapters` (e.g.
--    imported via `update_chapters`) and add a partial index for `list_episode_intros`.

DROP INDEX IF EXISTS public.media_versions_library_idx;
CREATE INDEX IF NOT EXISTS media_versions_library_id_idx
    ON public.media_versions (library_id, id);

DROP INDEX IF EXISTS public.media_versions_strm_target_recent_idx;

UPDATE public.media_versions v
SET intro_start_ticks = COALESCE(
        v.intro_start_ticks,
        (SELECT MIN((ch.value ->> 'StartPositionTicks')::bigint)
           FROM jsonb_array_elements(v.chapters) AS ch(value)
          WHERE LOWER(COALESCE(ch.value ->> 'MarkerType', '')) = 'introstart'
            AND NULLIF(BTRIM(ch.value ->> 'StartPositionTicks'), '') ~ '^[0-9]+$')
    ),
    intro_end_ticks = COALESCE(
        v.intro_end_ticks,
        (SELECT MIN((ch.value ->> 'StartPositionTicks')::bigint)
           FROM jsonb_array_elements(v.chapters) AS ch(value)
          WHERE LOWER(COALESCE(ch.value ->> 'MarkerType', '')) = 'introend'
            AND NULLIF(BTRIM(ch.value ->> 'StartPositionTicks'), '') ~ '^[0-9]+$')
    ),
    credits_start_ticks = COALESCE(
        v.credits_start_ticks,
        (SELECT MIN((ch.value ->> 'StartPositionTicks')::bigint)
           FROM jsonb_array_elements(v.chapters) AS ch(value)
          WHERE LOWER(COALESCE(ch.value ->> 'MarkerType', '')) = 'creditsstart'
            AND NULLIF(BTRIM(ch.value ->> 'StartPositionTicks'), '') ~ '^[0-9]+$')
    )
WHERE jsonb_typeof(v.chapters) = 'array'
  AND jsonb_array_length(v.chapters) > 0
  AND (
      v.intro_start_ticks IS NULL
      OR v.intro_end_ticks IS NULL
      OR v.credits_start_ticks IS NULL
  )
  AND EXISTS (
      SELECT 1
        FROM jsonb_array_elements(v.chapters) AS ch(value)
       WHERE LOWER(COALESCE(ch.value ->> 'MarkerType', ''))
             IN ('introstart', 'introend', 'creditsstart')
  );

CREATE INDEX IF NOT EXISTS media_versions_episode_intro_idx
    ON public.media_versions (entity_id, id)
    WHERE (entity_type = 'Episode'::text AND intro_end_ticks IS NOT NULL);
