#!/usr/bin/env python3
"""Repeatable scale benchmark and A/B latency comparison for Linlang vs Emby.

Supports:
1. Read-only HTTP benchmark against any Emby-compatible server (Linlang or local
   Emby 4.10.3.0) covering home, browse, deep paging, CJK search, show expand,
   item detail, and PlaybackInfo.
2. Synthetic 150k-item PostgreSQL seeding matching the target NAS library scale
   (6,600 movies, 4,100 series, ~10,000 seasons, 143,000 episodes) against an
   isolated evaluation database.

Credentials are supplied via environment variables only and never persisted.
"""

from __future__ import annotations

import argparse
import json
import os
import statistics
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from typing import Any


def http_json(
    base_url: str,
    method: str,
    path: str,
    token: str,
    body: dict[str, Any] | None = None,
    timeout: float = 30.0,
) -> tuple[int, float, int, Any]:
    url = base_url.rstrip("/") + path
    headers = {
        "Accept": "application/json",
        "X-Emby-Token": token,
        "X-Emby-Authorization": (
            f'MediaBrowser Client="LinlangBench", Device="NAS", '
            f'DeviceId="linlang-bench-01", Version="1.0", Token="{token}"'
        ),
    }
    data = None
    if body is not None:
        data = json.dumps(body).encode("utf-8")
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    t0 = time.perf_counter()
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read()
            elapsed_ms = (time.perf_counter() - t0) * 1000.0
            parsed = json.loads(raw.decode("utf-8")) if raw else None
            return resp.status, elapsed_ms, len(raw), parsed
    except urllib.error.HTTPError as err:
        raw = err.read()
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        return err.code, elapsed_ms, len(raw), raw.decode("utf-8", errors="replace")[:200]


def authenticate(base_url: str, username: str, password: str) -> tuple[str, str]:
    url = base_url.rstrip("/") + "/Users/AuthenticateByName"
    payload = json.dumps({"Username": username, "Pw": password}).encode("utf-8")
    req = urllib.request.Request(
        url,
        data=payload,
        method="POST",
        headers={
            "Content-Type": "application/json",
            "Accept": "application/json",
            "X-Emby-Authorization": (
                'MediaBrowser Client="LinlangBench", Device="NAS", '
                'DeviceId="linlang-bench-01", Version="1.0"'
            ),
        },
    )
    with urllib.request.urlopen(req, timeout=15) as resp:
        data = json.loads(resp.read().decode("utf-8"))
    return data["AccessToken"], data["User"]["Id"]


def resolve_user_id(base_url: str, token: str, explicit_user_id: str | None) -> str:
    if explicit_user_id:
        return explicit_user_id
    status, _, _, users = http_json(base_url, "GET", "/Users", token)
    if status == 200 and isinstance(users, list) and users:
        return str(users[0]["Id"])
    raise RuntimeError(f"Cannot resolve user ID from /Users (status={status})")


