-- Chinese pinyin + simplified/traditional search tokens and A-Z pinyin sort keys.

ALTER TABLE public.media_entities
    ADD COLUMN IF NOT EXISTS search_text text NOT NULL DEFAULT '',
    ADD COLUMN IF NOT EXISTS pinyin_sort_name text NOT NULL DEFAULT '';

ALTER TABLE public.people
    ADD COLUMN IF NOT EXISTS search_text text NOT NULL DEFAULT '';

ALTER TABLE public.collections
    ADD COLUMN IF NOT EXISTS search_text text NOT NULL DEFAULT '',
    ADD COLUMN IF NOT EXISTS pinyin_sort_name text NOT NULL DEFAULT '';

CREATE INDEX IF NOT EXISTS media_entities_catalog_chinese_search_bigram_idx
    ON public.media_entities
    USING gin (public.linger_search_bigrams(search_text))
    WHERE (
        type = ANY (ARRAY['Movie'::text, 'Series'::text])
        AND primary_version_id IS NOT NULL
        AND search_text <> ''
    );

CREATE INDEX IF NOT EXISTS media_entities_chinese_search_bigram_idx
    ON public.media_entities
    USING gin (public.linger_search_bigrams(search_text))
    WHERE (search_text <> '');

CREATE INDEX IF NOT EXISTS media_entities_pinyin_sort_idx
    ON public.media_entities (library_id, type, pinyin_sort_name)
    WHERE (primary_version_id IS NOT NULL);

CREATE INDEX IF NOT EXISTS people_chinese_search_bigram_idx
    ON public.people
    USING gin (public.linger_search_bigrams(search_text))
    WHERE (search_text <> '');

CREATE INDEX IF NOT EXISTS collections_chinese_search_bigram_idx
    ON public.collections
    USING gin (public.linger_search_bigrams(search_text))
    WHERE (search_text <> '');
