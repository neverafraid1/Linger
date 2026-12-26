ALTER TABLE public.external_lists
    DROP CONSTRAINT IF EXISTS external_lists_provider_check;

ALTER TABLE public.external_lists
    ADD CONSTRAINT external_lists_provider_check
    CHECK (provider IN ('mdblist', 'tmdb_list', 'trakt_list'));

CREATE UNIQUE INDEX IF NOT EXISTS idx_external_lists_target_collection_unique
    ON public.external_lists (target_collection_id)
    WHERE target_collection_id IS NOT NULL;

ALTER TABLE public.collections
    DROP CONSTRAINT IF EXISTS collections_user_id_fkey;

ALTER TABLE public.collections
    ADD CONSTRAINT collections_user_id_fkey
    FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;