def percentile(values: list[float], p: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    idx = min(len(ordered) - 1, max(0, int(round((len(ordered) - 1) * p))))
    return ordered[idx]


def run_benchmark(args: argparse.Namespace) -> int:
    base_url = args.url
    token = args.api_key or os.environ.get("BENCH_API_KEY", "")
    user_id = args.user_id or os.environ.get("BENCH_USER_ID", "")
    if not token:
        username = args.username or os.environ.get("BENCH_USERNAME", "")
        password = args.password or os.environ.get("BENCH_PASSWORD", "")
        if not username:
            print("ERROR: provide --api-key / BENCH_API_KEY or --username", file=sys.stderr)
            return 2
        token, auth_uid = authenticate(base_url, username, password)
        if not user_id:
            user_id = auth_uid
    user_id = resolve_user_id(base_url, token, user_id or None)

    _, _, _, sys_info = http_json(base_url, "GET", "/System/Info/Public", token)
    _, _, _, counts = http_json(base_url, "GET", "/Items/Counts", token)
    print(f"Target: {base_url} | Server={sys_info.get('ServerName')} Version={sys_info.get('Version')}")
    print(f"Counts: {json.dumps(counts, ensure_ascii=False)}")

    # Discover a real Movie and a real Series (preferring one with many episodes) for detail/expand/playback tests
    _, _, _, movies_resp = http_json(
        base_url,
        "GET",
        f"/Users/{user_id}/Items?Recursive=true&IncludeItemTypes=Movie&SortBy=DateCreated&SortOrder=Descending&Limit=5",
        token,
    )
    movie_id = None
    if isinstance(movies_resp, dict) and movies_resp.get("Items"):
        movie_id = str(movies_resp["Items"][0]["Id"])

    _, _, _, series_resp = http_json(
        base_url,
        "GET",
        f"/Users/{user_id}/Items?Recursive=true&IncludeItemTypes=Series&SortBy=DateCreated&SortOrder=Descending&Limit=10",
        token,
    )
    series_id = None
    if isinstance(series_resp, dict) and series_resp.get("Items"):
        series_id = str(series_resp["Items"][0]["Id"])

    search_term = urllib.parse.quote(args.search_term)
    cases: list[tuple[str, str, str, dict[str, Any] | None]] = [
        ("Views (Home)", "GET", f"/Users/{user_id}/Views", None),
        ("Resume (20)", "GET", f"/Users/{user_id}/Items/Resume?Limit=20&Recursive=true&MediaTypes=Video", None),
        ("NextUp (20)", "GET", f"/Shows/NextUp?UserId={user_id}&Limit=20", None),
        ("Latest (20)", "GET", f"/Users/{user_id}/Items/Latest?Limit=20", None),
        (
            "Movies page 1 (50)",
            "GET",
            f"/Users/{user_id}/Items?Recursive=true&IncludeItemTypes=Movie&SortBy=DateCreated&SortOrder=Descending&Limit=50&Fields=Overview,Genres,ProviderIds",
            None,
        ),
        (
            "Movies deep OFFSET=3000 (50)",
            "GET",
            f"/Users/{user_id}/Items?Recursive=true&IncludeItemTypes=Movie&SortBy=SortName&SortOrder=Ascending&StartIndex=3000&Limit=50",
            None,
        ),
        (
            "Movies no-count (50)",
            "GET",
            f"/Users/{user_id}/Items?Recursive=true&IncludeItemTypes=Movie&SortBy=DateCreated&SortOrder=Descending&Limit=50&EnableTotalRecordCount=false",
            None,
        ),
        (
            "Series page 1 (50)",
            "GET",
            f"/Users/{user_id}/Items?Recursive=true&IncludeItemTypes=Series&SortBy=DateCreated&SortOrder=Descending&Limit=50",
            None,
        ),
        (
            f"CJK search ({args.search_term})",
            "GET",
            f"/Users/{user_id}/Items?Recursive=true&IncludeItemTypes=Movie,Series&SearchTerm={search_term}&Limit=30",
            None,
        ),
    ]
    if series_id:
        cases.append(("Series Seasons", "GET", f"/Shows/{series_id}/Seasons?UserId={user_id}", None))
        cases.append(
            (
                "Series Episodes",
                "GET",
                f"/Shows/{series_id}/Episodes?UserId={user_id}&Fields=Overview,MediaSources",
                None,
            )
        )
    if movie_id:
        cases.append(("Movie Detail", "GET", f"/Users/{user_id}/Items/{movie_id}", None))
        cases.append(
            (
                "PlaybackInfo (POST)",
                "POST",
                f"/Items/{movie_id}/PlaybackInfo?UserId={user_id}",
                {"UserId": user_id, "EnableDirectPlay": True, "EnableDirectStream": True},
            )
        )

    print(
        f"\n{'Case':34s} {'Code':>4s} {'Bytes':>8s} {'Min':>7s} {'P50':>7s} {'P95':>7s} {'Max':>7s}  (ms, n={args.runs})"
    )
    print("-" * 88)
    summary = []
    for name, method, path, body in cases:
        # Warmup
        for _ in range(args.warmup):
            http_json(base_url, method, path, token, body)
        times: list[float] = []
        last_status = 0
        last_bytes = 0
        errors = 0
        for _ in range(args.runs):
            status, ms, nbytes, _ = http_json(base_url, method, path, token, body)
            last_status = status
            last_bytes = nbytes
            if status >= 400:
                errors += 1
            times.append(ms)
        p50 = statistics.median(times)
        p95 = percentile(times, 0.95)
        tmin = min(times)
        tmax = max(times)
        code_str = f"{last_status}" if errors == 0 else f"{last_status}!"
        print(
            f"{name:34s} {code_str:>4s} {last_bytes:8d} {tmin:7.1f} {p50:7.1f} {p95:7.1f} {tmax:7.1f}"
        )
        summary.append(
            {
                "case": name,
                "status": last_status,
                "errors": errors,
                "bytes": last_bytes,
                "min_ms": round(tmin, 2),
                "p50_ms": round(p50, 2),
                "p95_ms": round(p95, 2),
                "max_ms": round(tmax, 2),
            }
        )

    if args.json_out:
        with open(args.json_out, "w", encoding="utf-8") as f:
            json.dump(
                {"target": base_url, "server": sys_info, "counts": counts, "results": summary},
                f,
                ensure_ascii=False,
                indent=2,
            )
        print(f"\nSaved JSON report to {args.json_out}")
    return 0


SEED_SQL_TEMPLATE = r"""
\set ON_ERROR_STOP on
BEGIN;

-- Clear existing synthetic benchmark state and libraries if re-running
-- so orphaned provisional `entity:{uuid}` user_item_data keys do not accumulate.
DELETE FROM user_item_data
WHERE data_key IN (
    SELECT e.user_data_key
    FROM media_entities e
    JOIN libraries l ON l.id = e.library_id
    WHERE l.name IN ('Eval 电影库', 'Eval 剧集库')
);
DELETE FROM libraries WHERE name IN ('Eval 电影库', 'Eval 剧集库');

WITH movie_lib AS (
    INSERT INTO libraries (name, type, paths, options)
    VALUES ('Eval 电影库', 'movies', '["/eval-media/movies"]'::jsonb, '{"LinlangExtractMediaInfoDuringLibraryScan": false}'::jsonb)
    RETURNING id
),
tv_lib AS (
    INSERT INTO libraries (name, type, paths, options)
    VALUES ('Eval 剧集库', 'tvshows', '["/eval-media/tv"]'::jsonb, '{"LinlangExtractMediaInfoDuringLibraryScan": false}'::jsonb)
    RETURNING id
),
-- 1) Seed {movies} Movies (entity + presentation + version)
movie_seed AS (
    SELECT
        gen_random_uuid() AS entity_id,
        gen_random_uuid() AS presentation_id,
        gen_random_uuid() AS version_id,
        (SELECT id FROM movie_lib) AS library_id,
        i,
        CASE (i % 10)
            WHEN 0 THEN '星际穿越 测试电影 ' || i
            WHEN 1 THEN '流浪地球 特别版 ' || i
            WHEN 2 THEN '霸王别姬 典藏 ' || i
            WHEN 3 THEN '长安三万里 纪念 ' || i
            WHEN 4 THEN '黑客帝国 重制 ' || i
            WHEN 5 THEN '盗梦空间 导演剪辑 ' || i
            WHEN 6 THEN '无间道 经典 ' || i
            WHEN 7 THEN '让子弹飞 高清 ' || i
            WHEN 8 THEN '千与千寻 蓝光 ' || i
            ELSE '复仇者联盟 系列 ' || i
        END AS title,
        1985 + (i % 42) AS prod_year,
        NOW() - ((i % 730) || ' days')::interval - ((i % 86400) || ' seconds')::interval AS created_at
    FROM generate_series(1, {movies}) AS s(i)
),
ins_movie_entities AS (
    INSERT INTO media_entities (
        id, name, original_title, sort_name, type, production_year,
        community_rating, official_rating, date_created, date_modified,
        premiere_date, is_folder, library_id, overview,
        provider_ids, image_tags, backdrop_image_tags, people, genres, studios, tags,
        external_urls, remote_trailers, locked_fields, extra_data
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
        '用于 15 万级性能基线评估的电影简介 ' || i,
        jsonb_build_object('Tmdb', (100000 + i)::text),
        '{}'::jsonb, '[]'::jsonb, '[]'::jsonb,
        CASE (i % 3) WHEN 0 THEN '["科幻","剧情"]'::jsonb WHEN 1 THEN '["动作","悬疑"]'::jsonb ELSE '["动画","冒险"]'::jsonb END,
        '[{"Name":"Eval Studio"}]'::jsonb,
        '[]'::jsonb, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb, '{}'::jsonb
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
        media_sources, media_streams, chapters, extra_data
    )
    SELECT
        version_id, entity_id, presentation_id, library_id,
        '/eval-media/movies/' || title || ' (' || prod_year || ')/movie-' || i || '.mkv',
        FALSE,
        created_at, created_at,
        (72000000000::bigint + (i % 3600) * 10000000::bigint),
        'hevc', 'aac', 3840, 2160, 23.976::real, 'mkv',
        (8000000000::bigint + (i % 5000) * 1000000::bigint),
        jsonb_build_array(jsonb_build_object(
            'Protocol', 'File',
            'Type', 'Default',
            'Container', 'mkv',
            'Size', 8000000000::bigint,
            'Bitrate', 12000000,
            'RunTimeTicks', 72000000000::bigint,
            'SupportsDirectPlay', true,
            'SupportsDirectStream', true,
            'SupportsTranscoding', true
        )),
        '[{"Index":0,"Type":"Video","Codec":"hevc","Width":3840,"Height":2160,"BitRate":12000000},{"Index":1,"Type":"Audio","Codec":"aac","Channels":6,"Language":"chi","IsDefault":true},{"Index":2,"Type":"Subtitle","Codec":"srt","Language":"chi","IsDefault":true}]'::jsonb,
        '[]'::jsonb, '{}'::jsonb
    FROM movie_seed
),
-- 2) Seed {series} Series
series_seed AS (
    SELECT
        gen_random_uuid() AS entity_id,
        gen_random_uuid() AS presentation_id,
        gen_random_uuid() AS version_id,
        (SELECT id FROM tv_lib) AS library_id,
        i,
        CASE (i % 10)
            WHEN 0 THEN '三体 电视剧 ' || i
            WHEN 1 THEN '漫长的季节 ' || i
            WHEN 2 THEN '庆余年 剧集 ' || i
            WHEN 3 THEN '绝命毒师 剧集 ' || i
            WHEN 4 THEN '权力的游戏 ' || i
            WHEN 5 THEN '繁花 剧集 ' || i
            WHEN 6 THEN '狂飙 剧集 ' || i
            WHEN 7 THEN '进击的巨人 ' || i
            WHEN 8 THEN '怪奇物语 ' || i
            ELSE '黑镜 系列 ' || i
        END AS title,
        2000 + (i % 27) AS prod_year,
        NOW() - ((i % 730) || ' days')::interval AS created_at,
        -- Distribute episodes so total ~= {episodes}; first 5 series get 120 eps each for heavy expand testing
        CASE WHEN i <= 5 THEN 3 ELSE (1 + (i % 3)) END AS num_seasons
    FROM generate_series(1, {series}) AS s(i)
),
ins_series_entities AS (
    INSERT INTO media_entities (
        id, name, original_title, sort_name, type, production_year,
        community_rating, official_rating, date_created, date_modified,
        premiere_date, is_folder, library_id, overview,
        provider_ids, image_tags, backdrop_image_tags, people, genres, studios, tags,
        external_urls, remote_trailers, locked_fields, extra_data
    )
    SELECT
        entity_id, title, 'Original Series ' || i, lower(title), 'Series', prod_year,
        (6.0 + (i % 38) * 0.1)::real, 'TV-14', created_at, created_at,
        make_timestamptz(prod_year, 1 + (i % 12), 1, 0, 0, 0, 'UTC'),
        TRUE, library_id, '剧集简介 ' || i,
        jsonb_build_object('Tmdb', (200000 + i)::text),
        '{}'::jsonb, '[]'::jsonb, '[]'::jsonb, '["剧情","悬疑"]'::jsonb,
        '[]'::jsonb, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb, '{}'::jsonb
    FROM series_seed
),
ins_series_presentations AS (
    INSERT INTO media_presentations (id, entity_id, library_id, date_created, date_modified)
    SELECT presentation_id, entity_id, library_id, created_at, created_at FROM series_seed
),
ins_series_versions AS (
    INSERT INTO media_versions (
        id, entity_id, presentation_id, library_id, is_synthetic,
        date_created, date_modified, media_sources, media_streams, chapters, extra_data
    )
    SELECT version_id, entity_id, presentation_id, library_id, TRUE,
           created_at, created_at, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb, '{}'::jsonb
    FROM series_seed
),
-- 3) Seasons
season_seed AS (
    SELECT
        gen_random_uuid() AS entity_id,
        gen_random_uuid() AS presentation_id,
        gen_random_uuid() AS version_id,
        ss.library_id,
        ss.i AS series_idx,
        ss.version_id AS series_version_id,
        ss.title AS series_title,
        ss.created_at,
        sn AS season_num,
        CASE
            WHEN ss.i <= 5 THEN 40
            ELSE GREATEST(1, ROUND(({episodes} - 600)::numeric / (SELECT SUM(num_seasons) FROM series_seed WHERE i > 5))::int)
        END AS eps_in_season
    FROM series_seed ss
    CROSS JOIN LATERAL generate_series(1, ss.num_seasons) AS gs(sn)
),
ins_season_entities AS (
    INSERT INTO media_entities (
        id, name, sort_name, type, parent_id, series_id, index_number,
        date_created, date_modified, is_folder, library_id,
        provider_ids, image_tags, backdrop_image_tags, people, genres, studios, tags,
        external_urls, remote_trailers, locked_fields, extra_data
    )
    SELECT
        entity_id,
        '第 ' || season_num || ' 季',
        lpad(season_num::text, 4, '0'),
        'Season',
        series_version_id,
        series_version_id,
        season_num,
        created_at, created_at, TRUE, library_id,
        '{}'::jsonb, '{}'::jsonb, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb,
        '[]'::jsonb, '[]'::jsonb, '[]'::jsonb,
        jsonb_build_object('SeriesName', series_title, 'SeasonName', '第 ' || season_num || ' 季')
    FROM season_seed
),
ins_season_presentations AS (
    INSERT INTO media_presentations (id, entity_id, library_id, date_created, date_modified)
    SELECT presentation_id, entity_id, library_id, created_at, created_at FROM season_seed
),
ins_season_versions AS (
    INSERT INTO media_versions (
        id, entity_id, presentation_id, library_id, is_synthetic,
        date_created, date_modified, media_sources, media_streams, chapters, extra_data
    )
    SELECT version_id, entity_id, presentation_id, library_id, TRUE,
           created_at, created_at, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb, '{}'::jsonb
    FROM season_seed
),
-- 4) Episodes (~143,000)
ep_seed AS (
    SELECT
        gen_random_uuid() AS entity_id,
        gen_random_uuid() AS presentation_id,
        gen_random_uuid() AS version_id,
        se.library_id,
        se.series_idx,
        se.series_version_id,
        se.version_id AS season_version_id,
        se.series_title,
        se.season_num,
        ep AS ep_num,
        se.created_at + (ep || ' hours')::interval AS created_at
    FROM season_seed se
    CROSS JOIN LATERAL generate_series(1, se.eps_in_season) AS ge(ep)
),
ins_ep_entities AS (
    INSERT INTO media_entities (
        id, name, sort_name, type, parent_id, series_id, season_id,
        index_number, parent_index_number, date_created, date_modified,
        is_folder, library_id, overview,
        provider_ids, image_tags, backdrop_image_tags, people, genres, studios, tags,
        external_urls, remote_trailers, locked_fields, extra_data
    )
    SELECT
        entity_id,
        '第 ' || ep_num || ' 集',
        lpad(season_num::text, 3, '0') || '-' || lpad(ep_num::text, 4, '0'),
        'Episode',
        season_version_id,
        series_version_id,
        season_version_id,
        ep_num,
        season_num,
        created_at, created_at,
        FALSE, library_id,
        '单集简介 S' || season_num || 'E' || ep_num,
        '{}'::jsonb, '{}'::jsonb, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb,
        '[]'::jsonb, '[]'::jsonb, '[]'::jsonb,
        jsonb_build_object('SeriesName', series_title, 'SeasonName', '第 ' || season_num || ' 季')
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
        media_sources, media_streams, chapters, extra_data
    )
    SELECT
        version_id, entity_id, presentation_id, library_id,
        '/eval-media/tv/' || series_title || '/Season ' || season_num || '/S' || lpad(season_num::text, 2, '0') || 'E' || lpad(ep_num::text, 2, '0') || '.mkv',
        FALSE,
        created_at, created_at,
        27000000000::bigint,
        'hevc', 'aac', 1920, 1080, 24.0::real, 'mkv', 1800000000::bigint,
        '[{"Protocol":"File","Type":"Default","Container":"mkv","Size":1800000000,"Bitrate":5000000,"RunTimeTicks":27000000000,"SupportsDirectPlay":true,"SupportsDirectStream":true,"SupportsTranscoding":true}]'::jsonb,
        '[{"Index":0,"Type":"Video","Codec":"hevc","Width":1920,"Height":1080,"BitRate":5000000},{"Index":1,"Type":"Audio","Codec":"aac","Channels":2,"Language":"chi","IsDefault":true}]'::jsonb,
        '[]'::jsonb, '{}'::jsonb
    FROM ep_seed
)
SELECT
    (SELECT COUNT(*) FROM movie_seed) AS movies_seeded,
    (SELECT COUNT(*) FROM series_seed) AS series_seeded,
    (SELECT COUNT(*) FROM season_seed) AS seasons_seeded,
    (SELECT COUNT(*) FROM ep_seed) AS episodes_seeded;

-- Ensure denormalized media_versions.entity_type is populated even though
-- entities and versions were inserted inside one CTE snapshot.
UPDATE media_versions v
   SET entity_type = e.type
  FROM media_entities e
 WHERE e.id = v.entity_id
   AND v.entity_type IS DISTINCT FROM e.type;

-- Refresh library_item_counts cache table
DELETE FROM library_item_counts;
INSERT INTO library_item_counts (library_id, item_type, item_count)
SELECT
    e.library_id,
    e.type,
    COUNT(DISTINCT CASE WHEN e.type IN ('Movie', 'Episode') THEN e.id ELSE v.id END)
FROM media_versions v
JOIN media_entities e ON e.id = v.entity_id
GROUP BY e.library_id, e.type;

-- Seed 60 resume/played rows for the first user so Resume & NextUp are realistic
WITH first_user AS (
    SELECT id FROM users ORDER BY created_at ASC LIMIT 1
),
sample_movies AS (
    SELECT e.user_data_key AS data_key, ROW_NUMBER() OVER (ORDER BY e.date_created DESC) AS rn
    FROM media_entities e
    WHERE e.type = 'Movie' AND e.primary_version_id IS NOT NULL LIMIT 20
),
sample_eps AS (
    SELECT DISTINCT ON (e.series_id) e.user_data_key AS data_key, ROW_NUMBER() OVER (ORDER BY e.series_id) AS rn
    FROM media_entities e
    WHERE e.type = 'Episode' AND e.parent_index_number = 1 AND e.index_number = 1 AND e.primary_version_id IS NOT NULL
    LIMIT 40
)
INSERT INTO user_item_data (user_id, data_key, playback_position_ticks, play_count, is_favorite, played, last_played_date, playback_position_updated_at)
SELECT u.id, m.data_key, 18000000000::bigint, 1, (m.rn % 3 = 0), FALSE, NOW() - (m.rn || ' hours')::interval, NOW()
FROM first_user u CROSS JOIN sample_movies m
UNION ALL
SELECT u.id, e.data_key, 0, 1, FALSE, TRUE, NOW() - (e.rn || ' hours')::interval, NOW()
FROM first_user u CROSS JOIN sample_eps e
ON CONFLICT (user_id, data_key) DO NOTHING;

COMMIT;
ANALYZE;
"""


def render_seed_sql(movies: int, series: int, episodes: int) -> str:
    return (
        SEED_SQL_TEMPLATE.replace("{movies}", str(movies))
        .replace("{series}", str(series))
        .replace("{episodes}", str(episodes))
    )


def run_seed_pg(args: argparse.Namespace) -> int:
    sql = render_seed_sql(args.movies, args.series, args.episodes)
    t0 = time.perf_counter()
    proc = subprocess.run(
        ["psql", args.database_url],
        input=sql,
        text=True,
        capture_output=True,
    )
    elapsed = time.perf_counter() - t0
    print(proc.stdout)
    if proc.returncode != 0:
        print(proc.stderr, file=sys.stderr)
        return proc.returncode
    print(f"Seeded evaluation database in {elapsed:.1f}s")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description="Linlang vs Emby scale benchmark tool")
    sub = parser.add_subparsers(dest="mode", required=True)

    p_bench = sub.add_parser("bench", help="Run read-only HTTP latency benchmark")
    p_bench.add_argument("--url", required=True, help="Server base URL (e.g. http://127.0.0.1:18096)")
    p_bench.add_argument("--api-key", default="", help="Emby API key (or env BENCH_API_KEY)")
    p_bench.add_argument("--username", default="", help="Username (or env BENCH_USERNAME)")
    p_bench.add_argument("--password", default="", help="Password (or env BENCH_PASSWORD)")
    p_bench.add_argument("--user-id", default="", help="Explicit UserId (optional)")
    p_bench.add_argument("--search-term", default="三体", help="CJK search term")
    p_bench.add_argument("--warmup", type=int, default=2, help="Warmup requests per case")
    p_bench.add_argument("--runs", type=int, default=15, help="Measured requests per case")
    p_bench.add_argument("--json-out", default="", help="Optional JSON report path")

    p_seed = sub.add_parser("seed-pg", help="Seed 150k-item synthetic catalogue into isolated PG")
    p_seed.add_argument("--database-url", required=True, help="Isolated PostgreSQL URL")
    p_seed.add_argument("--movies", type=int, default=6600)
    p_seed.add_argument("--series", type=int, default=4100)
    p_seed.add_argument("--episodes", type=int, default=143000)

    args = parser.parse_args()
    if args.mode == "bench":
        return run_benchmark(args)
    return run_seed_pg(args)


if __name__ == "__main__":
    raise SystemExit(main())
