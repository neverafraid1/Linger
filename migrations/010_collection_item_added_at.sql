ALTER TABLE collection_items
    ADD COLUMN added_at timestamptz NOT NULL DEFAULT now();
