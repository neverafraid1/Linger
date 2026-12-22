-- Linlang PostgreSQL baseline schema.
-- Compatible with PostgreSQL 16+ (tested on PostgreSQL 18).

--
--

--
-- Name: default_media_entity_user_data_key(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.default_media_entity_user_data_key() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF NEW.user_data_key IS NULL OR BTRIM(NEW.user_data_key) = '' THEN
        NEW.user_data_key := 'entity:' || NEW.id::text;
    END IF;
    RETURN NEW;
END;
$$;

--
-- Name: linlang_normalized_text_array(jsonb); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.linlang_normalized_text_array(value jsonb) RETURNS jsonb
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

--
-- Name: linlang_search_bigrams(text); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.linlang_search_bigrams(input text) RETURNS text[]
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    AS $$
    SELECT ARRAY(
        SELECT DISTINCT SUBSTRING(LOWER(input) FROM position FOR 2)
        FROM generate_series(1, GREATEST(char_length(input) - 1, 0)) AS position
    )
$$;

--
-- Name: propagate_media_entity_type_to_versions(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.propagate_media_entity_type_to_versions() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    UPDATE media_versions
       SET entity_type = NEW.type
     WHERE entity_id = NEW.id
       AND entity_type IS DISTINCT FROM NEW.type;
    RETURN NEW;
END;
$$;

--
-- Name: refresh_library_item_counts(uuid); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.refresh_library_item_counts(target_library_id uuid) RETURNS void
    LANGUAGE plpgsql
    AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(
        hashtextextended('library-item-counts:' || target_library_id::text, 0)
    );

    DELETE FROM library_item_counts WHERE library_id = target_library_id;

    INSERT INTO library_item_counts (library_id, item_type, item_count, refreshed_at)
    SELECT
        entity.library_id,
        entity.type,
        COUNT(DISTINCT CASE
            WHEN entity.type IN ('Movie', 'Episode') THEN entity.id
            ELSE version.id
        END),
        NOW()
    FROM media_entities AS entity
    JOIN media_versions AS version ON version.entity_id = entity.id
    WHERE entity.library_id = target_library_id
      AND (entity.is_folder = FALSE
           OR entity.type IN ('Series', 'BoxSet', 'MusicAlbum', 'MusicArtist'))
    GROUP BY entity.library_id, entity.type;
END;
$$;

--
-- Name: refresh_media_entity_primary_version(uuid); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.refresh_media_entity_primary_version(target_entity_id uuid) RETURNS void
    LANGUAGE plpgsql
    AS $$
BEGIN
    UPDATE media_entities e
       SET primary_version_id = (
           SELECT v.id
             FROM media_versions v
            WHERE v.entity_id = target_entity_id
            ORDER BY CASE WHEN v.run_time_ticks IS NULL THEN 1 ELSE 0 END,
                     v.public_id ASC
            LIMIT 1
       )
     WHERE e.id = target_entity_id;
END;
$$;

--
-- Name: sync_media_entity_person_credits(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.sync_media_entity_person_credits() RETURNS trigger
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

--
-- Name: sync_media_entity_primary_version(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.sync_media_entity_primary_version() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        -- Fast path for single-version inserts (common bulk scan/seed case).
        UPDATE media_entities
           SET primary_version_id = NEW.id
         WHERE id = NEW.entity_id
           AND primary_version_id IS NULL;
        IF NOT FOUND THEN
            PERFORM refresh_media_entity_primary_version(NEW.entity_id);
        END IF;
        RETURN NEW;
    ELSIF TG_OP = 'UPDATE' THEN
        IF OLD.entity_id IS DISTINCT FROM NEW.entity_id THEN
            PERFORM refresh_media_entity_primary_version(OLD.entity_id);
        END IF;
        PERFORM refresh_media_entity_primary_version(NEW.entity_id);
        RETURN NEW;
    ELSIF TG_OP = 'DELETE' THEN
        PERFORM refresh_media_entity_primary_version(OLD.entity_id);
        RETURN OLD;
    END IF;
    RETURN NULL;
END;
$$;

--
-- Name: sync_media_version_entity_type(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.sync_media_version_entity_type() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
    resolved_type text;
BEGIN
    SELECT e.type INTO resolved_type
      FROM media_entities e
     WHERE e.id = NEW.entity_id;
    IF FOUND THEN
        NEW.entity_type := resolved_type;
    END IF;
    RETURN NEW;
END;
$$;

--
-- Name: activity_log; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.activity_log (
    id bigint NOT NULL,
    name text NOT NULL,
    type text NOT NULL,
    user_id uuid,
    item_id uuid,
    date timestamp with time zone DEFAULT now() NOT NULL,
    severity text DEFAULT 'Info'::text NOT NULL,
    short_overview text,
    overview text,
    activity_user_id bigint
);

--
-- Name: activity_log_id_seq; Type: SEQUENCE; Schema: public; Owner: -
--

CREATE SEQUENCE public.activity_log_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

--
-- Name: activity_log_id_seq; Type: SEQUENCE OWNED BY; Schema: public; Owner: -
--

ALTER SEQUENCE public.activity_log_id_seq OWNED BY public.activity_log.id;

--
-- Name: activity_log_user_id_seq; Type: SEQUENCE; Schema: public; Owner: -
--

CREATE SEQUENCE public.activity_log_user_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

--
-- Name: activity_log_user_ids; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.activity_log_user_ids (
    user_id uuid NOT NULL,
    activity_user_id bigint DEFAULT nextval('public.activity_log_user_id_seq'::regclass) NOT NULL
);

--
-- Name: api_keys; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.api_keys (
    key text NOT NULL,
    name text NOT NULL,
    user_id uuid,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    last_used_at timestamp with time zone,
    id bigint NOT NULL,
    app_version text DEFAULT '4.9.5.0'::text NOT NULL,
    reported_device_id text,
    device_id bigint,
    device_name text,
    ip_address text DEFAULT ''::text NOT NULL
);

--
-- Name: api_keys_id_seq; Type: SEQUENCE; Schema: public; Owner: -
--

CREATE SEQUENCE public.api_keys_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

--
-- Name: api_keys_id_seq; Type: SEQUENCE OWNED BY; Schema: public; Owner: -
--

ALTER SEQUENCE public.api_keys_id_seq OWNED BY public.api_keys.id;

--
-- Name: collection_items; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.collection_items (
    collection_id uuid NOT NULL,
    data_key text NOT NULL,
    sort_order integer DEFAULT 0 NOT NULL,
    added_at timestamp with time zone DEFAULT now() NOT NULL
);

--
-- Name: emby_public_media_id_seq; Type: SEQUENCE; Schema: public; Owner: -
--

CREATE SEQUENCE public.emby_public_media_id_seq
    START WITH 10
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

--
-- Name: collections; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.collections (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    name text NOT NULL,
    user_id uuid,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    overview text,
    provider_ids jsonb DEFAULT '{}'::jsonb NOT NULL,
    is_locked boolean DEFAULT false NOT NULL,
    date_modified timestamp with time zone DEFAULT now() NOT NULL,
    default_name text NOT NULL,
    default_is_locked boolean NOT NULL,
    public_id bigint DEFAULT nextval('public.emby_public_media_id_seq'::regclass) NOT NULL,
    source_server_id text,
    source_item_id text,
    search_text text DEFAULT ''::text NOT NULL,
    pinyin_sort_name text DEFAULT ''::text NOT NULL
);

--
-- Name: devices_internal_id_seq; Type: SEQUENCE; Schema: public; Owner: -
--

CREATE SEQUENCE public.devices_internal_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

--
-- Name: devices; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.devices (
    id text NOT NULL,
    name text,
    custom_name text,
    app_name text,
    app_version text,
    last_user_id uuid,
    last_user_name text,
    date_last_activity timestamp with time zone,
    is_disabled boolean DEFAULT false NOT NULL,
    options jsonb DEFAULT '{}'::jsonb NOT NULL,
    internal_id bigint DEFAULT nextval('public.devices_internal_id_seq'::regclass) NOT NULL
);

--
-- Name: display_preferences; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.display_preferences (
    id text NOT NULL,
    user_id uuid NOT NULL,
    client text DEFAULT 'emby'::text NOT NULL,
    preferences jsonb DEFAULT '{}'::jsonb NOT NULL
);

--
-- Name: emby_import_job_libraries; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.emby_import_job_libraries (
    job_id uuid NOT NULL,
    source_library_id text NOT NULL,
    name text NOT NULL,
    collection_type text NOT NULL,
    state text DEFAULT 'Pending'::text NOT NULL,
    error text
);

--
-- Name: emby_import_jobs; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.emby_import_jobs (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    scope text NOT NULL,
    source_url text NOT NULL,
    state text DEFAULT 'Queued'::text NOT NULL,
    phase text DEFAULT 'queued'::text NOT NULL,
    current_name text,
    current_type text,
    processed bigint DEFAULT 0 NOT NULL,
    total bigint DEFAULT 0 NOT NULL,
    imported bigint DEFAULT 0 NOT NULL,
    skipped bigint DEFAULT 0 NOT NULL,
    failed bigint DEFAULT 0 NOT NULL,
    message text DEFAULT ''::text NOT NULL,
    error text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    started_at timestamp with time zone,
    completed_at timestamp with time zone
);

--
-- Name: images; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.images (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    owner_id uuid CONSTRAINT images_item_id_not_null NOT NULL,
    image_type text NOT NULL,
    image_index integer DEFAULT 0 NOT NULL,
    path text NOT NULL,
    tag text NOT NULL,
    width integer,
    height integer,
    size bigint,
    format text,
    owner_type text DEFAULT 'Entity'::text NOT NULL,
    CONSTRAINT images_owner_type_check CHECK ((owner_type = ANY (ARRAY['Entity'::text, 'User'::text, 'Library'::text, 'Collection'::text, 'Genre'::text])))
)
WITH (autovacuum_vacuum_scale_factor='0.02', autovacuum_vacuum_threshold='100', autovacuum_analyze_scale_factor='0.01', autovacuum_analyze_threshold='100');

--
-- Name: libraries; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.libraries (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    name text NOT NULL,
    type text NOT NULL,
    paths jsonb DEFAULT '[]'::jsonb NOT NULL,
    options jsonb DEFAULT '{}'::jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    last_scan_at timestamp with time zone,
    public_id bigint DEFAULT nextval('public.emby_public_media_id_seq'::regclass) NOT NULL
);

--
-- Name: library_item_counts; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.library_item_counts (
    library_id uuid NOT NULL,
    item_type text NOT NULL,
    item_count bigint NOT NULL,
    refreshed_at timestamp with time zone DEFAULT now() NOT NULL
);

--
-- Name: media_entities; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.media_entities (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    guid text,
    etag text,
    library_id uuid NOT NULL,
    name text NOT NULL,
    original_title text,
    sort_name text,
    type text NOT NULL,
    parent_id uuid,
    series_id uuid,
    season_id uuid,
    index_number integer,
    parent_index_number integer,
    production_year integer,
    community_rating real,
    official_rating text,
    date_created timestamp with time zone DEFAULT now() NOT NULL,
    date_modified timestamp with time zone,
    premiere_date timestamp with time zone,
    end_date timestamp with time zone,
    is_folder boolean DEFAULT false NOT NULL,
    overview text,
    tagline text,
    provider_ids jsonb DEFAULT '{}'::jsonb NOT NULL,
    image_tags jsonb DEFAULT '{}'::jsonb NOT NULL,
    backdrop_image_tags jsonb DEFAULT '[]'::jsonb NOT NULL,
    people jsonb DEFAULT '[]'::jsonb NOT NULL,
    genres jsonb DEFAULT '[]'::jsonb NOT NULL,
    studios jsonb DEFAULT '[]'::jsonb NOT NULL,
    tags jsonb DEFAULT '[]'::jsonb NOT NULL,
    external_urls jsonb DEFAULT '[]'::jsonb NOT NULL,
    remote_trailers jsonb DEFAULT '[]'::jsonb NOT NULL,
    locked_fields jsonb DEFAULT '[]'::jsonb NOT NULL,
    extra_data jsonb DEFAULT '{}'::jsonb NOT NULL,
    primary_version_id uuid,
    search_text text DEFAULT ''::text NOT NULL,
    pinyin_sort_name text DEFAULT ''::text NOT NULL,
    is_locked boolean DEFAULT false NOT NULL,
    tmdb_collection_id text,
    tmdb_collection_name text,
    user_data_key text DEFAULT ''::text NOT NULL,
    CONSTRAINT media_entities_community_rating_bounds CHECK (((community_rating IS NULL) OR (((community_rating)::text <> 'NaN'::text) AND (community_rating >= (0)::double precision) AND (community_rating <= (10)::double precision))))
)
WITH (autovacuum_vacuum_scale_factor='0.02', autovacuum_vacuum_threshold='100', autovacuum_analyze_scale_factor='0.01', autovacuum_analyze_threshold='100');

--
-- Name: media_entity_provider_ids; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.media_entity_provider_ids (
    entity_id uuid NOT NULL,
    library_id uuid NOT NULL,
    media_type text NOT NULL,
    provider text NOT NULL,
    external_id text NOT NULL
)
WITH (autovacuum_vacuum_scale_factor='0.02', autovacuum_vacuum_threshold='100', autovacuum_analyze_scale_factor='0.01', autovacuum_analyze_threshold='100');

--
-- Name: media_presentations; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.media_presentations (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    entity_id uuid NOT NULL,
    library_id uuid NOT NULL,
    source_group text,
    date_created timestamp with time zone DEFAULT now() NOT NULL,
    date_modified timestamp with time zone
)
WITH (autovacuum_vacuum_scale_factor='0.02', autovacuum_vacuum_threshold='100', autovacuum_analyze_scale_factor='0.01', autovacuum_analyze_threshold='100');

--
-- Name: media_versions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.media_versions (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    public_id bigint DEFAULT nextval('public.emby_public_media_id_seq'::regclass) NOT NULL,
    entity_id uuid NOT NULL,
    library_id uuid NOT NULL,
    path text,
    is_synthetic boolean DEFAULT false NOT NULL,
    date_created timestamp with time zone DEFAULT now() NOT NULL,
    date_modified timestamp with time zone,
    run_time_ticks bigint,
    video_codec text,
    audio_codec text,
    width integer,
    height integer,
    average_frame_rate real,
    container text,
    size bigint,
    media_sources jsonb DEFAULT '[]'::jsonb NOT NULL,
    media_streams jsonb DEFAULT '[]'::jsonb NOT NULL,
    chapters jsonb DEFAULT '[]'::jsonb NOT NULL,
    extra_data jsonb DEFAULT '{}'::jsonb NOT NULL,
    source_group text,
    presentation_id uuid NOT NULL,
    entity_type text,
    strm_target text,
    intro_start_ticks bigint,
    intro_end_ticks bigint,
    credits_start_ticks bigint,
    CONSTRAINT media_versions_path_or_synthetic_check CHECK ((is_synthetic OR (path IS NOT NULL)))
)
WITH (autovacuum_vacuum_scale_factor='0.02', autovacuum_vacuum_threshold='100', autovacuum_analyze_scale_factor='0.01', autovacuum_analyze_threshold='100');

--
-- Name: people; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.people (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    identity_key text NOT NULL,
    name text NOT NULL,
    overview text,
    provider_ids jsonb DEFAULT '{}'::jsonb NOT NULL,
    external_urls jsonb DEFAULT '[]'::jsonb NOT NULL,
    image_url text,
    image_path text,
    primary_image_tag text,
    metadata_refreshed_at timestamp with time zone,
    metadata_refresh_attempted_at timestamp with time zone,
    date_created timestamp with time zone DEFAULT now() NOT NULL,
    date_modified timestamp with time zone DEFAULT now() NOT NULL,
    public_id bigint DEFAULT nextval('public.emby_public_media_id_seq'::regclass) NOT NULL,
    premiere_date timestamp with time zone,
    production_locations jsonb DEFAULT '[]'::jsonb NOT NULL,
    search_text text DEFAULT ''::text NOT NULL
)
WITH (autovacuum_vacuum_scale_factor='0.02', autovacuum_vacuum_threshold='100', autovacuum_analyze_scale_factor='0.01', autovacuum_analyze_threshold='100');

--
-- Name: person_credits; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.person_credits (
    entity_id uuid NOT NULL,
    library_id uuid NOT NULL,
    identity_key text NOT NULL,
    name text NOT NULL,
    role text DEFAULT ''::text NOT NULL,
    person_type text DEFAULT ''::text NOT NULL,
    sort_order integer DEFAULT 0 NOT NULL
)
WITH (autovacuum_vacuum_scale_factor='0.02', autovacuum_vacuum_threshold='100', autovacuum_analyze_scale_factor='0.01', autovacuum_analyze_threshold='100');

--
-- Name: playlist_items; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.playlist_items (
    playlist_id uuid NOT NULL,
    data_key text NOT NULL,
    sort_order integer DEFAULT 0 NOT NULL,
    entry_id bigint NOT NULL
);

--
-- Name: playlists; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.playlists (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    name text NOT NULL,
    user_id uuid NOT NULL,
    media_type text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    public_id bigint DEFAULT nextval('public.emby_public_media_id_seq'::regclass) NOT NULL
);

--
-- Name: remote_episode_catalog; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.remote_episode_catalog (
    series_id uuid NOT NULL,
    provider text NOT NULL,
    season_number integer NOT NULL,
    episode_number integer NOT NULL,
    name text,
    overview text,
    premiere_date timestamp with time zone,
    production_year integer,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);

--
-- Name: scheduled_tasks; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.scheduled_tasks (
    id text NOT NULL,
    name text NOT NULL,
    description text,
    category text,
    state text DEFAULT 'Idle'::text NOT NULL,
    current_progress real,
    last_execution_result jsonb,
    triggers jsonb DEFAULT '[]'::jsonb NOT NULL,
    key text DEFAULT ''::text NOT NULL,
    is_hidden boolean DEFAULT false NOT NULL,
    started_at timestamp with time zone,
    next_run_at timestamp with time zone
);

--
-- Name: server_settings; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.server_settings (
    key text NOT NULL,
    value text NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);

--
-- Name: session_access_tokens; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.session_access_tokens (
    token text NOT NULL,
    session_id text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);

--
-- Name: sessions; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.sessions (
    id text NOT NULL,
    user_id uuid,
    device_id text NOT NULL,
    device_name text,
    client_name text,
    client_version text,
    app_version text,
    remote_end_point text,
    last_activity_date timestamp with time zone DEFAULT now() NOT NULL,
    now_playing_item_id uuid,
    now_playing_position_ticks bigint,
    is_active boolean DEFAULT true NOT NULL,
    capabilities jsonb DEFAULT '{}'::jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);

--
-- Name: taxonomy_items; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.taxonomy_items (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    item_type text NOT NULL,
    name text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    date_modified timestamp with time zone DEFAULT now() NOT NULL,
    auto_primary_source_key text,
    CONSTRAINT taxonomy_items_item_type_check CHECK ((item_type = 'Genre'::text))
);

--
-- Name: user_collection_data; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.user_collection_data (
    user_id uuid NOT NULL,
    collection_id uuid NOT NULL,
    is_favorite boolean DEFAULT false NOT NULL
);

--
-- Name: user_item_data; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.user_item_data (
    user_id uuid NOT NULL,
    data_key text NOT NULL,
    playback_position_ticks bigint DEFAULT 0 NOT NULL,
    play_count integer DEFAULT 0 NOT NULL,
    is_favorite boolean DEFAULT false NOT NULL,
    played boolean DEFAULT false NOT NULL,
    last_played_date timestamp with time zone,
    rating real,
    hide_from_resume boolean DEFAULT false NOT NULL,
    playback_position_updated_at timestamp with time zone
)
WITH (autovacuum_vacuum_scale_factor='0.01', autovacuum_vacuum_threshold='500', autovacuum_analyze_scale_factor='0.005', autovacuum_analyze_threshold='500');

--
-- Name: user_person_data; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.user_person_data (
    user_id uuid NOT NULL,
    person_id uuid NOT NULL,
    is_favorite boolean DEFAULT false NOT NULL
);

--
-- Name: users; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.users (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    name text NOT NULL,
    password_hash text NOT NULL,
    policy jsonb DEFAULT '{}'::jsonb NOT NULL,
    configuration jsonb DEFAULT '{}'::jsonb NOT NULL,
    is_disabled boolean DEFAULT false NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    last_login_at timestamp with time zone,
    last_activity_at timestamp with time zone
);

--
-- Name: activity_log id; Type: DEFAULT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.activity_log ALTER COLUMN id SET DEFAULT nextval('public.activity_log_id_seq'::regclass);

--
-- Name: api_keys id; Type: DEFAULT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.api_keys ALTER COLUMN id SET DEFAULT nextval('public.api_keys_id_seq'::regclass);

--
-- Name: activity_log activity_log_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.activity_log
    ADD CONSTRAINT activity_log_pkey PRIMARY KEY (id);

--
-- Name: activity_log_user_ids activity_log_user_ids_activity_user_id_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.activity_log_user_ids
    ADD CONSTRAINT activity_log_user_ids_activity_user_id_key UNIQUE (activity_user_id);

--
-- Name: activity_log_user_ids activity_log_user_ids_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.activity_log_user_ids
    ADD CONSTRAINT activity_log_user_ids_pkey PRIMARY KEY (user_id);

--
-- Name: api_keys api_keys_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.api_keys
    ADD CONSTRAINT api_keys_pkey PRIMARY KEY (key);

--
-- Name: collection_items collection_items_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.collection_items
    ADD CONSTRAINT collection_items_pkey PRIMARY KEY (collection_id, data_key);

--
-- Name: collections collections_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.collections
    ADD CONSTRAINT collections_pkey PRIMARY KEY (id);

--
-- Name: devices devices_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.devices
    ADD CONSTRAINT devices_pkey PRIMARY KEY (id);

--
-- Name: display_preferences display_preferences_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.display_preferences
    ADD CONSTRAINT display_preferences_pkey PRIMARY KEY (id, user_id, client);

--
-- Name: emby_import_job_libraries emby_import_job_libraries_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.emby_import_job_libraries
    ADD CONSTRAINT emby_import_job_libraries_pkey PRIMARY KEY (job_id, source_library_id);

--
-- Name: emby_import_jobs emby_import_jobs_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.emby_import_jobs
    ADD CONSTRAINT emby_import_jobs_pkey PRIMARY KEY (id);

--
-- Name: images images_owner_type_id_index_unique; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.images
    ADD CONSTRAINT images_owner_type_id_index_unique UNIQUE (owner_type, owner_id, image_type, image_index);

--
-- Name: images images_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.images
    ADD CONSTRAINT images_pkey PRIMARY KEY (id);

--
-- Name: libraries libraries_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.libraries
    ADD CONSTRAINT libraries_pkey PRIMARY KEY (id);

--
-- Name: library_item_counts library_item_counts_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.library_item_counts
    ADD CONSTRAINT library_item_counts_pkey PRIMARY KEY (library_id, item_type);

--
-- Name: media_entities media_entities_guid_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.media_entities
    ADD CONSTRAINT media_entities_guid_key UNIQUE (guid);

--
-- Name: media_entities media_entities_id_library_unique; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.media_entities
    ADD CONSTRAINT media_entities_id_library_unique UNIQUE (id, library_id);

--
-- Name: media_entities media_entities_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.media_entities
    ADD CONSTRAINT media_entities_pkey PRIMARY KEY (id);

--
-- Name: media_entity_provider_ids media_entity_provider_ids_entity_provider_unique; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.media_entity_provider_ids
    ADD CONSTRAINT media_entity_provider_ids_entity_provider_unique UNIQUE (entity_id, provider);

--
-- Name: media_entity_provider_ids media_entity_provider_ids_identity_unique; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.media_entity_provider_ids
    ADD CONSTRAINT media_entity_provider_ids_identity_unique UNIQUE (library_id, media_type, provider, external_id);

--
-- Name: media_entity_provider_ids media_entity_provider_ids_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.media_entity_provider_ids
    ADD CONSTRAINT media_entity_provider_ids_pkey PRIMARY KEY (entity_id, provider, external_id);

--
-- Name: media_presentations media_presentations_id_entity_library_unique; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.media_presentations
    ADD CONSTRAINT media_presentations_id_entity_library_unique UNIQUE (id, entity_id, library_id);

--
-- Name: media_presentations media_presentations_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.media_presentations
    ADD CONSTRAINT media_presentations_pkey PRIMARY KEY (id);

--
-- Name: media_versions media_versions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.media_versions
    ADD CONSTRAINT media_versions_pkey PRIMARY KEY (id);

--
-- Name: media_versions media_versions_public_id_unique; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.media_versions
    ADD CONSTRAINT media_versions_public_id_unique UNIQUE (public_id);

--
-- Name: people people_identity_key_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.people
    ADD CONSTRAINT people_identity_key_key UNIQUE (identity_key);

--
-- Name: people people_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.people
    ADD CONSTRAINT people_pkey PRIMARY KEY (id);

--
-- Name: person_credits person_credits_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.person_credits
    ADD CONSTRAINT person_credits_pkey PRIMARY KEY (entity_id, identity_key, person_type, sort_order);

--
-- Name: playlist_items playlist_items_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.playlist_items
    ADD CONSTRAINT playlist_items_pkey PRIMARY KEY (playlist_id, entry_id);

--
-- Name: playlists playlists_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.playlists
    ADD CONSTRAINT playlists_pkey PRIMARY KEY (id);

--
-- Name: remote_episode_catalog remote_episode_catalog_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.remote_episode_catalog
    ADD CONSTRAINT remote_episode_catalog_pkey PRIMARY KEY (series_id, season_number, episode_number);

--
-- Name: scheduled_tasks scheduled_tasks_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.scheduled_tasks
    ADD CONSTRAINT scheduled_tasks_pkey PRIMARY KEY (id);

--
-- Name: server_settings server_settings_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.server_settings
    ADD CONSTRAINT server_settings_pkey PRIMARY KEY (key);

--
-- Name: session_access_tokens session_access_tokens_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.session_access_tokens
    ADD CONSTRAINT session_access_tokens_pkey PRIMARY KEY (token);

--
-- Name: sessions sessions_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.sessions
    ADD CONSTRAINT sessions_pkey PRIMARY KEY (id);

--
-- Name: taxonomy_items taxonomy_items_item_type_name_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.taxonomy_items
    ADD CONSTRAINT taxonomy_items_item_type_name_key UNIQUE (item_type, name);

--
-- Name: taxonomy_items taxonomy_items_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.taxonomy_items
    ADD CONSTRAINT taxonomy_items_pkey PRIMARY KEY (id);

--
-- Name: user_collection_data user_collection_data_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.user_collection_data
    ADD CONSTRAINT user_collection_data_pkey PRIMARY KEY (user_id, collection_id);

--
-- Name: user_item_data user_item_data_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.user_item_data
    ADD CONSTRAINT user_item_data_pkey PRIMARY KEY (user_id, data_key);

--
-- Name: user_person_data user_person_data_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.user_person_data
    ADD CONSTRAINT user_person_data_pkey PRIMARY KEY (user_id, person_id);

--
-- Name: users users_name_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.users
    ADD CONSTRAINT users_name_key UNIQUE (name);

--
-- Name: users users_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.users
    ADD CONSTRAINT users_pkey PRIMARY KEY (id);

--
-- Name: collections_chinese_search_bigram_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX collections_chinese_search_bigram_idx ON public.collections USING gin (public.linlang_search_bigrams(search_text)) WHERE (search_text <> ''::text);

--
-- Name: collections_public_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX collections_public_id_idx ON public.collections USING btree (public_id);

--
-- Name: collections_source_identity_unique; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX collections_source_identity_unique ON public.collections USING btree (source_server_id, source_item_id) WHERE ((source_server_id IS NOT NULL) AND (source_item_id IS NOT NULL));

--
-- Name: collections_tmdb_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX collections_tmdb_id_idx ON public.collections USING btree (((provider_ids ->> 'Tmdb'::text))) WHERE ((provider_ids ->> 'Tmdb'::text) IS NOT NULL);

--
-- Name: devices_internal_id_unique; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX devices_internal_id_unique ON public.devices USING btree (internal_id);

--
-- Name: emby_import_job_libraries_job_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX emby_import_job_libraries_job_id_idx ON public.emby_import_job_libraries USING btree (job_id);

--
-- Name: emby_import_jobs_created_at_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX emby_import_jobs_created_at_idx ON public.emby_import_jobs USING btree (created_at DESC);

--
-- Name: idx_activity_log_date_id; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_activity_log_date_id ON public.activity_log USING btree (date DESC, id DESC);

--
-- Name: idx_activity_log_legacy_user_id; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_activity_log_legacy_user_id ON public.activity_log USING btree (activity_user_id) WHERE (activity_user_id IS NOT NULL);

--
-- Name: idx_activity_log_type; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_activity_log_type ON public.activity_log USING btree (type);

--
-- Name: idx_activity_log_user; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_activity_log_user ON public.activity_log USING btree (user_id) WHERE (user_id IS NOT NULL);

--
-- Name: idx_api_keys_id; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX idx_api_keys_id ON public.api_keys USING btree (id);

--
-- Name: idx_collection_items_collection_sort; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_collection_items_collection_sort ON public.collection_items USING btree (collection_id, sort_order, added_at, data_key);

--
-- Name: idx_collection_items_data_key; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_collection_items_data_key ON public.collection_items USING btree (data_key);

--
-- Name: idx_collections_user; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_collections_user ON public.collections USING btree (user_id);

--
-- Name: idx_media_entities_user_data_key; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_media_entities_user_data_key ON public.media_entities USING btree (user_data_key);

--
-- Name: idx_playlist_items_data_key; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_playlist_items_data_key ON public.playlist_items USING btree (data_key);

--
-- Name: idx_playlist_items_playlist_sort; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_playlist_items_playlist_sort ON public.playlist_items USING btree (playlist_id, sort_order, entry_id);

--
-- Name: idx_playlists_user; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_playlists_user ON public.playlists USING btree (user_id);

--
-- Name: idx_scheduled_tasks_due; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_scheduled_tasks_due ON public.scheduled_tasks USING btree (next_run_at) WHERE ((state = 'Idle'::text) AND (next_run_at IS NOT NULL));

--
-- Name: idx_sessions_active; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_sessions_active ON public.sessions USING btree (is_active, last_activity_date DESC) WHERE (is_active = true);

--
-- Name: idx_sessions_active_user_device_activity; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_sessions_active_user_device_activity ON public.sessions USING btree (user_id, device_id, last_activity_date DESC) WHERE (is_active = true);

--
-- Name: idx_sessions_device; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_sessions_device ON public.sessions USING btree (device_id);

--
-- Name: idx_sessions_user; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_sessions_user ON public.sessions USING btree (user_id);

--
-- Name: idx_taxonomy_items_kind_name; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_taxonomy_items_kind_name ON public.taxonomy_items USING btree (item_type, lower(name));

--
-- Name: idx_user_item_data_favorite; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_user_item_data_favorite ON public.user_item_data USING btree (user_id, data_key) WHERE (is_favorite = true);

--
-- Name: idx_user_item_data_data_key; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_user_item_data_data_key ON public.user_item_data USING btree (data_key);

--
-- Name: idx_user_item_data_last_played; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_user_item_data_last_played ON public.user_item_data USING btree (user_id, last_played_date DESC) WHERE (last_played_date IS NOT NULL);

--
-- Name: idx_user_item_data_played; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_user_item_data_played ON public.user_item_data USING btree (user_id, data_key) WHERE (played = true);

--
-- Name: idx_user_item_data_resume_page; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX idx_user_item_data_resume_page ON public.user_item_data USING btree (user_id, last_played_date DESC, data_key) WHERE ((playback_position_ticks > 0) AND (played = false) AND (hide_from_resume = false) AND (last_played_date IS NOT NULL));

--
-- Name: idx_users_name_lower_unique; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX idx_users_name_lower_unique ON public.users USING btree (lower(name));

--
-- Name: images_path_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX images_path_idx ON public.images USING btree (path);

--
-- Name: libraries_public_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX libraries_public_id_idx ON public.libraries USING btree (public_id);

--
-- Name: media_entities_catalog_chinese_search_bigram_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_catalog_chinese_search_bigram_idx ON public.media_entities USING gin (public.linlang_search_bigrams(search_text)) WHERE ((type = ANY (ARRAY['Movie'::text, 'Series'::text])) AND (primary_version_id IS NOT NULL) AND (search_text <> ''::text));

--
-- Name: media_entities_catalog_created_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_catalog_created_idx ON public.media_entities USING btree (date_created DESC NULLS LAST, id DESC) INCLUDE (primary_version_id, library_id) WHERE ((type = ANY (ARRAY['Movie'::text, 'Series'::text])) AND (primary_version_id IS NOT NULL));

--
-- Name: media_entities_catalog_search_bigram_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_catalog_search_bigram_idx ON public.media_entities USING gin (public.linlang_search_bigrams(((((((((((COALESCE(name, ''::text) || '
'::text) || COALESCE(original_title, ''::text)) || '
'::text) || COALESCE(sort_name, ''::text)) || '
'::text) || COALESCE((extra_data ->> 'SeriesName'::text), ''::text)) || '
'::text) || COALESCE((extra_data ->> 'SeasonName'::text), ''::text)) || '
'::text) || COALESCE((extra_data ->> 'ParsedName'::text), ''::text)))) WHERE ((type = ANY (ARRAY['Movie'::text, 'Series'::text])) AND (primary_version_id IS NOT NULL));

--
-- Name: media_entities_catalog_type_created_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_catalog_type_created_idx ON public.media_entities USING btree (type, date_created DESC NULLS LAST, id DESC) INCLUDE (primary_version_id, library_id) WHERE ((type = ANY (ARRAY['Movie'::text, 'Series'::text])) AND (primary_version_id IS NOT NULL));

--
-- Name: media_entities_catalog_type_sort_name_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_catalog_type_sort_name_idx ON public.media_entities USING btree (type, sort_name, id) INCLUDE (primary_version_id, library_id) WHERE ((type = ANY (ARRAY['Movie'::text, 'Series'::text])) AND (primary_version_id IS NOT NULL));

--
-- Name: media_entities_chinese_search_bigram_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_chinese_search_bigram_idx ON public.media_entities USING gin (public.linlang_search_bigrams(search_text)) WHERE (search_text <> ''::text);

--
-- Name: media_entities_episode_season_created_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_episode_season_created_idx ON public.media_entities USING btree (season_id, date_created DESC) WHERE ((type = 'Episode'::text) AND (season_id IS NOT NULL));

--
-- Name: media_entities_episode_series_created_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_episode_series_created_idx ON public.media_entities USING btree (series_id, date_created DESC) WHERE ((type = 'Episode'::text) AND (series_id IS NOT NULL));

--
-- Name: media_entities_genres_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_genres_idx ON public.media_entities USING gin (genres);

--
-- Name: media_entities_library_episode_order_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_library_episode_order_idx ON public.media_entities USING btree (library_id, parent_index_number, index_number, sort_name, id) WHERE (type = 'Episode'::text);

--
-- Name: media_entities_library_type_created_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_library_type_created_idx ON public.media_entities USING btree (library_id, type, date_created DESC, id DESC);

--
-- Name: media_entities_library_type_premiere_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_library_type_premiere_idx ON public.media_entities USING btree (library_id, type, premiere_date DESC NULLS LAST, id DESC) WHERE (primary_version_id IS NOT NULL);

--
-- Name: media_entities_library_type_sort_name_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_library_type_sort_name_idx ON public.media_entities USING btree (library_id, type, sort_name, id);

--
-- Name: media_entities_normalized_tags_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_normalized_tags_idx ON public.media_entities USING gin (public.linlang_normalized_text_array(tags));

--
-- Name: media_entities_parent_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_parent_idx ON public.media_entities USING btree (parent_id);

--
-- Name: media_entities_parent_sort_name_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_parent_sort_name_idx ON public.media_entities USING btree (parent_id, sort_name, id) WHERE (parent_id IS NOT NULL);

--
-- Name: media_entities_pinyin_sort_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_pinyin_sort_idx ON public.media_entities USING btree (library_id, type, COALESCE(NULLIF(pinyin_sort_name, ''::text), lower(COALESCE(NULLIF(btrim(sort_name), ''::text), name)))) WHERE (primary_version_id IS NOT NULL);

--
-- Name: media_entities_recent_episodes_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_recent_episodes_idx ON public.media_entities USING btree (library_id, date_created DESC, primary_version_id DESC) WHERE ((type = 'Episode'::text) AND (primary_version_id IS NOT NULL));

--
-- Name: media_entities_search_bigram_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_search_bigram_idx ON public.media_entities USING gin (public.linlang_search_bigrams(((((((((((COALESCE(name, ''::text) || '
'::text) || COALESCE(original_title, ''::text)) || '
'::text) || COALESCE(sort_name, ''::text)) || '
'::text) || COALESCE((extra_data ->> 'SeriesName'::text), ''::text)) || '
'::text) || COALESCE((extra_data ->> 'SeasonName'::text), ''::text)) || '
'::text) || COALESCE((extra_data ->> 'ParsedName'::text), ''::text))));

--
-- Name: media_entities_season_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_season_idx ON public.media_entities USING btree (season_id);

--
-- Name: media_entities_series_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_series_idx ON public.media_entities USING btree (series_id, type) WHERE (series_id IS NOT NULL);

--
-- Name: media_entities_series_presentation_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_series_presentation_idx ON public.media_entities USING btree (series_id, parent_index_number, index_number, sort_name, id) WHERE (series_id IS NOT NULL);

--
-- Name: media_entities_studios_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_studios_idx ON public.media_entities USING gin (studios);

--
-- Name: media_entities_tmdb_collection_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entities_tmdb_collection_idx ON public.media_entities USING btree (library_id, tmdb_collection_id) WHERE ((type = 'Movie'::text) AND (tmdb_collection_id IS NOT NULL));

--
-- Name: media_entity_provider_ids_lookup_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_entity_provider_ids_lookup_idx ON public.media_entity_provider_ids USING btree (lower(provider), lower(external_id), entity_id);

--
-- Name: media_presentations_library_entity_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_presentations_library_entity_idx ON public.media_presentations USING btree (library_id, entity_id);

--
-- Name: media_presentations_library_source_group_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_presentations_library_source_group_idx ON public.media_presentations USING btree (library_id, source_group) WHERE (source_group IS NOT NULL);

--
-- Name: media_versions_entity_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_versions_entity_idx ON public.media_versions USING btree (entity_id);

--
-- Name: media_versions_episode_intro_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_versions_episode_intro_idx ON public.media_versions USING btree (entity_id, id) WHERE ((entity_type = 'Episode'::text) AND (intro_end_ticks IS NOT NULL));

--
-- Name: media_versions_library_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_versions_library_id_idx ON public.media_versions USING btree (library_id, id);

--
-- Name: media_versions_library_path_unique; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX media_versions_library_path_unique ON public.media_versions USING btree (library_id, path) WHERE (path IS NOT NULL);

--
-- Name: media_versions_library_source_group_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_versions_library_source_group_idx ON public.media_versions USING btree (library_id, source_group) WHERE (source_group IS NOT NULL);

--
-- Name: media_versions_non_episode_path_bigram_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_versions_non_episode_path_bigram_idx ON public.media_versions USING gin (public.linlang_search_bigrams(path)) WHERE ((path IS NOT NULL) AND (entity_type IS DISTINCT FROM 'Episode'::text));

--
-- Name: media_versions_path_bigram_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_versions_path_bigram_idx ON public.media_versions USING gin (public.linlang_search_bigrams(path)) WHERE (path IS NOT NULL);

--
-- Name: media_versions_path_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_versions_path_idx ON public.media_versions USING btree (path);

--
-- Name: media_versions_presentation_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_versions_presentation_idx ON public.media_versions USING btree (presentation_id);

--
-- Name: media_versions_singleton_presentation_unique; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX media_versions_singleton_presentation_unique ON public.media_versions USING btree (presentation_id) WHERE (source_group IS NULL);

--
-- Name: media_versions_streams_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX media_versions_streams_idx ON public.media_versions USING gin (media_streams);

--
-- Name: media_versions_synthetic_entity_unique; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX media_versions_synthetic_entity_unique ON public.media_versions USING btree (entity_id) WHERE is_synthetic;

--
-- Name: people_ascii_sort_name_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX people_ascii_sort_name_idx ON public.people USING btree (translate(name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ'::text, 'abcdefghijklmnopqrstuvwxyz'::text) COLLATE "C", identity_key);

--
-- Name: people_chinese_search_bigram_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX people_chinese_search_bigram_idx ON public.people USING gin (public.linlang_search_bigrams(search_text)) WHERE (search_text <> ''::text);

--
-- Name: people_image_path_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX people_image_path_idx ON public.people USING btree (image_path) WHERE ((image_path IS NOT NULL) AND (image_path <> ''::text));

--
-- Name: people_name_bigram_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX people_name_bigram_idx ON public.people USING gin (public.linlang_search_bigrams(name));

--
-- Name: people_name_ci_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX people_name_ci_idx ON public.people USING btree (lower(name));

--
-- Name: people_public_id_unique; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX people_public_id_unique ON public.people USING btree (public_id);

--
-- Name: person_credits_identity_library_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX person_credits_identity_library_idx ON public.person_credits USING btree (identity_key, library_id, entity_id);

--
-- Name: person_credits_library_identity_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX person_credits_library_identity_idx ON public.person_credits USING btree (library_id, identity_key, entity_id);

--
-- Name: person_credits_library_name_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX person_credits_library_name_idx ON public.person_credits USING btree (library_id, lower(name), entity_id);

--
-- Name: person_credits_name_ci_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX person_credits_name_ci_idx ON public.person_credits USING btree (lower(name), library_id, entity_id);

--
-- Name: playlists_public_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX playlists_public_id_idx ON public.playlists USING btree (public_id);

--
-- Name: remote_episode_catalog_series_premiere_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX remote_episode_catalog_series_premiere_idx ON public.remote_episode_catalog USING btree (series_id, premiere_date, season_number, episode_number);

--
-- Name: session_access_tokens_session_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX session_access_tokens_session_id_idx ON public.session_access_tokens USING btree (session_id);

--
-- Name: user_collection_data_favorite_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX user_collection_data_favorite_idx ON public.user_collection_data USING btree (user_id, collection_id) WHERE (is_favorite = true);

--
-- Name: user_person_data_favorite_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX user_person_data_favorite_idx ON public.user_person_data USING btree (user_id, person_id) WHERE (is_favorite = true);

--
-- Name: media_entities media_entities_default_user_data_key_trigger; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER media_entities_default_user_data_key_trigger BEFORE INSERT OR UPDATE OF user_data_key ON public.media_entities FOR EACH ROW EXECUTE FUNCTION public.default_media_entity_user_data_key();

--
-- Name: media_entities media_entities_person_credits_sync_insert; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER media_entities_person_credits_sync_insert AFTER INSERT ON public.media_entities FOR EACH ROW EXECUTE FUNCTION public.sync_media_entity_person_credits();

--
-- Name: media_entities media_entities_person_credits_sync_update; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER media_entities_person_credits_sync_update AFTER UPDATE OF people, library_id ON public.media_entities FOR EACH ROW WHEN (((old.people IS DISTINCT FROM new.people) OR (old.library_id IS DISTINCT FROM new.library_id))) EXECUTE FUNCTION public.sync_media_entity_person_credits();

--
-- Name: media_entities media_entities_propagate_type_trigger; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER media_entities_propagate_type_trigger AFTER UPDATE OF type ON public.media_entities FOR EACH ROW WHEN ((old.type IS DISTINCT FROM new.type)) EXECUTE FUNCTION public.propagate_media_entity_type_to_versions();

--
-- Name: media_versions media_versions_sync_entity_type_trigger; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER media_versions_sync_entity_type_trigger BEFORE INSERT OR UPDATE OF entity_id ON public.media_versions FOR EACH ROW EXECUTE FUNCTION public.sync_media_version_entity_type();

--
-- Name: media_versions media_versions_sync_primary_version_trigger; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER media_versions_sync_primary_version_trigger AFTER INSERT OR DELETE OR UPDATE OF entity_id, run_time_ticks, public_id ON public.media_versions FOR EACH ROW EXECUTE FUNCTION public.sync_media_entity_primary_version();

--
-- Name: activity_log activity_log_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.activity_log
    ADD CONSTRAINT activity_log_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE SET NULL;

--
-- Name: api_keys api_keys_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.api_keys
    ADD CONSTRAINT api_keys_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;

--
-- Name: collection_items collection_items_collection_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.collection_items
    ADD CONSTRAINT collection_items_collection_id_fkey FOREIGN KEY (collection_id) REFERENCES public.collections(id) ON DELETE CASCADE;

--
-- Name: collections collections_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.collections
    ADD CONSTRAINT collections_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE SET NULL;

--
-- Name: devices devices_last_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.devices
    ADD CONSTRAINT devices_last_user_id_fkey FOREIGN KEY (last_user_id) REFERENCES public.users(id) ON DELETE SET NULL;

--
-- Name: display_preferences display_preferences_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.display_preferences
    ADD CONSTRAINT display_preferences_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;

--
-- Name: emby_import_job_libraries emby_import_job_libraries_job_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.emby_import_job_libraries
    ADD CONSTRAINT emby_import_job_libraries_job_id_fkey FOREIGN KEY (job_id) REFERENCES public.emby_import_jobs(id) ON DELETE CASCADE;

--
-- Name: library_item_counts library_item_counts_library_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.library_item_counts
    ADD CONSTRAINT library_item_counts_library_id_fkey FOREIGN KEY (library_id) REFERENCES public.libraries(id) ON DELETE CASCADE;

--
-- Name: media_entities media_entities_library_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.media_entities
    ADD CONSTRAINT media_entities_library_id_fkey FOREIGN KEY (library_id) REFERENCES public.libraries(id) ON DELETE CASCADE;

--
-- Name: media_entities media_entities_parent_version_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.media_entities
    ADD CONSTRAINT media_entities_parent_version_fkey FOREIGN KEY (parent_id) REFERENCES public.media_versions(id) ON DELETE SET NULL;

--
-- Name: media_entities media_entities_season_version_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.media_entities
    ADD CONSTRAINT media_entities_season_version_fkey FOREIGN KEY (season_id) REFERENCES public.media_versions(id) ON DELETE SET NULL;

--
-- Name: media_entities media_entities_series_version_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.media_entities
    ADD CONSTRAINT media_entities_series_version_fkey FOREIGN KEY (series_id) REFERENCES public.media_versions(id) ON DELETE SET NULL;

--
-- Name: media_entity_provider_ids media_entity_provider_ids_entity_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.media_entity_provider_ids
    ADD CONSTRAINT media_entity_provider_ids_entity_id_fkey FOREIGN KEY (entity_id) REFERENCES public.media_entities(id) ON DELETE CASCADE;

--
-- Name: media_entity_provider_ids media_entity_provider_ids_entity_library_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.media_entity_provider_ids
    ADD CONSTRAINT media_entity_provider_ids_entity_library_fkey FOREIGN KEY (entity_id, library_id) REFERENCES public.media_entities(id, library_id) ON DELETE CASCADE;

--
-- Name: media_presentations media_presentations_entity_library_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.media_presentations
    ADD CONSTRAINT media_presentations_entity_library_fkey FOREIGN KEY (entity_id, library_id) REFERENCES public.media_entities(id, library_id) ON DELETE CASCADE;

--
-- Name: media_versions media_versions_entity_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.media_versions
    ADD CONSTRAINT media_versions_entity_id_fkey FOREIGN KEY (entity_id) REFERENCES public.media_entities(id) ON DELETE CASCADE;

--
-- Name: media_versions media_versions_entity_library_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.media_versions
    ADD CONSTRAINT media_versions_entity_library_fkey FOREIGN KEY (entity_id, library_id) REFERENCES public.media_entities(id, library_id) ON DELETE CASCADE;

--
-- Name: media_versions media_versions_library_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.media_versions
    ADD CONSTRAINT media_versions_library_id_fkey FOREIGN KEY (library_id) REFERENCES public.libraries(id) ON DELETE CASCADE;

--
-- Name: media_versions media_versions_presentation_entity_library_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.media_versions
    ADD CONSTRAINT media_versions_presentation_entity_library_fkey FOREIGN KEY (presentation_id, entity_id, library_id) REFERENCES public.media_presentations(id, entity_id, library_id) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED;

--
-- Name: person_credits person_credits_entity_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.person_credits
    ADD CONSTRAINT person_credits_entity_id_fkey FOREIGN KEY (entity_id) REFERENCES public.media_entities(id) ON DELETE CASCADE;

--
-- Name: person_credits person_credits_library_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.person_credits
    ADD CONSTRAINT person_credits_library_id_fkey FOREIGN KEY (library_id) REFERENCES public.libraries(id) ON DELETE CASCADE;

--
-- Name: playlist_items playlist_items_playlist_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.playlist_items
    ADD CONSTRAINT playlist_items_playlist_id_fkey FOREIGN KEY (playlist_id) REFERENCES public.playlists(id) ON DELETE CASCADE;

--
-- Name: playlists playlists_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.playlists
    ADD CONSTRAINT playlists_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;

--
-- Name: remote_episode_catalog remote_episode_catalog_series_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.remote_episode_catalog
    ADD CONSTRAINT remote_episode_catalog_series_id_fkey FOREIGN KEY (series_id) REFERENCES public.media_versions(id) ON DELETE CASCADE;

--
-- Name: session_access_tokens session_access_tokens_session_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.session_access_tokens
    ADD CONSTRAINT session_access_tokens_session_id_fkey FOREIGN KEY (session_id) REFERENCES public.sessions(id) ON DELETE CASCADE;

--
-- Name: sessions sessions_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.sessions
    ADD CONSTRAINT sessions_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;

--
-- Name: user_collection_data user_collection_data_collection_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.user_collection_data
    ADD CONSTRAINT user_collection_data_collection_id_fkey FOREIGN KEY (collection_id) REFERENCES public.collections(id) ON DELETE CASCADE;

--
-- Name: user_collection_data user_collection_data_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.user_collection_data
    ADD CONSTRAINT user_collection_data_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;

--
-- Name: user_item_data user_item_data_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.user_item_data
    ADD CONSTRAINT user_item_data_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;

--
-- Name: user_person_data user_person_data_person_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.user_person_data
    ADD CONSTRAINT user_person_data_person_id_fkey FOREIGN KEY (person_id) REFERENCES public.people(id) ON DELETE CASCADE;

--
-- Name: user_person_data user_person_data_user_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.user_person_data
    ADD CONSTRAINT user_person_data_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;

--
--
