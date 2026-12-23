#!/usr/bin/env python3
"""Deterministic 100k-scale PostgreSQL 18 fixture seeder and A/B benchmark harness.

Safety:
- Requires an explicit PostgreSQL URL (CLI --database-url or PERF_DATABASE_URL).
- Refuses protected database names (linlang, linlang_ci_test, linger, postgres).
- Uses Python 3 stdlib + psql only (zero extra dependencies).
"""

from __future__ import annotations

import argparse
import json
import os
import pathlib
import re
import statistics
import subprocess
import sys
import time
import urllib.parse
from typing import Any

PROTECTED_DB_NAMES = frozenset(
    {"linlang", "linlang_test", "linlang_ci_test", "linger", "linger_test", "linger_live_test", "postgres"}
)
BENCH_DB_NAME_RE = re.compile(r"^(?:linlang_)?perf_bench(?:_[a-z0-9_]+)?$")
TARGET_TABLES = ("media_entities", "media_versions", "people", "person_credits")
REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
SCHEMA_PATH = REPO_ROOT / "migrations" / "001_initial_schema.sql"


def validate_database_url(database_url: str) -> str:
    url = (database_url or "").strip()
    if not url:
        raise ValueError("Database URL is required (--database-url or PERF_DATABASE_URL)")
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme not in ("postgres", "postgresql"):
        raise ValueError(f"Unsupported database URL scheme: {parsed.scheme!r}")
    if "%" in parsed.path:
        raise ValueError("Refusing percent-encoded database path in benchmark URL")
    query_params = {k.lower() for k in urllib.parse.parse_qs(parsed.query, keep_blank_values=True)}
    if "dbname" in query_params or "service" in query_params:
        raise ValueError("Refusing libpq dbname/service query override in benchmark URL")
    db_name = parsed.path.lstrip("/").strip()
    if not db_name:
        raise ValueError("Database URL must specify a non-empty database name")
    if db_name.lower() in PROTECTED_DB_NAMES or not BENCH_DB_NAME_RE.fullmatch(db_name):
        raise ValueError(
            f"Refusing to run destructive benchmark against non-benchmark database {db_name!r} "
            "(database name must match ^(?:linlang_)?perf_bench(?:_[a-z0-9_]+)?$)"
        )
    return url


def build_psql_cmd(database_url: str, docker_container: str | None) -> list[str]:
    base = ["psql", "-v", "ON_ERROR_STOP=1", "-X", "-q", database_url]
    if docker_container:
        return ["docker", "exec", "-i", docker_container, *base]
    return base


def run_psql(
    database_url: str,
    sql: str,
    docker_container: str | None = None,
    tuples_only: bool = False,
) -> str:
    cmd = build_psql_cmd(database_url, docker_container)
    if tuples_only:
        cmd.insert(-1, "-t")
        cmd.insert(-1, "-A")
    proc = subprocess.run(cmd, input=sql, text=True, capture_output=True)
    if proc.returncode != 0:
        raise RuntimeError(
            f"psql failed (exit {proc.returncode}):\nSTDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
        )
    return proc.stdout


def summarize_timings(samples_ms: list[float]) -> dict[str, float]:
    if not samples_ms:
        return {"min_ms": 0.0, "p50_ms": 0.0, "p95_ms": 0.0, "max_ms": 0.0}
    ordered = sorted(samples_ms)
    p95_idx = min(len(ordered) - 1, max(0, int(round((len(ordered) - 1) * 0.95))))
    return {
        "min_ms": round(ordered[0], 3),
        "p50_ms": round(statistics.median(ordered), 3),
        "p95_ms": round(ordered[p95_idx], 3),
        "max_ms": round(ordered[-1], 3),
    }


def extract_plan_summary(plan_node: dict[str, Any]) -> dict[str, Any]:
    indexes: list[str] = []
    seq_scans: list[str] = []

    def walk(node: dict[str, Any]) -> None:
        node_type = node.get("Node Type", "")
        if "Index Name" in node and node["Index Name"] not in indexes:
            indexes.append(node["Index Name"])
        if node_type == "Seq Scan":
            rel = node.get("Relation Name", "unknown")
            if rel not in seq_scans:
                seq_scans.append(rel)
        for child in node.get("Plans", []):
            walk(child)

    walk(plan_node)
    return {"indexes": indexes, "seq_scans": seq_scans}


