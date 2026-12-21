-- Persist actor/person birth date and birthplace so Person detail pages
-- match Emby's PremiereDate, ProductionYear, and ProductionLocations fields.
ALTER TABLE public.people
    ADD COLUMN IF NOT EXISTS premiere_date TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS production_locations JSONB NOT NULL DEFAULT '[]'::jsonb;
