-- 011_lite_projection_and_person_library_credits.sql
--
-- Structural database read-model improvements:
-- 1. Promote `media_versions.media_source_run_time_ticks` to a trigger-maintained
--    inline BIGINT column so lightweight list/search projections (`SELECT_COLS_LITE`)
--    and virtual-library runtime filters never have to de-TOAST `media_sources`.
-- 2. Maintain a single-table additive reference-count rollup `person_library_credits`
--    (`(library_id, identity_key, credit_count)`) directly from `person_credits`,
--    paired with a covering `people (identity_key) INCLUDE (name)` index.
--    Because counts are purely additive/subtractive on `person_credits` alone (no
--    denormalized `people.name` copy and no cross-table `NOT EXISTS` triggers),
--    concurrent inserts, renames, and deletes remain atomic under PostgreSQL MVCC
--    without advisory locks while eliminating cold 2M-row `person_credits` and
--    73 MB `people` heap scans on `/Persons` and `/Items?IncludeItemTypes=Person`.

-- ============================================================
-- 1. Inline trigger-maintained `media_source_run_time_ticks`
-- ============================================================

CREATE OR REPLACE FUNCTION public.linlang_extract_media_source_run_time_ticks(sources jsonb)
    RETURNS bigint
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    AS $$
    SELECT CASE
        WHEN jsonb_typeof(sources) <> 'array' OR jsonb_array_length(sources) = 0 THEN NULL
        WHEN pg_input_is_valid(NULLIF(BTRIM(sources->0->>'RunTimeTicks'), ''), 'bigint')
        THEN NULLIF(BTRIM(sources->0->>'RunTimeTicks'), '')::bigint
        WHEN jsonb_array_length(sources) = 1 THEN NULL
        ELSE (
            SELECT NULLIF(BTRIM(source.value->>'RunTimeTicks'), '')::bigint
            FROM jsonb_array_elements(sources) AS source(value)
            WHERE pg_input_is_valid(NULLIF(BTRIM(source.value->>'RunTimeTicks'), ''), 'bigint')
            LIMIT 1
        )
    END
$$;

ALTER TABLE public.media_versions
    ADD COLUMN IF NOT EXISTS media_source_run_time_ticks bigint;

CREATE OR REPLACE FUNCTION public.sync_media_version_source_runtime()
    RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    NEW.media_source_run_time_ticks :=
        public.linlang_extract_media_source_run_time_ticks(NEW.media_sources);
    RETURN NEW;
END;
$$;

DROP TRIGGER IF EXISTS media_versions_source_runtime_sync ON public.media_versions;
CREATE TRIGGER media_versions_source_runtime_sync
    BEFORE INSERT OR UPDATE OF media_sources ON public.media_versions
    FOR EACH ROW EXECUTE FUNCTION public.sync_media_version_source_runtime();

UPDATE public.media_versions
   SET media_source_run_time_ticks =
       public.linlang_extract_media_source_run_time_ticks(media_sources)
 WHERE jsonb_typeof(media_sources) = 'array'
   AND jsonb_array_length(media_sources) > 0
   AND media_source_run_time_ticks IS DISTINCT FROM
       public.linlang_extract_media_source_run_time_ticks(media_sources);

-- ============================================================
-- 2. Single-table reference-counted `person_library_credits`
-- ============================================================

CREATE TABLE IF NOT EXISTS public.person_library_credits (
    library_id bigint NOT NULL REFERENCES public.libraries(id) ON DELETE CASCADE,
    identity_key text NOT NULL,
    credit_count bigint NOT NULL CHECK (credit_count > 0),
    CONSTRAINT person_library_credits_pkey PRIMARY KEY (library_id, identity_key)
);

CREATE INDEX IF NOT EXISTS people_identity_name_cover_idx
    ON public.people USING btree (identity_key) INCLUDE (name)
    WHERE BTRIM(name) <> '';

INSERT INTO public.person_library_credits (library_id, identity_key, credit_count)
SELECT library_id, identity_key, COUNT(*)::bigint
  FROM public.person_credits
 GROUP BY library_id, identity_key
ON CONFLICT (library_id, identity_key) DO UPDATE
   SET credit_count = EXCLUDED.credit_count
 WHERE public.person_library_credits.credit_count IS DISTINCT FROM EXCLUDED.credit_count;

