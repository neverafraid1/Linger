-- Stage 1 architectural consolidation:
-- 1. Promote high-frequency core fields out of untyped `extra_data` JSONB into
--    typed columns on `media_entities` and `media_versions`, and strip redundant
--    parent-artwork copies from `media_entities.extra_data`.
-- 2. Harden `linlang_normalized_text_array` against JSON scalar/null values.
-- 3. Switch `sync_media_entity_person_credits` to a diff-based sync to eliminate
--    double delete+insert write amplification on scrapes.
-- 4. Align hot B-tree / GIN indexes with actual query predicates and drop
--    strictly prefix-redundant indexes.

ALTER TABLE public.media_entities
    ADD COLUMN IF NOT EXISTS is_locked boolean NOT NULL DEFAULT false,
    ADD COLUMN IF NOT EXISTS tmdb_collection_id text,
    ADD COLUMN IF NOT EXISTS tmdb_collection_name text;

ALTER TABLE public.media_versions
    ADD COLUMN IF NOT EXISTS strm_target text,
    ADD COLUMN IF NOT EXISTS intro_start_ticks bigint,
    ADD COLUMN IF NOT EXISTS intro_end_ticks bigint,
    ADD COLUMN IF NOT EXISTS credits_start_ticks bigint;

UPDATE public.media_entities
SET is_locked = LOWER(COALESCE(extra_data ->> 'LockData', 'false')) = 'true',
    tmdb_collection_id = NULLIF(BTRIM(extra_data ->> 'TmdbCollectionId'), ''),
    tmdb_collection_name = NULLIF(BTRIM(extra_data ->> 'TmdbCollectionName'), ''),
    extra_data = (
        CASE
            WHEN jsonb_typeof(COALESCE(extra_data, '{}'::jsonb)) = 'object'
            THEN COALESCE(extra_data, '{}'::jsonb)
            ELSE '{}'::jsonb
        END
    ) - ARRAY[
        'LockData',
        'TmdbCollectionId',
        'TmdbCollectionName',
        'StrmTarget',
        'IntroStartTicks',
        'IntroEndTicks',
        'CreditsStartTicks',
        'SeriesPrimaryImageItemId',
        'SeriesPrimaryImageTag',
        'ParentPrimaryImageItemId',
        'ParentPrimaryImageTag',
        'ParentThumbItemId',
        'ParentThumbImageTag',
        'ParentLogoItemId',
        'ParentLogoImageTag',
        'ParentBackdropItemId',
        'ParentBackdropImageTags'
    ]::text[]
WHERE jsonb_typeof(COALESCE(extra_data, '{}'::jsonb)) = 'object'
  AND extra_data ?| ARRAY[
        'LockData',
        'TmdbCollectionId',
        'TmdbCollectionName',
        'StrmTarget',
        'IntroStartTicks',
        'IntroEndTicks',
        'CreditsStartTicks',
        'SeriesPrimaryImageItemId',
        'SeriesPrimaryImageTag',
        'ParentPrimaryImageItemId',
        'ParentPrimaryImageTag',
        'ParentThumbItemId',
        'ParentThumbImageTag',
        'ParentLogoItemId',
        'ParentLogoImageTag',
        'ParentBackdropItemId',
        'ParentBackdropImageTags'
    ]::text[];

UPDATE public.media_versions
SET strm_target = NULLIF(BTRIM(extra_data ->> 'StrmTarget'), ''),
    intro_start_ticks = CASE
        WHEN (extra_data ->> 'IntroStartTicks') ~ '^-?[0-9]+$'
        THEN (extra_data ->> 'IntroStartTicks')::bigint
        ELSE NULL
    END,
    intro_end_ticks = CASE
        WHEN (extra_data ->> 'IntroEndTicks') ~ '^-?[0-9]+$'
        THEN (extra_data ->> 'IntroEndTicks')::bigint
        ELSE NULL
    END,
    credits_start_ticks = CASE
        WHEN (extra_data ->> 'CreditsStartTicks') ~ '^-?[0-9]+$'
        THEN (extra_data ->> 'CreditsStartTicks')::bigint
        ELSE NULL
    END,
    extra_data = (
        CASE
            WHEN jsonb_typeof(COALESCE(extra_data, '{}'::jsonb)) = 'object'
            THEN COALESCE(extra_data, '{}'::jsonb)
            ELSE '{}'::jsonb
        END
    ) - ARRAY[
        'StrmTarget',
        'IntroStartTicks',
        'IntroEndTicks',
        'CreditsStartTicks'
    ]::text[]
WHERE jsonb_typeof(COALESCE(extra_data, '{}'::jsonb)) = 'object'
  AND extra_data ?| ARRAY[
        'StrmTarget',
        'IntroStartTicks',
        'IntroEndTicks',
        'CreditsStartTicks'
    ]::text[];

CREATE OR REPLACE FUNCTION public.linlang_normalized_text_array(value jsonb) RETURNS jsonb
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    AS $$
    SELECT COALESCE(
        (
            SELECT jsonb_agg(DISTINCT LOWER(BTRIM(element)))
            FROM jsonb_array_elements_text(
                CASE
                    WHEN jsonb_typeof(value) = 'array' THEN value
                    ELSE '[]'::jsonb
                END
            ) AS element
            WHERE BTRIM(element) <> ''
        ),
        '[]'::jsonb
    )
