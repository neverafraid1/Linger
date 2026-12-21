-- Speed up Emby's DateLastContentAdded / TV Latest queries on large libraries
-- by allowing index-only MAX(date_created) lookups per series or season.
CREATE INDEX IF NOT EXISTS media_entities_episode_series_created_idx
    ON public.media_entities USING btree (series_id, date_created DESC)
    WHERE (type = 'Episode'::text AND series_id IS NOT NULL);

CREATE INDEX IF NOT EXISTS media_entities_episode_season_created_idx
    ON public.media_entities USING btree (season_id, date_created DESC)
    WHERE (type = 'Episode'::text AND season_id IS NOT NULL);