CREATE OR REPLACE FUNCTION public.sync_person_library_credits_on_insert()
    RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    INSERT INTO public.person_library_credits (library_id, identity_key, credit_count)
    SELECT library_id, identity_key, COUNT(*)::bigint
      FROM inserted_credits
     GROUP BY library_id, identity_key
     ORDER BY library_id ASC, identity_key COLLATE "C" ASC
    ON CONFLICT (library_id, identity_key)
    DO UPDATE SET credit_count = public.person_library_credits.credit_count + EXCLUDED.credit_count;
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION public.sync_person_library_credits_on_delete()
    RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    -- Acquire row locks in the same `(library_id, identity_key COLLATE "C")`
    -- total order used by inserts so concurrent multi-actor transactions never
    -- deadlock while PostgreSQL MVCC serializes per-row reference decrements.
    PERFORM 1
      FROM public.person_library_credits plc
     WHERE (plc.library_id, plc.identity_key) IN (
         SELECT DISTINCT library_id, identity_key FROM deleted_credits
     )
     ORDER BY plc.library_id ASC, plc.identity_key COLLATE "C" ASC
       FOR UPDATE;

    WITH deltas AS (
        SELECT library_id, identity_key, COUNT(*)::bigint AS removed_count
          FROM deleted_credits
         GROUP BY library_id, identity_key
    ),
    deleted_zero AS (
        DELETE FROM public.person_library_credits plc
         USING deltas d
         WHERE plc.library_id = d.library_id
           AND plc.identity_key = d.identity_key
           AND plc.credit_count <= d.removed_count
    )
    UPDATE public.person_library_credits plc
       SET credit_count = plc.credit_count - d.removed_count
      FROM deltas d
     WHERE plc.library_id = d.library_id
       AND plc.identity_key = d.identity_key
       AND plc.credit_count > d.removed_count;

    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION public.decrement_single_person_library_credit(
    target_library_id bigint,
    target_identity_key text
)
    RETURNS void
    LANGUAGE plpgsql
    AS $$
BEGIN
    DELETE FROM public.person_library_credits
     WHERE library_id = target_library_id
       AND identity_key = target_identity_key
       AND credit_count <= 1;

    IF NOT FOUND THEN
        UPDATE public.person_library_credits
           SET credit_count = credit_count - 1
         WHERE library_id = target_library_id
           AND identity_key = target_identity_key;
    END IF;
END;
$$;

CREATE OR REPLACE FUNCTION public.increment_single_person_library_credit(
    target_library_id bigint,
    target_identity_key text
)
    RETURNS void
    LANGUAGE plpgsql
    AS $$
BEGIN
    INSERT INTO public.person_library_credits (library_id, identity_key, credit_count)
    VALUES (target_library_id, target_identity_key, 1)
    ON CONFLICT (library_id, identity_key)
    DO UPDATE SET credit_count = public.person_library_credits.credit_count + 1;
END;
$$;

CREATE OR REPLACE FUNCTION public.sync_person_library_credits_on_update()
    RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF (OLD.library_id < NEW.library_id)
       OR (OLD.library_id = NEW.library_id
           AND (OLD.identity_key COLLATE "C") <= (NEW.identity_key COLLATE "C")) THEN
        PERFORM public.decrement_single_person_library_credit(OLD.library_id, OLD.identity_key);
        PERFORM public.increment_single_person_library_credit(NEW.library_id, NEW.identity_key);
    ELSE
        PERFORM public.increment_single_person_library_credit(NEW.library_id, NEW.identity_key);
        PERFORM public.decrement_single_person_library_credit(OLD.library_id, OLD.identity_key);
    END IF;
    RETURN NULL;
END;
$$;

DROP TRIGGER IF EXISTS person_credits_rollup_insert ON public.person_credits;
CREATE TRIGGER person_credits_rollup_insert
    AFTER INSERT ON public.person_credits
    REFERENCING NEW TABLE AS inserted_credits
    FOR EACH STATEMENT EXECUTE FUNCTION public.sync_person_library_credits_on_insert();

DROP TRIGGER IF EXISTS person_credits_rollup_delete ON public.person_credits;
CREATE TRIGGER person_credits_rollup_delete
    AFTER DELETE ON public.person_credits
    REFERENCING OLD TABLE AS deleted_credits
    FOR EACH STATEMENT EXECUTE FUNCTION public.sync_person_library_credits_on_delete();

DROP TRIGGER IF EXISTS person_credits_rollup_update ON public.person_credits;
CREATE TRIGGER person_credits_rollup_update
    AFTER UPDATE OF library_id, identity_key ON public.person_credits
    FOR EACH ROW
    WHEN (OLD.library_id IS DISTINCT FROM NEW.library_id
       OR OLD.identity_key IS DISTINCT FROM NEW.identity_key)
    EXECUTE FUNCTION public.sync_person_library_credits_on_update();

ANALYZE public.person_library_credits;