def render_seed_sql(
    movies: int = 10000,
    series: int = 1000,
    seasons_per_series: int = 4,
    episodes_per_season: int = 21,
    people: int = 15000,
    users: int = 50,
) -> str:
    multi_version_movies = max(1, movies // 20)
    return f"""
BEGIN;

WITH movie_lib AS (
    INSERT INTO libraries (name, type, paths, options)
    VALUES ('Bench Movies', 'movies', '["/bench-media/movies"]'::jsonb, '{{}}'::jsonb)
    RETURNING id
),
tv_lib AS (
    INSERT INTO libraries (name, type, paths, options)
    VALUES ('Bench TV', 'tvshows', '["/bench-media/tv"]'::jsonb, '{{}}'::jsonb)
    RETURNING id
),
movie_seed AS (
    SELECT
        nextval(pg_get_serial_sequence('public.media_entities', 'id')) AS entity_id,
        nextval(pg_get_serial_sequence('public.media_presentations', 'id')) AS presentation_id,
        nextval('public.emby_public_media_id_seq') AS version_id,
        (SELECT id FROM movie_lib) AS library_id,
        i,
        CASE (i % 10)
            WHEN 0 THEN '星际穿越 电影 ' || i
            WHEN 1 THEN '流浪地球 特别版 ' || i
            WHEN 2 THEN '龍珠改 劇場版 ' || i
            WHEN 3 THEN '三体：黑暗森林 ' || i
            WHEN 4 THEN '黑客帝国 重制 ' || i
            WHEN 5 THEN '盗梦空间 导演剪辑 ' || i
            WHEN 6 THEN '無間道 經典版 ' || i
            WHEN 7 THEN '让子弹飞 高清 ' || i
            WHEN 8 THEN '千与千寻 蓝光 ' || i
            ELSE 'Inception Remastered ' || i
        END AS title,
        CASE (i % 10)
            WHEN 0 THEN '星际穿越 电影 ' || i || E'\\nxingjichuanyue\\nxjcy\\ninterstellar ' || i
            WHEN 1 THEN '流浪地球 特别版 ' || i || E'\\nliulangdiqiu\\nlldq\\nwandering earth ' || i
            WHEN 2 THEN '龍珠改 劇場版 ' || i || E'\\n龙珠改 剧场版 ' || i || E'\\nlongzhugai\\nlzg\\ndragon ball kai ' || i
            WHEN 3 THEN '三体：黑暗森林 ' || i || E'\\n三体黑暗森林' || i || E'\\nsanti heiansenlin\\nsthasl'
            WHEN 4 THEN '黑客帝国 重制 ' || i || E'\\nheikediguo\\nhkdg\\nthe matrix ' || i
            WHEN 5 THEN '盗梦空间 导演剪辑 ' || i || E'\\ndaomengkongjian\\ndmkj\\ninception ' || i
            WHEN 6 THEN '無間道 經典版 ' || i || E'\\n无间道 经典版 ' || i || E'\\nwujiandao\\nwjd\\ninfernal affairs ' || i
            WHEN 7 THEN '让子弹飞 高清 ' || i || E'\\nrangzidanfei\\nrzdf'
            WHEN 8 THEN '千与千寻 蓝光 ' || i || E'\\nqianyuqianxun\\nqyqx\\nspirited away ' || i
            ELSE 'inception remastered ' || i
        END AS search_tokens,
        CASE (i % 10)
            WHEN 0 THEN 'xing ji chuan yue ' || lpad(i::text, 6, '0')
            WHEN 1 THEN 'liu lang di qiu ' || lpad(i::text, 6, '0')
            WHEN 2 THEN 'long zhu gai ' || lpad(i::text, 6, '0')
            WHEN 3 THEN 'san ti hei an sen lin ' || lpad(i::text, 6, '0')
            WHEN 4 THEN 'hei ke di guo ' || lpad(i::text, 6, '0')
            WHEN 5 THEN 'dao meng kong jian ' || lpad(i::text, 6, '0')
            WHEN 6 THEN 'wu jian dao ' || lpad(i::text, 6, '0')
            WHEN 7 THEN 'rang zi dan fei ' || lpad(i::text, 6, '0')
            WHEN 8 THEN 'qian yu qian xun ' || lpad(i::text, 6, '0')
            ELSE 'inception remastered ' || lpad(i::text, 6, '0')
        END AS pinyin_sort,
        1985 + (i % 41) AS prod_year,
        TIMESTAMPTZ '2026-01-01 00:00:00+00' - ((i % 730) || ' days')::interval - ((i % 86400) || ' seconds')::interval AS created_at
    FROM generate_series(1, {movies}) AS s(i)
),
ins_movie_entities AS (
    INSERT INTO media_entities (
        id, name, original_title, sort_name, type, production_year,
        community_rating, official_rating, date_created, date_modified,
        premiere_date, is_folder, library_id, overview,
        provider_ids, image_tags, backdrop_image_tags, people, genres, studios, tags,
        external_urls, remote_trailers, locked_fields, extra_data,
        search_text, pinyin_sort_name, user_data_key
    )
    SELECT
        entity_id,
        title,
        'Original Movie ' || i,
        lower(title),
        'Movie',
        prod_year,
        (5.0 + (i % 48) * 0.1)::real,
        CASE (i % 4) WHEN 0 THEN 'PG-13' WHEN 1 THEN 'R' WHEN 2 THEN 'PG' ELSE 'G' END,
        created_at,
        created_at,
        make_timestamptz(prod_year, 1 + (i % 12), 1 + (i % 28), 0, 0, 0, 'UTC'),
        FALSE,
        library_id,
        'Synthetic 100k benchmark movie overview ' || i,
        jsonb_build_object('Tmdb', (100000 + i)::text),
        '{{}}'::jsonb, '[]'::jsonb, '[]'::jsonb,
        CASE (i % 4)
            WHEN 0 THEN '["Sci-Fi","Drama"]'::jsonb
            WHEN 1 THEN '["Action","Thriller"]'::jsonb
            WHEN 2 THEN '["Animation","Adventure"]'::jsonb
            ELSE '["Comedy","Crime"]'::jsonb
        END,
        CASE (i % 3)
            WHEN 0 THEN '[{{"Name":"Warner Bros"}}]'::jsonb
            WHEN 1 THEN '[{{"Name":"Ghibli"}}]'::jsonb
            ELSE '[{{"Name":"A24"}}]'::jsonb
        END,
        CASE WHEN i % 5 = 0 THEN '["4k","hdr"]'::jsonb WHEN i % 11 = 0 THEN '["classic"]'::jsonb ELSE '[]'::jsonb END,
        '[]'::jsonb, '[]'::jsonb, '[]'::jsonb,
        jsonb_build_object('LinlangEmbyImport', jsonb_build_object('ServerId', 'bench-emby-server', 'ItemId', 'movie-' || i)),
        search_tokens,
        pinyin_sort,
        'movie:tmdb:' || (100000 + i)::text
    FROM movie_seed
),
ins_movie_providers AS (
    INSERT INTO media_entity_provider_ids (entity_id, library_id, media_type, provider, external_id)
    SELECT entity_id, library_id, 'Movie', 'Tmdb', (100000 + i)::text
    FROM movie_seed
),
ins_movie_presentations AS (
    INSERT INTO media_presentations (id, entity_id, library_id, date_created, date_modified)
    SELECT presentation_id, entity_id, library_id, created_at, created_at FROM movie_seed
),
ins_movie_versions AS (
    INSERT INTO media_versions (
        id, entity_id, presentation_id, library_id, path, is_synthetic,
        date_created, date_modified, run_time_ticks, video_codec, audio_codec,
        width, height, average_frame_rate, container, size,
        media_sources, media_streams, chapters, extra_data, entity_type
    )
    SELECT
        version_id, entity_id, presentation_id, library_id,
        '/bench-media/movies/' || title || ' (' || prod_year || ')/movie-' || i || '.mkv',
        FALSE,
        created_at, created_at,
        (72000000000::bigint + (i % 3600) * 10000000::bigint),
        'hevc', 'aac', 3840, 2160, 23.976::real, 'mkv',
        (8000000000::bigint + (i % 5000) * 1000000::bigint),
        '[{{"Protocol":"File","Type":"Default","Container":"mkv","Size":8000000000,"Bitrate":12000000,"RunTimeTicks":72000000000}}]'::jsonb,
        CASE WHEN i % 2 = 0 THEN
            '[{{"Index":0,"Type":"Video","Codec":"hevc","Width":3840,"Height":2160}},{{"Index":1,"Type":"Audio","Codec":"aac","Channels":6}},{{"Index":2,"Type":"Subtitle","Codec":"srt","Language":"chi"}}]'::jsonb
        ELSE
            '[{{"Index":0,"Type":"Video","Codec":"hevc","Width":1920,"Height":1080}},{{"Index":1,"Type":"Audio","Codec":"aac","Channels":2}}]'::jsonb
        END,
        '[]'::jsonb, '{{}}'::jsonb, 'Movie'
    FROM movie_seed
),
mv_second_pres AS (
    INSERT INTO media_presentations (id, entity_id, library_id, source_group, date_created, date_modified)
    SELECT
        nextval(pg_get_serial_sequence('public.media_presentations', 'id')),
        entity_id,
        library_id,
        '1080p',
        created_at,
        created_at
    FROM movie_seed
    WHERE i <= {multi_version_movies}
    RETURNING id, entity_id, library_id, date_created
),
ins_mv_second_versions AS (
    INSERT INTO media_versions (
        id, entity_id, presentation_id, library_id, path, is_synthetic,
        date_created, date_modified, run_time_ticks, video_codec, audio_codec,
        width, height, average_frame_rate, container, size,
        media_sources, media_streams, chapters, extra_data, source_group, entity_type
    )
    SELECT
        nextval('public.emby_public_media_id_seq'),
        p.entity_id, p.id, p.library_id,
        '/bench-media/movies/alt/movie-alt-' || p.entity_id || '.mkv',
        FALSE,
        p.date_created, p.date_created,
        72000000000::bigint,
        'h264', 'aac', 1920, 1080, 23.976::real, 'mkv', 4000000000::bigint,
        '[]'::jsonb,
        '[{{"Index":0,"Type":"Video","Codec":"h264"}},{{"Index":1,"Type":"Audio","Codec":"aac"}}]'::jsonb,
        '[]'::jsonb, '{{}}'::jsonb, '1080p', 'Movie'
    FROM mv_second_pres p
),
series_seed AS (
    SELECT
        nextval(pg_get_serial_sequence('public.media_entities', 'id')) AS entity_id,
        nextval(pg_get_serial_sequence('public.media_presentations', 'id')) AS presentation_id,
        nextval('public.emby_public_media_id_seq') AS version_id,
        (SELECT id FROM tv_lib) AS library_id,
        i,
        CASE (i % 8)
            WHEN 0 THEN '三体 电视剧 ' || i
            WHEN 1 THEN '漫长的季节 ' || i
            WHEN 2 THEN '龍珠超 動畫 ' || i
            WHEN 3 THEN '庆余年 剧集 ' || i
            WHEN 4 THEN '绝命毒师 剧集 ' || i
            WHEN 5 THEN '繁花 剧集 ' || i
            WHEN 6 THEN '进击的巨人 ' || i
            ELSE 'Breaking Bad ' || i
        END AS title,
        CASE (i % 8)
            WHEN 0 THEN '三体 电视剧 ' || i || E'\\nsanti\\nst'
            WHEN 1 THEN '漫长的季节 ' || i || E'\\nmanchangdejijie\\nmcdjj'
            WHEN 2 THEN '龍珠超 動畫 ' || i || E'\\n龙珠超 动画 ' || i || E'\\nlongzhuchao\\nlzc'
            WHEN 3 THEN '庆余年 剧集 ' || i || E'\\nqingyunian\\nqyn'
            WHEN 4 THEN '绝命毒师 剧集 ' || i || E'\\njuemingdushi\\njmds'
            WHEN 5 THEN '繁花 剧集 ' || i || E'\\nfanhua\\nfh'
            WHEN 6 THEN '进击的巨人 ' || i || E'\\njinjidejuren\\njjdjr'
            ELSE 'breaking bad ' || i
        END AS search_tokens,
        2000 + (i % 26) AS prod_year,
        TIMESTAMPTZ '2026-01-01 00:00:00+00' - ((i % 730) || ' days')::interval AS created_at
    FROM generate_series(1, {series}) AS s(i)
),
ins_series_entities AS (
    INSERT INTO media_entities (
        id, name, original_title, sort_name, type, production_year,
        community_rating, official_rating, date_created, date_modified,
        premiere_date, is_folder, library_id, overview,
        provider_ids, image_tags, backdrop_image_tags, people, genres, studios, tags,
        external_urls, remote_trailers, locked_fields, extra_data,
        search_text, pinyin_sort_name, user_data_key
    )
    SELECT
        entity_id, title, 'Original Series ' || i, lower(title), 'Series', prod_year,
        (6.0 + (i % 38) * 0.1)::real, 'TV-14', created_at, created_at,
        make_timestamptz(prod_year, 1 + (i % 12), 1, 0, 0, 0, 'UTC'),
        TRUE, library_id, 'Series overview ' || i,
        jsonb_build_object('Tmdb', (200000 + i)::text),
        '{{}}'::jsonb, '[]'::jsonb, '[]'::jsonb, '["Drama","Mystery"]'::jsonb,
        '[{{"Name":"HBO"}}]'::jsonb,
        CASE WHEN i % 4 = 0 THEN '["anime"]'::jsonb ELSE '[]'::jsonb END,
        '[]'::jsonb, '[]'::jsonb, '[]'::jsonb,
        jsonb_build_object('LinlangEmbyImport', jsonb_build_object('ServerId', 'bench-emby-server', 'ItemId', 'series-' || i)),
        search_tokens,
        lower(title),
        'series:tmdb:' || (200000 + i)::text
    FROM series_seed
),
ins_series_providers AS (
    INSERT INTO media_entity_provider_ids (entity_id, library_id, media_type, provider, external_id)
    SELECT entity_id, library_id, 'Series', 'Tmdb', (200000 + i)::text
    FROM series_seed
),
ins_series_presentations AS (
    INSERT INTO media_presentations (id, entity_id, library_id, date_created, date_modified)
    SELECT presentation_id, entity_id, library_id, created_at, created_at FROM series_seed
),
ins_series_versions AS (
    INSERT INTO media_versions (
        id, entity_id, presentation_id, library_id, is_synthetic,
        date_created, date_modified, media_sources, media_streams, chapters, extra_data, entity_type
    )
    SELECT version_id, entity_id, presentation_id, library_id, TRUE,
           created_at, created_at, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb, '{{}}'::jsonb, 'Series'
    FROM series_seed
),
season_seed AS (
    SELECT
        nextval(pg_get_serial_sequence('public.media_entities', 'id')) AS entity_id,
        nextval(pg_get_serial_sequence('public.media_presentations', 'id')) AS presentation_id,
        nextval('public.emby_public_media_id_seq') AS version_id,
        ss.library_id,
        ss.i AS series_idx,
        ss.version_id AS series_version_id,
        ss.title AS series_title,
        ss.created_at,
        sn AS season_num
    FROM series_seed ss
    CROSS JOIN generate_series(1, {seasons_per_series}) AS gs(sn)
),
ins_season_entities AS (
    INSERT INTO media_entities (
        id, name, sort_name, type, parent_id, series_id, index_number,
        date_created, date_modified, is_folder, library_id,
        provider_ids, image_tags, backdrop_image_tags, people, genres, studios, tags,
        external_urls, remote_trailers, locked_fields, extra_data,
        search_text, pinyin_sort_name, user_data_key
    )
    SELECT
        entity_id,
        'Season ' || season_num,
        lpad(season_num::text, 4, '0'),
        'Season',
        series_version_id,
        series_version_id,
        season_num,
        created_at, created_at, TRUE, library_id,
        '{{}}'::jsonb, '{{}}'::jsonb, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb,
        '[]'::jsonb, '[]'::jsonb, '[]'::jsonb,
        jsonb_build_object('SeriesName', series_title, 'SeasonName', 'Season ' || season_num),
        lower('season ' || season_num || E'\\n' || series_title),
        lpad(season_num::text, 4, '0'),
        'season:series:tmdb:' || (200000 + series_idx)::text || ':s' || season_num
    FROM season_seed
),
ins_season_presentations AS (
    INSERT INTO media_presentations (id, entity_id, library_id, date_created, date_modified)
    SELECT presentation_id, entity_id, library_id, created_at, created_at FROM season_seed
),
ins_season_versions AS (
    INSERT INTO media_versions (
        id, entity_id, presentation_id, library_id, is_synthetic,
        date_created, date_modified, media_sources, media_streams, chapters, extra_data, entity_type
    )
    SELECT version_id, entity_id, presentation_id, library_id, TRUE,
           created_at, created_at, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb, '{{}}'::jsonb, 'Season'
    FROM season_seed
),
ep_seed AS (
    SELECT
        nextval(pg_get_serial_sequence('public.media_entities', 'id')) AS entity_id,
        nextval(pg_get_serial_sequence('public.media_presentations', 'id')) AS presentation_id,
        nextval('public.emby_public_media_id_seq') AS version_id,
        se.library_id,
        se.series_idx,
        se.series_version_id,
        se.version_id AS season_version_id,
        se.series_title,
        se.season_num,
        ep AS ep_num,
        se.created_at + (ep || ' hours')::interval AS created_at
    FROM season_seed se
    CROSS JOIN generate_series(1, {episodes_per_season}) AS ge(ep)
),
ins_ep_entities AS (
    INSERT INTO media_entities (
        id, name, sort_name, type, parent_id, series_id, season_id,
        index_number, parent_index_number, date_created, date_modified,
        is_folder, library_id, overview,
        provider_ids, image_tags, backdrop_image_tags, people, genres, studios, tags,
        external_urls, remote_trailers, locked_fields, extra_data,
        search_text, pinyin_sort_name, user_data_key
    )
    SELECT
        entity_id,
        'Episode ' || ep_num,
        lpad(season_num::text, 3, '0') || '-' || lpad(ep_num::text, 4, '0'),
        'Episode',
        season_version_id,
        series_version_id,
        season_version_id,
        ep_num,
        season_num,
        created_at, created_at,
        FALSE, library_id,
        'Episode overview S' || season_num || 'E' || ep_num,
        '{{}}'::jsonb, '{{}}'::jsonb, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb,
        '[]'::jsonb, '[]'::jsonb, '[]'::jsonb,
        jsonb_build_object(
            'SeriesName', series_title,
            'SeasonName', 'Season ' || season_num,
            'LinlangEmbyImport', jsonb_build_object('ServerId', 'bench-emby-server', 'ItemId', 'ep-' || series_idx || '-' || season_num || '-' || ep_num)
        ),
        lower('episode ' || ep_num || E'\\n' || series_title || E'\\nseason ' || season_num),
        lpad(season_num::text, 3, '0') || '-' || lpad(ep_num::text, 4, '0'),
        'episode:series:tmdb:' || (200000 + series_idx)::text || ':s' || season_num || ':e' || ep_num
    FROM ep_seed
),
ins_ep_presentations AS (
    INSERT INTO media_presentations (id, entity_id, library_id, date_created, date_modified)
    SELECT presentation_id, entity_id, library_id, created_at, created_at FROM ep_seed
),
ins_ep_versions AS (
    INSERT INTO media_versions (
        id, entity_id, presentation_id, library_id, path, is_synthetic,
        date_created, date_modified, run_time_ticks, video_codec, audio_codec,
        width, height, average_frame_rate, container, size,
        media_sources, media_streams, chapters, extra_data, entity_type
    )
    SELECT
        version_id, entity_id, presentation_id, library_id,
        '/bench-media/tv/' || series_title || '/Season ' || season_num || '/S' || lpad(season_num::text, 2, '0') || 'E' || lpad(ep_num::text, 2, '0') || ' [BenchSub][1080p][HEVC].mkv',
        FALSE,
        created_at, created_at,
        27000000000::bigint,
        'hevc', 'aac', 1920, 1080, 24.0::real, 'mkv', 1800000000::bigint,
        '[{{"Protocol":"File","Type":"Default","Container":"mkv","Size":1800000000,"Bitrate":5000000,"RunTimeTicks":27000000000}}]'::jsonb,
        CASE WHEN (series_idx + ep_num) % 4 = 0 THEN
            '[{{"Index":0,"Type":"Video","Codec":"hevc","Width":1920,"Height":1080}},{{"Index":1,"Type":"Audio","Codec":"aac","Channels":2}},{{"Index":2,"Type":"Subtitle","Codec":"ass","Language":"chi"}}]'::jsonb
        ELSE
            '[{{"Index":0,"Type":"Video","Codec":"hevc","Width":1920,"Height":1080}},{{"Index":1,"Type":"Audio","Codec":"aac","Channels":2}}]'::jsonb
        END,
        '[]'::jsonb, '{{}}'::jsonb, 'Episode'
    FROM ep_seed
)
SELECT 1;

-- Seed {people} canonical people
INSERT INTO people (identity_key, name, provider_ids, search_text)
SELECT
    'tmdb:' || i::text,
    CASE (i % 6)
        WHEN 0 THEN '周星驰 ' || i
        WHEN 1 THEN '周星馳 ' || i
        WHEN 2 THEN '梁朝伟 ' || i
        WHEN 3 THEN 'Christopher Nolan ' || i
        WHEN 4 THEN '宮崎駿 ' || i
        ELSE 'Actor Name ' || i
    END,
    jsonb_build_object('Tmdb', i::text),
    CASE (i % 6)
        WHEN 0 THEN '周星驰 ' || i || E'\\nzhouxingchi\\nzxc'
        WHEN 1 THEN '周星馳 ' || i || E'\\n周星驰 ' || i || E'\\nzhouxingchi\\nzxc'
        WHEN 2 THEN '梁朝伟 ' || i || E'\\nliangchaowei\\nlcw'
        WHEN 3 THEN 'christopher nolan ' || i
        WHEN 4 THEN '宮崎駿 ' || i || E'\\n宫崎骏 ' || i || E'\\ngongqijun\\ngqj'
        ELSE 'actor name ' || i
    END
FROM generate_series(1, {people}) AS s(i);

-- Seed ~300,000 person_credits (Movies get 10 credits each, Series get 10, Episodes get 2)
WITH movie_entities AS (
    SELECT id, library_id, row_number() OVER (ORDER BY id) AS rn
    FROM media_entities
    WHERE type IN ('Movie', 'Series')
),
ep_entities AS (
    SELECT id, library_id, row_number() OVER (ORDER BY id) AS rn
    FROM media_entities
    WHERE type = 'Episode'
)
INSERT INTO person_credits (entity_id, library_id, identity_key, name, role, person_type, sort_order)
SELECT
    m.id,
    m.library_id,
    'tmdb:' || (1 + ((m.rn * 7 + slot * 13) % {people}))::text,
    CASE ((1 + ((m.rn * 7 + slot * 13) % {people})) % 6)
        WHEN 0 THEN '周星驰 ' || (1 + ((m.rn * 7 + slot * 13) % {people}))
        WHEN 1 THEN '周星馳 ' || (1 + ((m.rn * 7 + slot * 13) % {people}))
        WHEN 2 THEN '梁朝伟 ' || (1 + ((m.rn * 7 + slot * 13) % {people}))
        WHEN 3 THEN 'Christopher Nolan ' || (1 + ((m.rn * 7 + slot * 13) % {people}))
        WHEN 4 THEN '宮崎駿 ' || (1 + ((m.rn * 7 + slot * 13) % {people}))
        ELSE 'Actor Name ' || (1 + ((m.rn * 7 + slot * 13) % {people}))
    END,
    'Role ' || slot,
    CASE WHEN slot = 0 THEN 'Director' ELSE 'Actor' END,
    slot
FROM movie_entities m
CROSS JOIN generate_series(0, 9) AS gs(slot)
UNION ALL
SELECT
    e.id,
    e.library_id,
    'tmdb:' || (1 + ((e.rn * 3 + slot * 17) % {people}))::text,
    'Actor Name ' || (1 + ((e.rn * 3 + slot * 17) % {people})),
    'Cast ' || slot,
    'Actor',
    slot
FROM ep_entities e
CROSS JOIN generate_series(0, 1) AS gs(slot)
ON CONFLICT DO NOTHING;

-- Seed {users} users and ~5,000 user_item_data rows
INSERT INTO users (name, password_hash, policy, configuration)
SELECT
    'bench_user_' || i,
    '$argon2id$v=19$m=19456,t=2,p=1$benchsalt$benchhash',
    CASE WHEN i = 1 THEN '{{"IsAdministrator":true}}'::jsonb ELSE '{{}}'::jsonb END,
    '{{}}'::jsonb
FROM generate_series(1, {users}) AS s(i);

WITH ranked_users AS (
    SELECT id, row_number() OVER (ORDER BY name) AS urn FROM users
),
sample_movies AS (
    SELECT user_data_key, row_number() OVER (ORDER BY date_created DESC) AS rn
    FROM media_entities
    WHERE type = 'Movie' AND primary_version_id IS NOT NULL
    LIMIT 60
),
sample_eps AS (
    SELECT DISTINCT ON (series_id) user_data_key, row_number() OVER (ORDER BY series_id) AS rn
    FROM media_entities
    WHERE type = 'Episode' AND parent_index_number = 1 AND index_number = 1 AND primary_version_id IS NOT NULL
    LIMIT 40
)
INSERT INTO user_item_data (
    user_id, data_key, playback_position_ticks, play_count,
    is_favorite, played, last_played_date, playback_position_updated_at
)
SELECT
    u.id,
    m.user_data_key,
    CASE WHEN m.rn <= 25 THEN 18000000000::bigint ELSE 0 END,
    1,
    (m.rn % 3 = 0),
    (m.rn > 25),
    TIMESTAMPTZ '2026-01-01 00:00:00+00' - ((m.rn + u.urn) || ' hours')::interval,
    TIMESTAMPTZ '2026-01-01 00:00:00+00'
FROM ranked_users u
CROSS JOIN sample_movies m
UNION ALL
SELECT
    u.id,
    e.user_data_key,
    0,
    1,
    FALSE,
    TRUE,
    TIMESTAMPTZ '2026-01-01 00:00:00+00' - ((e.rn + u.urn) || ' hours')::interval,
    TIMESTAMPTZ '2026-01-01 00:00:00+00'
FROM ranked_users u
CROSS JOIN sample_eps e
ON CONFLICT (user_id, data_key) DO NOTHING;

-- Refresh per-library count read model
SELECT refresh_library_item_counts(id) FROM libraries;

COMMIT;
ANALYZE;
"""


def build_bench_queries(
    has_subtitles_col: bool,
    has_legacy_raw_search_idx: bool,
    sample_ids: dict[str, Any],
) -> list[tuple[str, str]]:
    movie_lib = int(sample_ids["movie_lib_id"])
    tv_lib = int(sample_ids["tv_lib_id"])
    movie_ver = int(sample_ids["movie_version_id"])
    series_ver = int(sample_ids["series_version_id"])
    season_ver = int(sample_ids["season_version_id"])
    user_id = str(sample_ids["user_id"])
    person_key = str(sample_ids["person_identity_key"])
    emby_server = str(sample_ids["emby_server_id"])
    emby_item = str(sample_ids["emby_item_id"])

    entity_search_expr = (
        "COALESCE(search_entity.name, '') || E'\\n' || "
        "COALESCE(search_entity.original_title, '') || E'\\n' || "
        "COALESCE(search_entity.sort_name, '') || E'\\n' || "
        "COALESCE(search_entity.extra_data->>'SeriesName', '') || E'\\n' || "
        "COALESCE(search_entity.extra_data->>'SeasonName', '') || E'\\n' || "
        "COALESCE(search_entity.extra_data->>'ParsedName', '')"
    )

    if has_legacy_raw_search_idx:
        search_simplified = f"""
            SELECT media_items.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.type IN ('Movie', 'Series')
              AND media_items.id IN (
                  SELECT search_entity.id FROM media_entities search_entity
                  WHERE search_entity.type IN ('Movie', 'Series') AND search_entity.primary_version_id IS NOT NULL
                    AND linlang_search_bigrams({entity_search_expr}) @> linlang_search_bigrams('三体')
                    AND LOWER({entity_search_expr}) LIKE '%三体%' ESCAPE '\\'
                  UNION
                  SELECT search_entity.id FROM media_entities search_entity
                  WHERE search_entity.type IN ('Movie', 'Series') AND search_entity.primary_version_id IS NOT NULL
                    AND search_entity.search_text <> ''
                    AND linlang_search_bigrams(search_entity.search_text) @> linlang_search_bigrams('三体')
                    AND search_entity.search_text LIKE '%三体%' ESCAPE '\\'
                  UNION
                  SELECT search_version.entity_id FROM media_versions search_version
                  WHERE search_version.path IS NOT NULL AND search_version.entity_type IS DISTINCT FROM 'Episode'
                    AND linlang_search_bigrams(search_version.path) @> linlang_search_bigrams('三体')
                    AND LOWER(search_version.path) LIKE '%三体%' ESCAPE '\\'
              )
            ORDER BY media_items.date_created DESC, media_items.id DESC
            LIMIT 30
        """
        search_trad_off = f"""
            SELECT media_items.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.type IN ('Movie', 'Series')
              AND media_items.id IN (
                  SELECT search_entity.id FROM media_entities search_entity
                  WHERE search_entity.type IN ('Movie', 'Series') AND search_entity.primary_version_id IS NOT NULL
                    AND linlang_search_bigrams({entity_search_expr}) @> linlang_search_bigrams('龍珠改')
                    AND LOWER({entity_search_expr}) LIKE '%龍珠改%' ESCAPE '\\'
                  UNION
                  SELECT search_version.entity_id FROM media_versions search_version
                  WHERE search_version.path IS NOT NULL AND search_version.entity_type IS DISTINCT FROM 'Episode'
                    AND linlang_search_bigrams(search_version.path) @> linlang_search_bigrams('龍珠改')
                    AND LOWER(search_version.path) LIKE '%龍珠改%' ESCAPE '\\'
              )
            ORDER BY media_items.date_created DESC, media_items.id DESC
            LIMIT 30
        """
        search_pinyin = f"""
            SELECT media_items.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.type IN ('Movie', 'Series')
              AND media_items.id IN (
                  SELECT search_entity.id FROM media_entities search_entity
                  WHERE search_entity.type IN ('Movie', 'Series') AND search_entity.primary_version_id IS NOT NULL
                    AND linlang_search_bigrams({entity_search_expr}) @> linlang_search_bigrams('lzg')
                    AND LOWER({entity_search_expr}) LIKE '%lzg%' ESCAPE '\\'
                  UNION
                  SELECT search_entity.id FROM media_entities search_entity
                  WHERE search_entity.type IN ('Movie', 'Series') AND search_entity.primary_version_id IS NOT NULL
                    AND search_entity.search_text <> ''
                    AND linlang_search_bigrams(search_entity.search_text) @> linlang_search_bigrams('lzg')
                    AND search_entity.search_text LIKE '%lzg%' ESCAPE '\\'
                  UNION
                  SELECT search_version.entity_id FROM media_versions search_version
                  WHERE search_version.path IS NOT NULL AND search_version.entity_type IS DISTINCT FROM 'Episode'
                    AND linlang_search_bigrams(search_version.path) @> linlang_search_bigrams('lzg')
                    AND LOWER(search_version.path) LIKE '%lzg%' ESCAPE '\\'
              )
            ORDER BY media_items.date_created DESC, media_items.id DESC
            LIMIT 30
        """
        search_ascii = f"""
            SELECT media_items.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.id IN (
                  SELECT search_entity.id FROM media_entities search_entity
                  WHERE linlang_search_bigrams({entity_search_expr}) @> linlang_search_bigrams('inception')
                    AND LOWER({entity_search_expr}) LIKE '%inception%' ESCAPE '\\'
                  UNION
                  SELECT search_entity.id FROM media_entities search_entity
                  WHERE search_entity.search_text <> ''
                    AND linlang_search_bigrams(search_entity.search_text) @> linlang_search_bigrams('inception')
                    AND search_entity.search_text LIKE '%inception%' ESCAPE '\\'
                  UNION
                  SELECT search_version.entity_id FROM media_versions search_version
                  WHERE search_version.path IS NOT NULL
                    AND linlang_search_bigrams(search_version.path) @> linlang_search_bigrams('inception')
                    AND LOWER(search_version.path) LIKE '%inception%' ESCAPE '\\'
              )
            ORDER BY media_items.date_created DESC, media_items.id DESC
            LIMIT 30
        """
        people_search = f"""
            SELECT person.id, person.name
            FROM people AS person
            WHERE EXISTS (
                SELECT 1 FROM person_credits credit
                JOIN media_entities entity ON entity.id = credit.entity_id
                WHERE credit.identity_key = person.identity_key
                  AND credit.library_id = ANY(ARRAY[{movie_lib}, {tv_lib}]::bigint[])
            )
              AND (
                  (linlang_search_bigrams(person.name) @> linlang_search_bigrams('周星驰') AND person.name ILIKE '%周星驰%' ESCAPE '\\')
                  OR (person.search_text <> '' AND linlang_search_bigrams(person.search_text) @> linlang_search_bigrams('周星驰') AND person.search_text LIKE '%周星驰%' ESCAPE '\\')
              )
            ORDER BY lower(person.name), person.identity_key
            LIMIT 30
        """
        similar_sql = f"""
            SELECT DISTINCT ON (media_items.id) version.id, media_items.name, media_items.community_rating, media_items.date_created
            FROM media_versions version
            JOIN media_entities media_items ON media_items.id = version.entity_id
            WHERE version.id != {movie_ver}
              AND media_items.id <> (SELECT entity_id FROM media_versions WHERE id = {movie_ver})
              AND media_items.type = 'Movie'
              AND media_items.library_id = ANY(ARRAY[{movie_lib}, {tv_lib}]::bigint[])
              AND media_items.is_folder = FALSE
              AND media_items.genres ?| (
                  SELECT array_agg(g) FROM jsonb_array_elements_text(
                      (SELECT entity.genres FROM media_versions selected JOIN media_entities entity ON entity.id = selected.entity_id WHERE selected.id = {movie_ver})
                  ) g
              )
            ORDER BY media_items.id, media_items.community_rating DESC NULLS LAST, media_items.date_created DESC, version.id ASC
            LIMIT 20
        """
        tags_sql = f"""
            SELECT media_items.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.library_id = {movie_lib}
              AND linlang_normalized_text_array(media_items.tags) ? 'classic'
            ORDER BY media_items.date_created DESC, media_items.id DESC
            LIMIT 50
        """
    else:
        search_simplified = """
            SELECT media_items.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.type IN ('Movie', 'Series')
              AND media_items.id IN (
                  SELECT search_entity.id FROM media_entities search_entity
                  WHERE search_entity.type IN ('Movie', 'Series') AND search_entity.primary_version_id IS NOT NULL
                    AND search_entity.search_text <> ''
                    AND linlang_search_bigrams(search_entity.search_text) @> linlang_search_bigrams('三体')
                    AND search_entity.search_text LIKE '%三体%' ESCAPE '\\'
              )
            ORDER BY media_items.date_created DESC, media_items.id DESC
            LIMIT 30
        """
        search_trad_off = f"""
            SELECT media_items.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.type IN ('Movie', 'Series')
              AND media_items.id IN (
                  SELECT search_entity.id FROM media_entities search_entity
                  WHERE search_entity.type IN ('Movie', 'Series') AND search_entity.primary_version_id IS NOT NULL
                    AND search_entity.search_text <> ''
                    AND linlang_search_bigrams(search_entity.search_text) @> linlang_search_bigrams('龍珠改')
                    AND LOWER({entity_search_expr}) LIKE '%龍珠改%' ESCAPE '\\'
              )
            ORDER BY media_items.date_created DESC, media_items.id DESC
            LIMIT 30
        """
        search_pinyin = """
            SELECT media_items.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.type IN ('Movie', 'Series')
              AND media_items.id IN (
                  SELECT search_entity.id FROM media_entities search_entity
                  WHERE search_entity.type IN ('Movie', 'Series') AND search_entity.primary_version_id IS NOT NULL
                    AND search_entity.search_text <> ''
                    AND linlang_search_bigrams(search_entity.search_text) @> linlang_search_bigrams('lzg')
                    AND search_entity.search_text LIKE '%lzg%' ESCAPE '\\'
              )
            ORDER BY media_items.date_created DESC, media_items.id DESC
            LIMIT 30
        """
        search_ascii = """
            SELECT media_items.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.id IN (
                  SELECT search_entity.id FROM media_entities search_entity
                  WHERE search_entity.search_text <> ''
                    AND linlang_search_bigrams(search_entity.search_text) @> linlang_search_bigrams('inception')
                    AND search_entity.search_text LIKE '%inception%' ESCAPE '\\'
              )
            ORDER BY media_items.date_created DESC, media_items.id DESC
            LIMIT 30
        """
        people_search = f"""
            SELECT person.id, person.name
            FROM people AS person
            WHERE EXISTS (
                SELECT 1 FROM person_credits credit
                JOIN media_entities entity ON entity.id = credit.entity_id
                WHERE credit.identity_key = person.identity_key
                  AND credit.library_id = ANY(ARRAY[{movie_lib}, {tv_lib}]::bigint[])
            )
              AND person.search_text <> ''
              AND linlang_search_bigrams(person.search_text) @> linlang_search_bigrams('周星驰')
              AND person.search_text LIKE '%周星驰%' ESCAPE '\\'
            ORDER BY lower(person.name), person.identity_key
            LIMIT 30
        """
        similar_sql = f"""
            SELECT DISTINCT ON (media_items.id) version.id, media_items.name, media_items.community_rating, media_items.date_created
            FROM media_versions version
            JOIN media_entities media_items ON media_items.id = version.entity_id
            WHERE version.id != {movie_ver}
              AND media_items.id <> (SELECT entity_id FROM media_versions WHERE id = {movie_ver})
              AND media_items.type = 'Movie'
              AND media_items.type = ANY(ARRAY['Movie'::text, 'Series'::text])
              AND jsonb_typeof(media_items.genres) = 'array'
              AND media_items.genres <> '[]'::jsonb
              AND media_items.library_id = ANY(ARRAY[{movie_lib}, {tv_lib}]::bigint[])
              AND media_items.is_folder = FALSE
              AND media_items.genres ?| (
                  SELECT array_agg(g) FROM jsonb_array_elements_text(
                      (SELECT entity.genres FROM media_versions selected JOIN media_entities entity ON entity.id = selected.entity_id WHERE selected.id = {movie_ver})
                  ) g
              )
            ORDER BY media_items.id, media_items.community_rating DESC NULLS LAST, media_items.date_created DESC, version.id ASC
            LIMIT 20
        """
        tags_sql = f"""
            SELECT media_items.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.library_id = {movie_lib}
              AND jsonb_typeof(media_items.tags) = 'array'
              AND media_items.tags <> '[]'::jsonb
              AND linlang_normalized_text_array(media_items.tags) ? 'classic'
            ORDER BY media_items.date_created DESC, media_items.id DESC
            LIMIT 50
        """

    has_subtitles_sql = (
        f"""
            SELECT * FROM (
                SELECT DISTINCT ON (media_items.id) version.id, media_items.name, media_items.date_created, media_items.id AS entity_id
                FROM media_versions version
                JOIN media_entities media_items ON media_items.id = version.entity_id
                WHERE media_items.library_id = {movie_lib}
                  AND media_items.type = 'Movie'
                  AND version.has_subtitles = TRUE
                ORDER BY media_items.id, version.id ASC
            ) collapsed
            ORDER BY collapsed.date_created DESC, collapsed.entity_id DESC
            LIMIT 50
        """
        if has_subtitles_col
        else f"""
            SELECT * FROM (
                SELECT DISTINCT ON (media_items.id) version.id, media_items.name, media_items.date_created, media_items.id AS entity_id
                FROM media_versions version
                JOIN media_entities media_items ON media_items.id = version.entity_id
                WHERE media_items.library_id = {movie_lib}
                  AND media_items.type = 'Movie'
                  AND (version.media_streams @> '[{{"Type":"Subtitle"}}]'::jsonb) = TRUE
                ORDER BY media_items.id, version.id ASC
            ) collapsed
            ORDER BY collapsed.date_created DESC, collapsed.entity_id DESC
            LIMIT 50
        """
    )

    return [
        (
            "views_counts",
            f"SELECT library_id, item_type, item_count FROM library_item_counts WHERE library_id = ANY(ARRAY[{movie_lib}, {tv_lib}]::bigint[])",
        ),
        (
            "latest_movies",
            f"""
                SELECT version.id, media_items.name
                FROM media_entities media_items
                JOIN media_versions version ON version.id = media_items.primary_version_id
                WHERE media_items.library_id = {movie_lib}
                  AND media_items.type = 'Movie'
                  AND media_items.primary_version_id IS NOT NULL
                ORDER BY media_items.date_created DESC, media_items.id DESC
                LIMIT 20
            """,
        ),
        (
            "resume_page",
            f"""
                SELECT version.id, media_items.name, ud.last_played_date
                FROM user_item_data ud
                JOIN media_entities media_items ON media_items.user_data_key = ud.data_key
                JOIN media_versions version ON version.id = media_items.primary_version_id
                WHERE ud.user_id = '{user_id}'::uuid
                  AND ud.playback_position_ticks > 0
                  AND ud.played = FALSE
                  AND ud.hide_from_resume = FALSE
                  AND ud.last_played_date IS NOT NULL
                ORDER BY ud.last_played_date DESC, ud.data_key
                LIMIT 20
            """,
        ),
        (
            "next_up_global",
            f"""
                WITH played_series AS (
                    SELECT DISTINCT m.series_id, MAX(ud.last_played_date) AS last_played
                    FROM user_item_data ud
                    JOIN media_entities m ON m.user_data_key = ud.data_key
                    WHERE ud.user_id = '{user_id}'::uuid
                      AND ud.played = TRUE
                      AND m.type = 'Episode'
                      AND m.series_id IS NOT NULL
                      AND m.library_id = ANY(ARRAY[{movie_lib}, {tv_lib}]::bigint[])
                    GROUP BY m.series_id
                )
                SELECT DISTINCT ON (m.series_id) m.primary_version_id, m.name, ps.last_played
                FROM played_series ps
                JOIN media_entities m ON m.series_id = ps.series_id
                LEFT JOIN user_item_data ud ON ud.user_id = '{user_id}'::uuid AND ud.data_key = m.user_data_key
                WHERE m.type = 'Episode'
                  AND m.primary_version_id IS NOT NULL
                  AND COALESCE(ud.played, FALSE) = FALSE
                ORDER BY m.series_id, m.parent_index_number ASC NULLS LAST, m.index_number ASC NULLS LAST, m.id ASC
                LIMIT 20
            """,
        ),
        (
            "next_up_series",
            f"""
                SELECT m.primary_version_id, m.name
                FROM media_entities m
                LEFT JOIN user_item_data ud ON ud.user_id = '{user_id}'::uuid AND ud.data_key = m.user_data_key
                WHERE m.series_id = {series_ver}
                  AND m.type = 'Episode'
                  AND m.primary_version_id IS NOT NULL
                  AND COALESCE(ud.played, FALSE) = FALSE
                ORDER BY m.parent_index_number ASC NULLS LAST, m.index_number ASC NULLS LAST, m.id ASC
                LIMIT 1
            """,
        ),
        (
            "series_seasons",
            f"""
                SELECT version.id, media_items.name
                FROM media_entities media_items
                JOIN media_versions version ON version.id = media_items.primary_version_id
                WHERE media_items.series_id = {series_ver}
                  AND media_items.type = 'Season'
                ORDER BY media_items.index_number ASC NULLS LAST, media_items.id ASC
            """,
        ),
        (
            "season_episodes",
            f"""
                SELECT version.id, media_items.name
                FROM media_entities media_items
                JOIN media_versions version ON version.id = media_items.primary_version_id
                WHERE media_items.season_id = {season_ver}
                  AND media_items.type = 'Episode'
                ORDER BY media_items.index_number ASC NULLS LAST, media_items.id ASC
            """,
        ),
        (
            "movies_browse_created",
            f"""
                SELECT version.id, media_items.name
                FROM media_entities media_items
                JOIN media_versions version ON version.id = media_items.primary_version_id
                WHERE media_items.type IN ('Movie', 'Series')
                  AND media_items.primary_version_id IS NOT NULL
                ORDER BY media_items.date_created DESC NULLS LAST, media_items.id DESC
                LIMIT 50
            """,
        ),
        (
            "movies_browse_pinyin",
            f"""
                SELECT version.id, media_items.name
                FROM media_entities media_items
                JOIN media_versions version ON version.id = media_items.primary_version_id
                WHERE media_items.library_id = {movie_lib}
                  AND media_items.type = 'Movie'
                  AND media_items.primary_version_id IS NOT NULL
                ORDER BY COALESCE(NULLIF(media_items.pinyin_sort_name, ''), lower(COALESCE(NULLIF(btrim(media_items.sort_name), ''), media_items.name))) ASC, media_items.id ASC
                LIMIT 50
            """,
        ),
        ("search_chinese_simplified", search_simplified),
        ("search_traditional_chinese_off", search_trad_off),
        ("search_pinyin_initials", search_pinyin),
        ("search_ascii", search_ascii),
        ("has_subtitles_true", has_subtitles_sql),
        ("get_similar_items", similar_sql),
        ("tags_filter", tags_sql),
        ("people_search_chinese", people_search),
        (
            "emby_import_lookup",
            f"""
                SELECT version.id, media_items.id
                FROM media_entities media_items
                JOIN media_versions version ON version.id = media_items.primary_version_id
                WHERE media_items.primary_version_id IS NOT NULL
                  AND (media_items.extra_data -> 'LinlangEmbyImport' ->> 'ServerId') = '{emby_server}'
                  AND (media_items.extra_data -> 'LinlangEmbyImport' ->> 'ItemId') = '{emby_item}'
            """,
        ),
        (
            "person_credits_filmography",
            f"""
                SELECT media_items.id, media_items.name
                FROM media_entities media_items
                JOIN media_versions version ON version.id = media_items.primary_version_id
                WHERE media_items.id IN (
                    SELECT person.entity_id
                    FROM person_credits AS person
                    WHERE person.identity_key = '{person_key}'
                      AND person.library_id = ANY(ARRAY[{movie_lib}, {tv_lib}]::bigint[])
                )
                ORDER BY media_items.date_created DESC, media_items.id DESC
                LIMIT 50
            """,
        ),
    ]


def query_single_json(
    database_url: str, sql: str, docker_container: str | None
) -> Any:
    raw = run_psql(database_url, sql, docker_container, tuples_only=True).strip()
    return json.loads(raw)


def measure_index_sizes(
    database_url: str, docker_container: str | None
) -> list[dict[str, Any]]:
    tables_lit = ", ".join(f"'{t}'" for t in TARGET_TABLES)
    sql = f"""
    SELECT COALESCE(json_agg(row_to_json(t) ORDER BY t.table_name), '[]'::json)
    FROM (
        SELECT
            c.relname AS table_name,
            c.reltuples::bigint AS est_rows,
            pg_table_size(c.oid) AS table_bytes,
            pg_indexes_size(c.oid) AS indexes_bytes,
            (SELECT count(*) FROM pg_indexes i WHERE i.schemaname = 'public' AND i.tablename = c.relname) AS index_count,
            (SELECT count(*) FROM pg_indexes i WHERE i.schemaname = 'public' AND i.tablename = c.relname AND i.indexdef ILIKE '%USING gin%') AS gin_index_count
        FROM pg_class c
        JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = 'public'
          AND c.relname IN ({tables_lit})
    ) t;
    """
    return query_single_json(database_url, sql, docker_container)


def compute_write_bench_total_items(
    bench_episodes: int = 5000, bench_movies: int = 500, bench_series: int = 100
) -> int:
    eps_per_series = max(1, bench_episodes // bench_series)
    return bench_movies + bench_series + (bench_series * eps_per_series)


def measure_write_and_vacuum(
    database_url: str, docker_container: str | None, bench_episodes: int = 5000, bench_movies: int = 500
) -> dict[str, Any]:
    bench_series = 100
    eps_per_series = max(1, bench_episodes // bench_series)
    total_items = compute_write_bench_total_items(bench_episodes, bench_movies, bench_series)

    write_sql = f"""
    BEGIN;
    WITH bench_lib AS (
        INSERT INTO libraries (name, type, paths, options)
        VALUES ('Perf Write Bench', 'tvshows', '["/bench-write"]'::jsonb, '{{}}'::jsonb)
        RETURNING id
    ),
    m_seed AS (
        SELECT
            nextval(pg_get_serial_sequence('public.media_entities', 'id')) AS entity_id,
            nextval(pg_get_serial_sequence('public.media_presentations', 'id')) AS presentation_id,
            nextval('public.emby_public_media_id_seq') AS version_id,
            (SELECT id FROM bench_lib) AS library_id,
            i
        FROM generate_series(1, {bench_movies}) AS s(i)
    ),
    ins_m_e AS (
        INSERT INTO media_entities (
            id, name, sort_name, type, library_id, is_folder,
            genres, studios, tags, extra_data, search_text, pinyin_sort_name, user_data_key
        )
        SELECT
            entity_id, 'Write Bench Movie ' || i, 'write bench movie ' || i, 'Movie', library_id, FALSE,
            '["Action","Sci-Fi"]'::jsonb, '[{{"Name":"BenchStudio"}}]'::jsonb, '["bench"]'::jsonb,
            jsonb_build_object('LinlangEmbyImport', jsonb_build_object('ServerId', 'bench-w', 'ItemId', 'wm-' || i)),
            'write bench movie ' || i, 'write bench movie ' || i, 'write-bench:m:' || i
        FROM m_seed
    ),
    ins_m_p AS (
        INSERT INTO media_presentations (id, entity_id, library_id)
        SELECT presentation_id, entity_id, library_id FROM m_seed
    ),
    ins_m_v AS (
        INSERT INTO media_versions (
            id, entity_id, presentation_id, library_id, path, is_synthetic,
            run_time_ticks, video_codec, audio_codec, container, media_streams, entity_type
        )
        SELECT
            version_id, entity_id, presentation_id, library_id,
            '/bench-write/movies/movie-' || i || '.mkv', FALSE,
            72000000000::bigint, 'hevc', 'aac', 'mkv',
            '[{{"Index":0,"Type":"Video","Codec":"hevc"}},{{"Index":1,"Type":"Subtitle","Codec":"srt"}}]'::jsonb,
            'Movie'
        FROM m_seed
    ),
    s_seed AS (
        SELECT
            nextval(pg_get_serial_sequence('public.media_entities', 'id')) AS entity_id,
            nextval(pg_get_serial_sequence('public.media_presentations', 'id')) AS presentation_id,
            nextval('public.emby_public_media_id_seq') AS version_id,
            (SELECT id FROM bench_lib) AS library_id,
            i
        FROM generate_series(1, {bench_series}) AS s(i)
    ),
    ins_s_e AS (
        INSERT INTO media_entities (id, name, sort_name, type, library_id, is_folder, search_text, pinyin_sort_name, user_data_key)
        SELECT entity_id, 'Write Bench Series ' || i, 'write bench series ' || i, 'Series', library_id, TRUE,
               'write bench series ' || i, 'write bench series ' || i, 'write-bench:s:' || i
        FROM s_seed
    ),
    ins_s_p AS (
        INSERT INTO media_presentations (id, entity_id, library_id)
        SELECT presentation_id, entity_id, library_id FROM s_seed
    ),
    ins_s_v AS (
        INSERT INTO media_versions (id, entity_id, presentation_id, library_id, is_synthetic, entity_type)
        SELECT version_id, entity_id, presentation_id, library_id, TRUE, 'Series' FROM s_seed
    ),
    ep_seed AS (
        SELECT
            nextval(pg_get_serial_sequence('public.media_entities', 'id')) AS entity_id,
            nextval(pg_get_serial_sequence('public.media_presentations', 'id')) AS presentation_id,
            nextval('public.emby_public_media_id_seq') AS version_id,
            ss.library_id,
            ss.version_id AS series_version_id,
            ss.i AS s_idx,
            ep
        FROM s_seed ss
        CROSS JOIN generate_series(1, {eps_per_series}) AS ge(ep)
    ),
    ins_ep_e AS (
        INSERT INTO media_entities (
            id, name, sort_name, type, parent_id, series_id, index_number, parent_index_number,
            library_id, is_folder, extra_data, search_text, pinyin_sort_name, user_data_key
        )
        SELECT
            entity_id, 'Write Bench Ep ' || ep, lpad(ep::text, 4, '0'), 'Episode',
            series_version_id, series_version_id, ep, 1, library_id, FALSE,
            jsonb_build_object('SeriesName', 'Write Bench Series ' || s_idx),
            'write bench ep ' || ep || E'\\nwrite bench series ' || s_idx,
            lpad(ep::text, 4, '0'),
            'write-bench:e:' || s_idx || ':' || ep
        FROM ep_seed
    ),
    ins_ep_p AS (
        INSERT INTO media_presentations (id, entity_id, library_id)
        SELECT presentation_id, entity_id, library_id FROM ep_seed
    ),
    ins_ep_v AS (
        INSERT INTO media_versions (
            id, entity_id, presentation_id, library_id, path, is_synthetic,
            run_time_ticks, video_codec, audio_codec, container, media_streams, entity_type
        )
        SELECT
            version_id, entity_id, presentation_id, library_id,
            '/bench-write/tv/series-' || s_idx || '/S01E' || lpad(ep::text, 2, '0') || ' [WriteBench][HEVC].mkv',
            FALSE, 27000000000::bigint, 'hevc', 'aac', 'mkv',
            '[{{"Index":0,"Type":"Video","Codec":"hevc"}},{{"Index":1,"Type":"Audio","Codec":"aac"}}]'::jsonb,
            'Episode'
        FROM ep_seed
    )
    SELECT 1;
    COMMIT;
    """

    t0 = time.perf_counter()
    run_psql(database_url, write_sql, docker_container)
    insert_secs = time.perf_counter() - t0

    t1 = time.perf_counter()
    run_psql(database_url, "VACUUM ANALYZE public.media_entities;", docker_container)
    vacuum_entities_secs = time.perf_counter() - t1

    t2 = time.perf_counter()
    run_psql(database_url, "VACUUM ANALYZE public.media_versions;", docker_container)
    vacuum_versions_secs = time.perf_counter() - t2

    # Clean up temporary write-bench library so seeded DB remains clean
    run_psql(
        database_url,
        "DELETE FROM libraries WHERE name = 'Perf Write Bench'; VACUUM ANALYZE public.media_entities; VACUUM ANALYZE public.media_versions;",
        docker_container,
    )

    return {
        "inserted_items": total_items,
        "insert_secs": round(insert_secs, 3),
        "items_per_sec": round(total_items / max(insert_secs, 1e-6), 1),
        "vacuum_media_entities_secs": round(vacuum_entities_secs, 3),
        "vacuum_media_versions_secs": round(vacuum_versions_secs, 3),
    }


def detect_schema_and_samples(
    database_url: str, docker_container: str | None
) -> tuple[bool, bool, dict[str, Any]]:
    sql = """
    SELECT json_build_object(
        'pg_version', version(),
        'has_subtitles_col', EXISTS (
            SELECT 1 FROM information_schema.columns
            WHERE table_schema = 'public' AND table_name = 'media_versions' AND column_name = 'has_subtitles'
        ),
        'has_legacy_raw_search_idx', EXISTS (
            SELECT 1 FROM pg_indexes
            WHERE schemaname = 'public' AND indexname = 'media_entities_search_bigram_idx'
        ),
        'movie_lib_id', (SELECT id FROM libraries WHERE type = 'movies' ORDER BY id LIMIT 1),
        'tv_lib_id', (SELECT id FROM libraries WHERE type = 'tvshows' ORDER BY id LIMIT 1),
        'movie_version_id', (SELECT primary_version_id FROM media_entities WHERE type = 'Movie' AND primary_version_id IS NOT NULL ORDER BY id LIMIT 1),
        'series_version_id', (SELECT primary_version_id FROM media_entities WHERE type = 'Series' AND primary_version_id IS NOT NULL ORDER BY id LIMIT 1),
        'season_version_id', (SELECT primary_version_id FROM media_entities WHERE type = 'Season' AND primary_version_id IS NOT NULL ORDER BY id LIMIT 1),
        'user_id', (SELECT id::text FROM users ORDER BY name LIMIT 1),
        'person_identity_key', 'tmdb:10',
        'emby_server_id', 'bench-emby-server',
        'emby_item_id', 'movie-500'
    );
    """
    info = query_single_json(database_url, sql, docker_container)
    return (
        bool(info["has_subtitles_col"]),
        bool(info["has_legacy_raw_search_idx"]),
        info,
    )


def benchmark_queries(
    database_url: str,
    docker_container: str | None,
    queries: list[tuple[str, str]],
    warmup: int,
    runs: int,
) -> list[dict[str, Any]]:
    results: list[dict[str, Any]] = []
    for name, sql in queries:
        stmt = sql.strip().rstrip(";")
        # Execute warmup + measured runs inside a single psql invocation to avoid subprocess jitter.
        script_lines = []
        for _ in range(warmup):
            script_lines.append(f"EXPLAIN (ANALYZE, FORMAT JSON) {stmt};")
        for _ in range(runs):
            script_lines.append(f"EXPLAIN (ANALYZE, FORMAT JSON) {stmt};")
        raw = run_psql(database_url, "\n".join(script_lines), docker_container, tuples_only=True)
        # psql -t -A prints each JSON array separated by blank lines or newlines; split using JSONDecoder.
        decoder = json.JSONDecoder()
        plans: list[dict[str, Any]] = []
        pos = 0
        length = len(raw)
        while pos < length:
            while pos < length and raw[pos].isspace():
                pos += 1
            if pos >= length:
                break
            obj, next_pos = decoder.raw_decode(raw, pos)
            plans.append(obj[0])
            pos = next_pos

        measured = plans[warmup:]
        timings = [
            float(p.get("Planning Time", 0.0)) + float(p.get("Execution Time", 0.0))
            for p in measured
        ]
        summary = summarize_timings(timings)
        scan_info = extract_plan_summary(measured[-1]["Plan"]) if measured else {"indexes": [], "seq_scans": []}
        results.append(
            {
                "name": name,
                **summary,
                "indexes": scan_info["indexes"],
                "seq_scans": scan_info["seq_scans"],
            }
        )
    return results


def format_mb(num_bytes: int) -> str:
    return f"{num_bytes / (1024 * 1024):.2f} MiB"


def print_markdown_summary(report: dict[str, Any]) -> None:
    print("\n### Table & Index Footprint")
    print("| Table | Est Rows | Table Size | Indexes Size | Indexes (GIN) |")
    print("|---|---:|---:|---:|---:|")
    total_idx = 0
    total_cnt = 0
    total_gin = 0
    for row in report["index_sizes"]:
        total_idx += row["indexes_bytes"]
        total_cnt += row["index_count"]
        total_gin += row["gin_index_count"]
        print(
            f"| `{row['table_name']}` | {row['est_rows']:,} | {format_mb(row['table_bytes'])} | "
            f"{format_mb(row['indexes_bytes'])} | {row['index_count']} ({row['gin_index_count']} GIN) |"
        )
    print(f"| **Total** | — | — | **{format_mb(total_idx)}** | **{total_cnt} ({total_gin} GIN)** |")

    wb = report["write_bench"]
    print("\n### Write & VACUUM ANALYZE")
    print(
        f"- Bulk insert ({wb['inserted_items']} items): **{wb['insert_secs']:.3f}s** (**{wb['items_per_sec']:.1f} items/s**)"
    )
    print(f"- `VACUUM ANALYZE media_entities`: **{wb['vacuum_media_entities_secs']:.3f}s**")
    print(f"- `VACUUM ANALYZE media_versions`: **{wb['vacuum_media_versions_secs']:.3f}s**")

    print("\n### Core Query Latencies (Server-Side Planning + Execution Time)")
    print("| Query | P50 (ms) | P95 (ms) | Indexes Used | Seq Scans |")
    print("|---|---:|---:|---|---|")
    for q in report["queries"]:
        idxs = ", ".join(f"`{i}`" for i in q["indexes"]) or "—"
        seqs = ", ".join(f"`{s}`" for s in q["seq_scans"]) or "—"
        print(f"| `{q['name']}` | {q['p50_ms']:.3f} | {q['p95_ms']:.3f} | {idxs} | {seqs} |")


def cmd_seed(args: argparse.Namespace) -> int:
    url = validate_database_url(args.database_url or os.environ.get("PERF_DATABASE_URL", ""))
    schema_path = pathlib.Path(args.schema_file) if args.schema_file else SCHEMA_PATH
    schema_sql = schema_path.read_text(encoding="utf-8")
    t0 = time.perf_counter()
    reset_guard_sql = """
    DO $$
    BEGIN
        IF current_setting('server_version_num')::int < 180000 THEN
            RAISE EXCEPTION 'Expected PostgreSQL 18+, got %', current_setting('server_version');
        END IF;
        IF current_database() !~ '^(?:linlang_)?perf_bench(?:_[a-z0-9_]+)?$' THEN
            RAISE EXCEPTION 'Refusing destructive reset on non-benchmark database: %', current_database();
        END IF;
    END $$;
    DROP SCHEMA IF EXISTS public CASCADE;
    CREATE SCHEMA public;
    """
    run_psql(url, reset_guard_sql, args.docker_container)
    run_psql(url, schema_sql, args.docker_container)
    seed_sql = render_seed_sql(
        movies=args.movies,
        series=args.series,
        seasons_per_series=args.seasons_per_series,
        episodes_per_season=args.episodes_per_season,
        people=args.people,
        users=args.users,
    )
    run_psql(url, seed_sql, args.docker_container)
    elapsed = time.perf_counter() - t0
    counts = query_single_json(
        url,
        """
        SELECT json_build_object(
            'media_entities', (SELECT count(*) FROM media_entities),
            'media_versions', (SELECT count(*) FROM media_versions),
            'people', (SELECT count(*) FROM people),
            'person_credits', (SELECT count(*) FROM person_credits),
            'users', (SELECT count(*) FROM users),
            'user_item_data', (SELECT count(*) FROM user_item_data)
        );
        """,
        args.docker_container,
    )
    print(f"Seeded isolated PG18 database in {elapsed:.2f}s: {json.dumps(counts)}")
    return 0


def cmd_bench(args: argparse.Namespace) -> int:
    url = validate_database_url(args.database_url or os.environ.get("PERF_DATABASE_URL", ""))
    has_sub_col, has_legacy_idx, sample_info = detect_schema_and_samples(url, args.docker_container)
    index_sizes = measure_index_sizes(url, args.docker_container)
    write_bench = measure_write_and_vacuum(url, args.docker_container)
    queries = build_bench_queries(has_sub_col, has_legacy_idx, sample_info)
    query_results = benchmark_queries(url, args.docker_container, queries, args.warmup, args.runs)

    report = {
        "pg_version": sample_info["pg_version"],
        "schema_profile": "after" if (has_sub_col and not has_legacy_idx) else "before",
        "has_subtitles_col": has_sub_col,
        "has_legacy_raw_search_idx": has_legacy_idx,
        "warmup": args.warmup,
        "runs": args.runs,
        "index_sizes": index_sizes,
        "write_bench": write_bench,
        "queries": query_results,
    }
    print_markdown_summary(report)
    if args.json_out:
        out_path = pathlib.Path(args.json_out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
        print(f"\nWrote benchmark JSON report to {out_path}")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="100k PG18 fixture seeder & benchmark harness")
    sub = parser.add_subparsers(dest="command", required=True)

    p_seed = sub.add_parser("seed", help="Reset public schema and seed 100k synthetic catalog")
    p_seed.add_argument("--database-url", default="", help="Isolated PG18 URL (or PERF_DATABASE_URL)")
    p_seed.add_argument("--docker-container", default=None, help="Optional Docker container running psql")
    p_seed.add_argument("--schema-file", default="", help="Optional schema SQL path (defaults to migrations/001_initial_schema.sql)")
    p_seed.add_argument("--movies", type=int, default=10000)
    p_seed.add_argument("--series", type=int, default=1000)
    p_seed.add_argument("--seasons-per-series", type=int, default=4)
    p_seed.add_argument("--episodes-per-season", type=int, default=21)
    p_seed.add_argument("--people", type=int, default=15000)
    p_seed.add_argument("--users", type=int, default=50)

    p_bench = sub.add_parser("bench", help="Measure index footprint, bulk write/VACUUM, and query latencies")
    p_bench.add_argument("--database-url", default="", help="Isolated PG18 URL (or PERF_DATABASE_URL)")
    p_bench.add_argument("--docker-container", default=None, help="Optional Docker container running psql")
    p_bench.add_argument("--warmup", type=int, default=3)
    p_bench.add_argument("--runs", type=int, default=15)
    p_bench.add_argument("--json-out", default="", help="Optional path for JSON report")

    args = parser.parse_args(argv)
    if args.command == "seed":
        return cmd_seed(args)
    return cmd_bench(args)


if __name__ == "__main__":
    raise SystemExit(main())
