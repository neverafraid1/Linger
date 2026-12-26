-- 012_catalog_sort_indexes_and_person_set_counts.sql
--
-- Unified database access pipeline improvements:
-- 1. Align all `date_created` B-tree indexes with the schema's `NOT NULL`
--    invariant (`date_created DESC, id DESC`, enabling both forward `DESC`
--    and backward `ASC` scans without `NULLS FIRST/LAST` pathkey mismatches),
--    and upgrade all three per-library browse indexes (`created`, `sort_name`,
--    `premiere`) into covering partial indexes (`INCLUDE (primary_version_id)
--    WHERE primary_version_id IS NOT NULL`) so deep pagination (`OFFSET 1000`)
--    executes as a zero-heap-fetch `Index Only Scan` with no in-memory `Sort`.
-- 2. Add multivariate correlation statistics on `media_entities (library_id, type)`
--    so single-type libraries (e.g. a 5,000-movie library inside a 155,000-row
--    table dominated by episodes) are no longer underestimated by 20x.
-- 3. Add a compact library-set person count projection `person_library_set_counts`
--    (~300 rows = 2 pages for 210k+ actors) paired with a lock-free per-xid
--    `person_count_dirty` table (`pg_current_xact_id()`) so cold `/Persons` and
--    `/Items?IncludeItemTypes=Person` totals execute in sub-millisecond time
--    with zero cross-transaction lock contention or deadlocks, while dirty
--    writes fall back transparently to the exact `person_library_credits` rollup.

-- ============================================================
-- 1. Unified covering B-tree sort indexes & correlation stats
-- ============================================================

DROP INDEX IF EXISTS public.media_entities_catalog_created_idx;
CREATE INDEX media_entities_catalog_created_idx
    ON public.media_entities
    USING btree (date_created DESC, id DESC)
    INCLUDE (primary_version_id, library_id)
    WHERE ((type = ANY (ARRAY['Movie'::text, 'Series'::text])) AND (primary_version_id IS NOT NULL));

DROP INDEX IF EXISTS public.media_entities_catalog_type_created_idx;
CREATE INDEX media_entities_catalog_type_created_idx
    ON public.media_entities
    USING btree (type, date_created DESC, id DESC)
    INCLUDE (primary_version_id, library_id)
    WHERE ((type = ANY (ARRAY['Movie'::text, 'Series'::text])) AND (primary_version_id IS NOT NULL));

DROP INDEX IF EXISTS public.media_entities_library_type_created_idx;
CREATE INDEX media_entities_library_type_created_idx
    ON public.media_entities
    USING btree (library_id, type, date_created DESC, id DESC)
    INCLUDE (primary_version_id)
    WHERE (primary_version_id IS NOT NULL);

DROP INDEX IF EXISTS public.media_entities_library_type_sort_name_idx;
CREATE INDEX media_entities_library_type_sort_name_idx
    ON public.media_entities
    USING btree (library_id, type, sort_name ASC, id ASC)
    INCLUDE (primary_version_id)
    WHERE (primary_version_id IS NOT NULL);

DROP INDEX IF EXISTS public.media_entities_library_type_premiere_idx;
CREATE INDEX media_entities_library_type_premiere_idx
    ON public.media_entities
    USING btree (library_id, type, premiere_date DESC NULLS LAST, id DESC)
    INCLUDE (primary_version_id)
    WHERE (primary_version_id IS NOT NULL);

CREATE STATISTICS IF NOT EXISTS media_entities_library_type_stats (dependencies, ndistinct, mcv)
    ON library_id, type FROM public.media_entities;

-- Column-scoped ANALYZE populates the new multivariate statistics in <0.5s
-- without re-evaluating heavy search/tag GIN expression indexes.
ANALYZE public.media_entities (library_id, type, date_created, sort_name, premiere_date, primary_version_id);

-- ============================================================
-- 2. Compact library-set person count buckets + lock-free xid8 dirty log
-- ============================================================

CREATE TABLE IF NOT EXISTS public.person_library_set_counts (
    library_ids bigint[] NOT NULL,
    identity_count bigint NOT NULL DEFAULT 0,
    name_count bigint NOT NULL DEFAULT 0,
    CONSTRAINT person_library_set_counts_pkey PRIMARY KEY (library_ids)
);

CREATE TABLE IF NOT EXISTS public.person_count_dirty (
    xid xid8 NOT NULL,
    CONSTRAINT person_count_dirty_pkey PRIMARY KEY (xid)
);

CREATE OR REPLACE FUNCTION public.mark_person_counts_dirty()
    RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    -- Keyed by `pg_current_xact_id()` (`xid8`): every transaction touches only
    -- its own unique xid row (`ON CONFLICT DO NOTHING`), guaranteeing zero
    -- cross-transaction lock contention and zero deadlock cycles while tying
    -- dirty-marker visibility atomically to the writer's MVCC commit.
    INSERT INTO public.person_count_dirty (xid)
    VALUES (pg_current_xact_id())
    ON CONFLICT (xid) DO NOTHING;
    RETURN NULL;
