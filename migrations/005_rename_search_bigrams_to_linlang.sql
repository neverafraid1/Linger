-- Rename search bigram helper function and legacy Linger setting/option keys to Linlang.
-- PostgreSQL references functions inside index expressions by OID, so renaming
-- keeps all existing GIN indexes intact without rebuilding them.
DO $$
BEGIN
    IF EXISTS (
        SELECT 1
        FROM pg_proc p
        JOIN pg_namespace n ON n.oid = p.pronamespace
        WHERE n.nspname = 'public'
          AND p.proname = 'linger_search_bigrams'
    ) AND NOT EXISTS (
        SELECT 1
        FROM pg_proc p
        JOIN pg_namespace n ON n.oid = p.pronamespace
        WHERE n.nspname = 'public'
          AND p.proname = 'linlang_search_bigrams'
    ) THEN
        ALTER FUNCTION public.linger_search_bigrams(text) RENAME TO linlang_search_bigrams;
    END IF;
END $$;

-- Migrate persisted server setting key if present.
INSERT INTO public.server_settings (key, value)
SELECT 'linlang_enhancements_v1', value
FROM public.server_settings
WHERE key = 'linger_enhancements_v1'
ON CONFLICT (key) DO NOTHING;

DELETE FROM public.server_settings WHERE key = 'linger_enhancements_v1';

UPDATE public.server_settings
SET value = 'Linlang'
WHERE key = 'server_name' AND value = 'Linger';

-- Migrate legacy Linger* JSONB keys in libraries.options -> Linlang*.
UPDATE public.libraries
SET options = (
    SELECT jsonb_object_agg(
        CASE
            WHEN entry.key LIKE 'Linger%' THEN 'Linlang' || substr(entry.key, 7)
            ELSE entry.key
        END,
        entry.value
    )
    FROM jsonb_each(options) AS entry(key, value)
)
WHERE jsonb_typeof(options) = 'object'
  AND EXISTS (
      SELECT 1 FROM jsonb_object_keys(options) AS k WHERE k LIKE 'Linger%'
  );

-- Migrate legacy Linger* JSONB keys in users.configuration -> Linlang*.
UPDATE public.users
SET configuration = (
    SELECT jsonb_object_agg(
        CASE
            WHEN entry.key LIKE 'Linger%' THEN 'Linlang' || substr(entry.key, 7)
            ELSE entry.key
        END,
        entry.value
    )
    FROM jsonb_each(configuration) AS entry(key, value)
)
WHERE jsonb_typeof(configuration) = 'object'
  AND EXISTS (
      SELECT 1 FROM jsonb_object_keys(configuration) AS k WHERE k LIKE 'Linger%'
  );
