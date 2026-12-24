-- Serialize winner selection before taking the snapshot used to rank siblings.
-- At READ COMMITTED a single UPDATE can wait on the parent while its subquery
-- continues to see the versions from before the wait.
CREATE OR REPLACE FUNCTION public.refresh_media_entity_primary_version(target_entity_id bigint)
RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    PERFORM 1 FROM public.media_entities WHERE id = target_entity_id FOR UPDATE;

    UPDATE public.media_entities
       SET primary_version_id = (
           SELECT v.id
             FROM public.media_versions v
            WHERE v.entity_id = target_entity_id
            ORDER BY (v.run_time_ticks IS NULL), v.id
            LIMIT 1
       )
     WHERE id = target_entity_id;
END;
$$;

CREATE OR REPLACE FUNCTION public.sync_media_entity_primary_version()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        PERFORM public.refresh_media_entity_primary_version(OLD.entity_id);
        RETURN OLD;
    ELSIF TG_OP = 'UPDATE' AND OLD.entity_id IS DISTINCT FROM NEW.entity_id THEN
        PERFORM public.refresh_media_entity_primary_version(LEAST(OLD.entity_id, NEW.entity_id));
        PERFORM public.refresh_media_entity_primary_version(GREATEST(OLD.entity_id, NEW.entity_id));
    ELSE
        PERFORM public.refresh_media_entity_primary_version(NEW.entity_id);
    END IF;
    RETURN NEW;
END;
$$;

-- PostgreSQL fires AFTER ROW triggers in name order. Take ordered parent
-- locks before the immediate RI_ConstraintTrigger checks take KEY SHARE
-- on just the destination of a move.
ALTER TRIGGER media_versions_sync_primary_version_trigger ON public.media_versions
    RENAME TO "00_media_versions_sync_primary_version_trigger";

ALTER TABLE public.media_versions
    ADD CONSTRAINT media_versions_entity_id_id_key UNIQUE (entity_id, id);

-- Repair stale winners left by the old trigger, including empty entities.
WITH winners AS (
    SELECT DISTINCT ON (entity_id) entity_id, id
      FROM public.media_versions
     ORDER BY entity_id, (run_time_ticks IS NULL), id
)
UPDATE public.media_entities AS target
   SET primary_version_id = winners.id
  FROM public.media_entities AS entity
  LEFT JOIN winners ON winners.entity_id = entity.id
 WHERE target.id = entity.id
   AND target.primary_version_id IS DISTINCT FROM winners.id;

-- NO ACTION allows the trigger to promote a sibling or clear the last
-- version before commit. MATCH SIMPLE accepts a NULL primary, and deleting
-- the entity still cascades to its versions through the existing FKs.
ALTER TABLE public.media_entities
    ADD CONSTRAINT media_entities_primary_version_owner_fkey
    FOREIGN KEY (id, primary_version_id)
    REFERENCES public.media_versions (entity_id, id)
    DEFERRABLE INITIALLY DEFERRED;