$$;

ALTER TABLE public.images
    ALTER COLUMN owner_type SET DEFAULT 'Entity'::text;

CREATE OR REPLACE FUNCTION public.sync_media_entity_person_credits() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    WITH desired AS (
        SELECT DISTINCT ON (identity_key, person_type, sort_order)
            NEW.id AS entity_id,
            NEW.library_id AS library_id,
            identity_key,
            name,
            role,
            person_type,
            sort_order
        FROM (
            SELECT
                BTRIM(person.value ->> 'Id') AS identity_key,
                BTRIM(person.value ->> 'Name') AS name,
                COALESCE(person.value ->> 'Role', '') AS role,
                COALESCE(person.value ->> 'Type', '') AS person_type,
                CASE
                    WHEN pg_input_is_valid(
                        NULLIF(BTRIM(person.value ->> 'SortOrder'), ''),
                        'integer'
                    ) THEN (person.value ->> 'SortOrder')::integer
                    ELSE (person.ordinality - 1)::integer
                END AS sort_order,
                person.ordinality
            FROM jsonb_array_elements(
                CASE
                    WHEN jsonb_typeof(NEW.people) = 'array' THEN NEW.people
                    ELSE '[]'::jsonb
                END
            ) WITH ORDINALITY AS person(value, ordinality)
            WHERE NULLIF(BTRIM(person.value ->> 'Id'), '') IS NOT NULL
              AND NULLIF(BTRIM(person.value ->> 'Name'), '') IS NOT NULL
        ) raw_people
        ORDER BY identity_key, person_type, sort_order, ordinality DESC
    ),
    removed AS (
        DELETE FROM public.person_credits existing
        WHERE existing.entity_id = NEW.id
          AND NOT EXISTS (
              SELECT 1 FROM desired d
              WHERE d.identity_key = existing.identity_key
                AND d.person_type = existing.person_type
                AND d.sort_order = existing.sort_order
          )
    )
    INSERT INTO public.person_credits (
        entity_id, library_id, identity_key, name, role, person_type, sort_order
    )
    SELECT entity_id, library_id, identity_key, name, role, person_type, sort_order
    FROM desired
    ON CONFLICT (entity_id, identity_key, person_type, sort_order)
    DO UPDATE SET
        library_id = EXCLUDED.library_id,
        name = EXCLUDED.name,
        role = EXCLUDED.role
    WHERE public.person_credits.library_id IS DISTINCT FROM EXCLUDED.library_id
       OR public.person_credits.name IS DISTINCT FROM EXCLUDED.name
       OR public.person_credits.role IS DISTINCT FROM EXCLUDED.role;
    RETURN NEW;
END;
$$;

-- Re-align hot query indexes with actual predicates and sort orders.
DROP INDEX IF EXISTS public.media_entities_tmdb_collection_idx;
CREATE INDEX media_entities_tmdb_collection_idx
    ON public.media_entities (library_id, tmdb_collection_id)
    WHERE (type = 'Movie'::text AND tmdb_collection_id IS NOT NULL);

DROP INDEX IF EXISTS public.media_entities_studios_idx;
CREATE INDEX media_entities_studios_idx
    ON public.media_entities USING gin (studios);

DROP INDEX IF EXISTS public.media_entities_library_type_premiere_idx;
CREATE INDEX media_entities_library_type_premiere_idx
    ON public.media_entities (library_id, type, premiere_date DESC NULLS LAST, id DESC)
    WHERE (primary_version_id IS NOT NULL);

DROP INDEX IF EXISTS public.media_entities_library_type_created_idx;
CREATE INDEX media_entities_library_type_created_idx
    ON public.media_entities (library_id, type, date_created DESC, id DESC);

DROP INDEX IF EXISTS public.media_entities_recent_episodes_idx;
CREATE INDEX media_entities_recent_episodes_idx
    ON public.media_entities (library_id, date_created DESC, primary_version_id DESC)
    WHERE (type = 'Episode'::text AND primary_version_id IS NOT NULL);

CREATE INDEX IF NOT EXISTS person_credits_name_ci_idx
    ON public.person_credits (lower(name), library_id, entity_id);

DROP INDEX IF EXISTS public.idx_user_item_data_played;
CREATE INDEX idx_user_item_data_played
    ON public.user_item_data (user_id, item_id)
    WHERE (played = true);

DROP INDEX IF EXISTS public.idx_user_item_data_favorite;
CREATE INDEX idx_user_item_data_favorite
    ON public.user_item_data (user_id, item_id)
    WHERE (is_favorite = true);

-- Drop strictly prefix-redundant indexes to reduce write amplification.
DROP INDEX IF EXISTS public.idx_user_item_data_user;
DROP INDEX IF EXISTS public.person_credits_entity_idx;
DROP INDEX IF EXISTS public.idx_images_owner;
DROP INDEX IF EXISTS public.media_entities_library_type_idx;
DROP INDEX IF EXISTS public.idx_activity_log_date;
DROP INDEX IF EXISTS public.media_entity_provider_ids_entity_idx;
