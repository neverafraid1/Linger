-- Drop unused legacy schema artifacts verified to have zero readers or writers.
--
-- 1. `display_preferences` table: display preferences are stored inside
--    `users.configuration` JSONB; this standalone table is completely unused.
-- 2. `taxonomy_items.auto_primary_source_key`: never written non-NULL and never read.
-- 3. `collections.default_name` & `collections.default_is_locked`: never read after
--    removing unused `collections::reset_metadata_to_defaults`.

DROP TABLE IF EXISTS public.display_preferences;

ALTER TABLE public.taxonomy_items
    DROP COLUMN IF EXISTS auto_primary_source_key;

ALTER TABLE public.collections
    DROP COLUMN IF EXISTS default_name,
    DROP COLUMN IF EXISTS default_is_locked;
