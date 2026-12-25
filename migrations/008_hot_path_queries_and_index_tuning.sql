-- PG18 hot-path query and index tuning:
-- 1. Upgrade `media_entities_series_idx` in-place to cover episode/season
--    ordering `(series_id, type, parent_index_number, index_number)` for
--    `/Shows/NextUp` and series episode browse without adding extra index names.
-- 2. Upgrade `people_name_ci_idx` in-place to include `identity_key` so
--    `WHERE lower(name) = lower($1) ORDER BY identity_key LIMIT 1` avoids sorts.
-- 3. Add partial `activity_log(item_id)` index for item-reference updates,
--    drop 100% redundant left-prefix / duplicate indexes on non-corpus tables,
--    and remove redundant leading boolean constant from `idx_sessions_active`.
--    NOTE: Keep `emby_public_media_id_seq` at `CACHE 1` so IDs stay globally
--    monotonic across pooled PostgreSQL connections (`collapse_media_versions`
--    relies on causal `MIN(version.id)` ordering).

DROP INDEX IF EXISTS public.media_entities_series_idx;
CREATE INDEX media_entities_series_idx
    ON public.media_entities (series_id, type, parent_index_number, index_number)
    WHERE (series_id IS NOT NULL);

DROP INDEX IF EXISTS public.people_name_ci_idx;
CREATE INDEX people_name_ci_idx
    ON public.people (lower(name), identity_key);

CREATE INDEX IF NOT EXISTS idx_activity_log_item_id
    ON public.activity_log (item_id)
    WHERE (item_id IS NOT NULL);

DROP INDEX IF EXISTS public.emby_import_job_libraries_job_id_idx;

DROP INDEX IF EXISTS public.idx_external_list_items_list_pos;

DROP INDEX IF EXISTS public.idx_sessions_active;
CREATE INDEX idx_sessions_active
    ON public.sessions (last_activity_date DESC)
    WHERE (is_active = true);
