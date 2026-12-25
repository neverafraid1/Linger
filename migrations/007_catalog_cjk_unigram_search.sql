-- Lightweight CJK single-character (unigram) partial GIN index for catalog
-- Movie/Series search. Bigram search (`linlang_search_bigrams`) requires >= 2
-- characters, so 1-char CJK queries such as `SearchTerm=猫` previously fell
-- back to full heap scans across all Movie/Series rows. Only distinct Han
-- ideographs are indexed (no Latin letters, digits, or punctuation) to keep
-- the index compact.

CREATE OR REPLACE FUNCTION public.linlang_search_cjk_unigrams(input text) RETURNS text[]
    LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
    AS $$
    SELECT ARRAY(
        SELECT DISTINCT ch
        FROM string_to_table(input, NULL) AS t(ch)
        WHERE ascii(ch) BETWEEN 19968 AND 40959      -- U+4E00..U+9FFF CJK Unified Ideographs
           OR ascii(ch) BETWEEN 13312 AND 19903      -- U+3400..U+4DBF CJK Unified Ideographs Extension A
           OR ascii(ch) BETWEEN 63744 AND 64255      -- U+F900..U+FAFF CJK Compatibility Ideographs
           OR ascii(ch) BETWEEN 131072 AND 173791    -- U+20000..U+2A6DF CJK Unified Ideographs Extension B
    )
$$;

CREATE INDEX IF NOT EXISTS media_entities_catalog_cjk_unigram_idx
    ON public.media_entities USING gin (public.linlang_search_cjk_unigrams(search_text))
    WHERE type IN ('Movie', 'Series')
      AND primary_version_id IS NOT NULL
      AND search_text <> '';

ANALYZE public.media_entities;