END;
$$;

DROP TRIGGER IF EXISTS person_library_credits_mark_dirty ON public.person_library_credits;
CREATE TRIGGER person_library_credits_mark_dirty
    AFTER INSERT OR UPDATE OR DELETE ON public.person_library_credits
    FOR EACH STATEMENT EXECUTE FUNCTION public.mark_person_counts_dirty();

DROP TRIGGER IF EXISTS people_mark_dirty_insert_delete ON public.people;
CREATE TRIGGER people_mark_dirty_insert_delete
    AFTER INSERT OR DELETE ON public.people
    FOR EACH STATEMENT EXECUTE FUNCTION public.mark_person_counts_dirty();

DROP TRIGGER IF EXISTS people_mark_dirty_name_update ON public.people;
CREATE TRIGGER people_mark_dirty_name_update
    AFTER UPDATE OF name ON public.people
    FOR EACH ROW
    WHEN (LOWER(BTRIM(OLD.name)) IS DISTINCT FROM LOWER(BTRIM(NEW.name)))
    EXECUTE FUNCTION public.mark_person_counts_dirty();

CREATE OR REPLACE FUNCTION public.refresh_person_library_set_counts()
    RETURNS void
    LANGUAGE plpgsql
    AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(hashtextextended('person-library-set-counts', 0));

    IF NOT EXISTS (SELECT 1 FROM public.person_count_dirty LIMIT 1) THEN
        RETURN;
    END IF;

    -- Delete all currently-committed dirty xid markers BEFORE taking the fresh
    -- READ COMMITTED statement snapshot for the rebuild below. Any concurrent
    -- uncommitted writer's xid row is invisible to this DELETE, never blocks,
    -- and remains in `person_count_dirty` once that writer commits.
    DELETE FROM public.person_count_dirty;

    DELETE FROM public.person_library_set_counts;

    INSERT INTO public.person_library_set_counts (library_ids, identity_count, name_count)
    WITH visible_identities AS (
        SELECT p.identity_key,
               LOWER(BTRIM(p.name)) COLLATE "C" AS name_key,
               ARRAY_AGG(plc.library_id ORDER BY plc.library_id) AS lib_set
          FROM public.person_library_credits plc
          JOIN public.people p ON p.identity_key = plc.identity_key
         GROUP BY p.identity_key, LOWER(BTRIM(p.name)) COLLATE "C"
    ),
    identity_buckets AS (
        SELECT lib_set, COUNT(*)::bigint AS identity_count
          FROM visible_identities
         GROUP BY lib_set
    ),
    per_name AS (
        SELECT vi.name_key,
               ARRAY_AGG(DISTINCT lib_id ORDER BY lib_id) AS lib_set
          FROM visible_identities vi
          CROSS JOIN LATERAL UNNEST(vi.lib_set) AS lib_id
         WHERE vi.name_key <> ''
         GROUP BY vi.name_key
    ),
    name_buckets AS (
        SELECT lib_set, COUNT(*)::bigint AS name_count
          FROM per_name
         GROUP BY lib_set
    )
    SELECT COALESCE(ib.lib_set, nb.lib_set) AS library_ids,
           COALESCE(ib.identity_count, 0) AS identity_count,
           COALESCE(nb.name_count, 0) AS name_count
      FROM identity_buckets ib
      FULL OUTER JOIN name_buckets nb ON nb.lib_set = ib.lib_set;

    ANALYZE public.person_library_set_counts;
END;
$$;

CREATE OR REPLACE FUNCTION public.refresh_library_item_counts(target_library_id bigint)
    RETURNS void
    LANGUAGE plpgsql
    AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(
        hashtextextended('library-item-counts:' || target_library_id::text, 0)
    );

    DELETE FROM public.library_item_counts WHERE library_id = target_library_id;

    INSERT INTO public.library_item_counts (library_id, item_type, item_count, refreshed_at)
    SELECT
        entity.library_id,
        entity.type,
        COUNT(DISTINCT CASE
            WHEN entity.type IN ('Movie', 'Episode') THEN entity.id
            ELSE version.id
        END),
        NOW()
    FROM public.media_entities AS entity
    JOIN public.media_versions AS version ON version.entity_id = entity.id
    WHERE entity.library_id = target_library_id
      AND (entity.is_folder = FALSE
           OR entity.type IN ('Series', 'BoxSet', 'MusicAlbum', 'MusicArtist'))
    GROUP BY entity.library_id, entity.type;

    PERFORM public.refresh_person_library_set_counts();
END;
$$;

-- Seed initial clean bucket state during migration.
INSERT INTO public.person_count_dirty (xid) VALUES (pg_current_xact_id()) ON CONFLICT (xid) DO NOTHING;
SELECT public.refresh_person_library_set_counts();
