#!/usr/bin/env python3
"""Evidence-driven PostgreSQL 18 index audit and transactional --simulate-drop tool.

Verifies every corpus query anchor against the live repository source files so
the audit corpus cannot drift silently from `emby-db`, maps every index on the
core media tables to the queries that hit it via `EXPLAIN (FORMAT JSON)`, flags
zero-hit and structural left-prefix candidates, and supports zero-cost
transactional `--simulate-drop` (`BEGIN; DROP INDEX ...; EXPLAIN ...; ROLLBACK;`).
"""

from __future__ import annotations

import argparse
import dataclasses
import json
import os
import pathlib
import re
import subprocess
import sys
import urllib.parse
from typing import Any

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
TARGET_TABLES = ("media_entities", "media_versions", "people", "person_credits")
PROTECTED_DB_NAMES = frozenset(
    {"linlang", "linlang_test", "linlang_ci_test", "linger", "linger_test", "linger_live_test", "postgres"}
)
BENCH_DB_NAME_RE = re.compile(r"^(?:linlang_)?perf_bench(?:_[a-z0-9_]+)?$")


@dataclasses.dataclass(frozen=True)
class CorpusEntry:
    name: str
    source_file: str
    sql_anchor: str
    sql: str


@dataclasses.dataclass(frozen=True)
class IndexMeta:
    table: str
    name: str
    access_method: str
    is_unique: bool
    columns: tuple[str, ...]
    predicate: str | None
    indexdef: str
    size_bytes: int = 0


def validate_database_url(database_url: str, allow_readonly_protected: bool = True) -> str:
    url = (database_url or "").strip()
    if not url:
        raise ValueError("Database URL is required (--database-url or PERF_DATABASE_URL)")
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme not in ("postgres", "postgresql"):
        raise ValueError(f"Unsupported database URL scheme: {parsed.scheme!r}")
    if "%" in parsed.path:
        raise ValueError("Refusing percent-encoded database path in URL")
    query_params = {k.lower() for k in urllib.parse.parse_qs(parsed.query, keep_blank_values=True)}
    if "dbname" in query_params or "service" in query_params:
        raise ValueError("Refusing libpq dbname/service query override in URL")
    db_name = parsed.path.lstrip("/").strip()
    if not db_name:
        raise ValueError("Database URL must specify a non-empty database name")
    if not allow_readonly_protected and (
        db_name.lower() in PROTECTED_DB_NAMES or not BENCH_DB_NAME_RE.fullmatch(db_name)
    ):
        raise ValueError(
            f"Refusing --simulate-drop against non-benchmark database {db_name!r} "
            "(database name must match ^(?:linlang_)?perf_bench(?:_[a-z0-9_]+)?$)"
        )
    return url


def build_psql_cmd(database_url: str, docker_container: str | None) -> list[str]:
    base = ["psql", "-v", "ON_ERROR_STOP=1", "-X", "-q", "-t", "-A", database_url]
    if docker_container:
        return ["docker", "exec", "-i", docker_container, *base]
    return base


def run_psql(database_url: str, sql: str, docker_container: str | None = None) -> str:
    cmd = build_psql_cmd(database_url, docker_container)
    proc = subprocess.run(cmd, input=sql, text=True, capture_output=True)
    if proc.returncode != 0:
        raise RuntimeError(
            f"psql failed (exit {proc.returncode}):\nSTDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
        )
    return proc.stdout


def verify_anchors(repo_root: pathlib.Path, corpus: list[CorpusEntry]) -> list[str]:
    errors: list[str] = []
    cache: dict[pathlib.Path, str] = {}
    for entry in corpus:
        path = repo_root / entry.source_file
        if not path.exists():
            errors.append(f"[{entry.name}] missing source file: {entry.source_file}")
            continue
        if path not in cache:
            cache[path] = path.read_text(encoding="utf-8")
        if entry.sql_anchor not in cache[path]:
            errors.append(
                f"[{entry.name}] stale SQL anchor in {entry.source_file}: {entry.sql_anchor!r}"
            )
    return errors


def extract_plan_scans(plan_json: dict[str, Any]) -> dict[str, Any]:
    indexes: list[str] = []
    seq_scans: list[str] = []
    root = plan_json.get("Plan", plan_json)
    total_cost = float(root.get("Total Cost", 0.0))

    def walk(node: dict[str, Any]) -> None:
        node_type = node.get("Node Type", "")
        idx_name = node.get("Index Name")
        if idx_name and idx_name not in indexes:
            indexes.append(idx_name)
        if node_type == "Seq Scan":
            rel = node.get("Relation Name", "unknown")
            if rel not in seq_scans:
                seq_scans.append(rel)
        for child in node.get("Plans", []):
            walk(child)

    walk(root)
    return {"indexes": indexes, "seq_scans": seq_scans, "total_cost": total_cost}


def _normalize_pred(pred: str | None) -> str:
    if not pred:
        return ""
    return re.sub(r"\s+", " ", pred.strip()).strip("()")


def _predicate_compatible(narrower: IndexMeta, wider: IndexMeta) -> bool:
    """Return True if `wider`'s predicate covers every non-null lookup of `narrower`.

    Conservatively allows:
    - exact same predicate (including both unpredicated)
    - `narrower` unpredicated on single leading col `c` and `wider` predicated strictly on `(c IS NOT NULL)`
      (since equality / FK checks `WHERE c = $1` imply `c IS NOT NULL`).
    Rejects any partial index with extra filters like `type = 'Episode'`.
    """
    n_pred = _normalize_pred(narrower.predicate)
    w_pred = _normalize_pred(wider.predicate)
    if n_pred == w_pred:
        return True
    if not w_pred:
        return True
    if not n_pred and narrower.columns:
        lead = narrower.columns[0].split()[0].lower()
        if w_pred.lower() == f"{lead} is not null":
            return True
    return False


def find_left_prefix_duplicates(indexes: list[IndexMeta]) -> list[tuple[str, str]]:
    duplicates: list[tuple[str, str]] = []
    by_table: dict[str, list[IndexMeta]] = {}
    for idx in indexes:
        by_table.setdefault(idx.table, []).append(idx)

    for table_indexes in by_table.values():
        btrees = [i for i in table_indexes if i.access_method == "btree"]
        for narrow in btrees:
            if narrow.is_unique or not narrow.columns:
                continue
            for wide in btrees:
                if narrow.name == wide.name:
                    continue
                if len(wide.columns) < len(narrow.columns):
                    continue
                if len(wide.columns) == len(narrow.columns) and narrow.name >= wide.name:
                    continue
                if wide.columns[: len(narrow.columns)] == narrow.columns and _predicate_compatible(
                    narrow, wide
                ):
                    duplicates.append((narrow.name, wide.name))
    return sorted(set(duplicates))


def diff_simulation(
    baseline: dict[str, dict[str, Any]],
    simulated: dict[str, dict[str, Any]],
    cost_ratio_threshold: float = 2.0,
) -> list[dict[str, Any]]:
    target_set = set(TARGET_TABLES)
    diffs: list[dict[str, Any]] = []
    for name, base in baseline.items():
        sim = simulated[name]
        base_seqs = set(base.get("seq_scans", [])) & target_set
        sim_seqs = set(sim.get("seq_scans", [])) & target_set
        new_seqs = sorted(sim_seqs - base_seqs)
        base_cost = max(float(base.get("total_cost", 0.0)), 0.001)
        sim_cost = float(sim.get("total_cost", 0.0))
        ratio = sim_cost / base_cost

        if new_seqs:
            status = "REGRESSION"
        elif ratio > cost_ratio_threshold:
            status = "COST_REGRESSION"
        else:
            status = "OK"

        diffs.append(
            {
                "name": name,
                "status": status,
                "base_indexes": base.get("indexes", []),
                "sim_indexes": sim.get("indexes", []),
                "new_seq_scans": new_seqs,
                "base_cost": round(base_cost, 2),
                "sim_cost": round(sim_cost, 2),
                "cost_ratio": round(ratio, 2),
            }
        )
    return diffs


def parse_index_columns(indexdef: str) -> tuple[str, ...]:
    match = re.search(r"USING\s+\w+\s*\((.+?)\)(?:\s+INCLUDE|\s+WITH|\s+TABLESPACE|\s+WHERE|$)", indexdef)
    if not match:
        return ()
    body = match.group(1)
    cols: list[str] = []
    depth = 0
    buf: list[str] = []
    for ch in body:
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
        if ch == "," and depth == 0:
            cols.append("".join(buf).strip())
            buf = []
        else:
            buf.append(ch)
    if buf:
        cols.append("".join(buf).strip())
    return tuple(cols)


def parse_index_predicate(indexdef: str) -> str | None:
    idx = indexdef.rfind(" WHERE ")
    if idx == -1:
        return None
    return indexdef[idx + len(" WHERE ") :].strip()


# Curated corpus of real emby-db queries + FK delete checks.
# Placeholders: {movie_lib}, {tv_lib}, {movie_ver}, {series_ver}, {season_ver},
# {movie_path}, {user_id}, {person_key}, {person_name}, {emby_server}, {emby_item}
CORPUS: list[CorpusEntry] = [
    CorpusEntry(
        name="catalog_browse_date_created",
        source_file="crates/emby-db/src/repo/items/query.rs",
        sql_anchor="item_query_is_catalog_only",
        sql="""
            SELECT version.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.type IN ('Movie', 'Series')
              AND media_items.primary_version_id IS NOT NULL
            ORDER BY media_items.date_created DESC NULLS LAST, media_items.id DESC
            LIMIT 50
        """,
    ),
    CorpusEntry(
        name="catalog_browse_type_created",
        source_file="crates/emby-db/src/repo/items/query.rs",
        sql_anchor="item_query_is_catalog_only",
        sql="""
            SELECT version.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.type = 'Movie'
              AND media_items.primary_version_id IS NOT NULL
            ORDER BY media_items.date_created DESC NULLS LAST, media_items.id DESC
            LIMIT 50
        """,
    ),
    CorpusEntry(
        name="catalog_browse_type_sort_name",
        source_file="crates/emby-db/src/repo/items/query.rs",
        sql_anchor="item_query_is_catalog_only",
        sql="""
            SELECT version.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.type = 'Movie'
              AND media_items.primary_version_id IS NOT NULL
            ORDER BY media_items.sort_name ASC, media_items.id ASC
            LIMIT 50
        """,
    ),
    CorpusEntry(
        name="library_movies_created",
        source_file="crates/emby-db/src/repo/items/query.rs",
        sql_anchor="media_items.library_id",
        sql="""
            SELECT version.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.library_id = {movie_lib}
              AND media_items.type = 'Movie'
              AND media_items.primary_version_id IS NOT NULL
            ORDER BY media_items.date_created DESC, media_items.id DESC
            LIMIT 50
        """,
    ),
    CorpusEntry(
        name="library_movies_premiere_date",
        source_file="crates/emby-db/src/repo/items/query.rs",
        sql_anchor="media_items.library_id",
        sql="""
            SELECT version.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.library_id = {movie_lib}
              AND media_items.type = 'Movie'
              AND media_items.primary_version_id IS NOT NULL
            ORDER BY media_items.premiere_date DESC NULLS LAST, media_items.id DESC
            LIMIT 50
        """,
    ),
    CorpusEntry(
        name="library_movies_sort_name_ascii",
        source_file="crates/emby-db/src/repo/items/query.rs",
        sql_anchor="media_items.library_id",
        sql="""
            SELECT version.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.library_id = {movie_lib}
              AND media_items.type = 'Movie'
              AND media_items.primary_version_id IS NOT NULL
            ORDER BY media_items.sort_name ASC, media_items.id ASC
            LIMIT 50
        """,
    ),
    CorpusEntry(
        name="library_movies_pinyin_sort",
        source_file="crates/emby-db/src/repo/items/query.rs",
        sql_anchor="media_items.pinyin_sort_name",
        sql="""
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
    CorpusEntry(
        name="search_catalog_chinese",
        source_file="crates/emby-db/src/repo/items/query.rs",
        sql_anchor="linlang_search_bigrams(search_entity.search_text)",
        sql="""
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
        """,
    ),
    CorpusEntry(
        name="search_global_search_text",
        source_file="crates/emby-db/src/repo/items/query.rs",
        sql_anchor="linlang_search_bigrams(search_entity.search_text)",
        sql="""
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
        """,
    ),
    CorpusEntry(
        name="parent_children_sorted",
        source_file="crates/emby-db/src/repo/items/query.rs",
        sql_anchor="media_items.parent_id",
        sql="""
            SELECT version.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.parent_id = {series_ver}
            ORDER BY media_items.sort_name ASC, media_items.id ASC
        """,
    ),
    CorpusEntry(
        name="series_seasons_lookup",
        source_file="crates/emby-db/src/repo/items/query.rs",
        sql_anchor="media_items.series_id",
        sql="""
            SELECT version.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.series_id = {series_ver}
              AND media_items.type = 'Season'
            ORDER BY media_items.index_number ASC NULLS LAST, media_items.id ASC
        """,
    ),
    CorpusEntry(
        name="series_episodes_ordered",
        source_file="crates/emby-db/src/repo/items/hierarchy.rs",
        sql_anchor="FROM media_entities media_items",
        sql="""
            SELECT version.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.series_id = {series_ver}
              AND media_items.type = 'Episode'
            ORDER BY media_items.parent_index_number ASC NULLS LAST, media_items.index_number ASC NULLS LAST, media_items.sort_name ASC, media_items.id ASC
        """,
    ),
    CorpusEntry(
        name="season_episodes_created",
        source_file="crates/emby-db/src/repo/items/lookup.rs",
        sql_anchor="FROM media_entities entity",
        sql="""
            SELECT entity.id
            FROM media_entities entity
            WHERE entity.season_id = {season_ver}
              AND entity.type = 'Episode'
            ORDER BY entity.date_created DESC
        """,
    ),
    CorpusEntry(
        name="recent_episodes_catch_up",
        source_file="crates/emby-db/src/repo/items/lookup.rs",
        sql_anchor="list_recent_episodes_for_catch_up_page",
        sql="""
            SELECT entity.id, entity.primary_version_id
            FROM media_entities entity
            WHERE entity.library_id = {tv_lib}
              AND entity.type = 'Episode'
              AND entity.primary_version_id IS NOT NULL
            ORDER BY entity.date_created DESC, entity.primary_version_id DESC
            LIMIT 50
        """,
    ),
    CorpusEntry(
        name="library_episode_order",
        source_file="crates/emby-db/src/repo/items/query.rs",
        sql_anchor="media_items.parent_index_number",
        sql="""
            SELECT version.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.library_id = {tv_lib}
              AND media_items.type = 'Episode'
            ORDER BY media_items.parent_index_number, media_items.index_number, media_items.sort_name, media_items.id
            LIMIT 50
        """,
    ),
    CorpusEntry(
        name="get_similar_items_genres",
        source_file="crates/emby-db/src/repo/items/lookup.rs",
        sql_anchor="media_items.genres <> '[]'::jsonb",
        sql="""
            SELECT DISTINCT ON (media_items.id) version.id, media_items.name
            FROM media_versions version
            JOIN media_entities media_items ON media_items.id = version.entity_id
            WHERE version.id != {movie_ver}
              AND media_items.type = 'Movie'
              AND media_items.type = ANY(ARRAY['Movie'::text, 'Series'::text])
              AND jsonb_typeof(media_items.genres) = 'array'
              AND media_items.genres <> '[]'::jsonb
              AND media_items.library_id = ANY(ARRAY[{movie_lib}, {tv_lib}]::bigint[])
              AND media_items.is_folder = FALSE
              AND media_items.genres ?| ARRAY['Sci-Fi', 'Drama']::text[]
            ORDER BY media_items.id, media_items.community_rating DESC NULLS LAST, media_items.date_created DESC, version.id ASC
            LIMIT 20
        """,
    ),
    CorpusEntry(
        name="tags_filter_normalized",
        source_file="crates/emby-db/src/repo/items/query.rs",
        sql_anchor="jsonb_typeof(media_items.tags) = 'array' AND media_items.tags <> '[]'::jsonb AND linlang_normalized_text_array(media_items.tags)",
        sql="""
            SELECT version.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.library_id = {movie_lib}
              AND jsonb_typeof(media_items.tags) = 'array'
              AND media_items.tags <> '[]'::jsonb
              AND linlang_normalized_text_array(media_items.tags) ? 'classic'
            ORDER BY media_items.date_created DESC, media_items.id DESC
            LIMIT 50
        """,
    ),
    CorpusEntry(
        name="has_subtitles_true",
        source_file="crates/emby-db/src/repo/items/query.rs",
        sql_anchor="AND version.has_subtitles = TRUE",
        sql="""
            SELECT version.id, media_items.name
            FROM media_versions version
            JOIN media_entities media_items ON media_items.id = version.entity_id
            WHERE media_items.library_id = {movie_lib}
              AND media_items.type = 'Movie'
              AND version.has_subtitles = TRUE
            ORDER BY media_items.date_created DESC, media_items.id DESC
            LIMIT 50
        """,
    ),
    CorpusEntry(
        name="has_subtitles_false",
        source_file="crates/emby-db/src/repo/items/query.rs",
        sql_anchor="AND version.has_subtitles = FALSE",
        sql="""
            SELECT version.id, media_items.name
            FROM media_versions version
            JOIN media_entities media_items ON media_items.id = version.entity_id
            WHERE media_items.library_id = {movie_lib}
              AND media_items.type = 'Movie'
              AND version.has_subtitles = FALSE
            ORDER BY media_items.date_created DESC, media_items.id DESC
            LIMIT 50
        """,
    ),
    CorpusEntry(
        name="search_episode_text",
        source_file="crates/emby-db/src/repo/items/query.rs",
        sql_anchor="linlang_search_bigrams(search_entity.search_text)",
        sql="""
            SELECT media_items.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.type = 'Episode'
              AND media_items.id IN (
                  SELECT search_entity.id FROM media_entities search_entity
                  WHERE search_entity.search_text <> ''
                    AND linlang_search_bigrams(search_entity.search_text) @> linlang_search_bigrams('episode')
                    AND search_entity.search_text LIKE '%episode%' ESCAPE '\\'
              )
            ORDER BY media_items.date_created DESC, media_items.id DESC
            LIMIT 30
        """,
    ),
    CorpusEntry(
        name="search_catalog_chinese_disabled",
        source_file="crates/emby-db/src/repo/items/query.rs",
        sql_anchor="entity_search_text_sql",
        sql="""
            SELECT media_items.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.type IN ('Movie', 'Series')
              AND media_items.id IN (
                  SELECT search_entity.id FROM media_entities search_entity
                  WHERE search_entity.type IN ('Movie', 'Series') AND search_entity.primary_version_id IS NOT NULL
                    AND search_entity.search_text <> ''
                    AND linlang_search_bigrams(search_entity.search_text) @> linlang_search_bigrams('龍珠改')
                    AND LOWER(COALESCE(search_entity.name, '')) LIKE '%龍珠改%' ESCAPE '\\'
              )
            ORDER BY media_items.date_created DESC, media_items.id DESC
            LIMIT 30
        """,
    ),
    CorpusEntry(
        name="next_up_global",
        source_file="crates/emby-db/src/repo/items/hierarchy.rs",
        sql_anchor="pub async fn get_next_up_global(",
        sql="""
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
    CorpusEntry(
        name="next_up_series",
        source_file="crates/emby-db/src/repo/items/hierarchy.rs",
        sql_anchor="pub async fn get_next_up_for_series(",
        sql="""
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
    CorpusEntry(
        name="resume_page",
        source_file="crates/emby-db/src/repo/playstate.rs",
        sql_anchor="hide_from_resume = FALSE",
        sql="""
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
    CorpusEntry(
        name="taxonomy_people_search",
        source_file="crates/emby-db/src/repo/taxonomy.rs",
        sql_anchor="linlang_search_bigrams(person.search_text)",
        sql="""
            WITH matched_people AS (
                SELECT person.identity_key
                FROM people person
                WHERE person.search_text <> ''
                  AND linlang_search_bigrams(person.search_text) @> linlang_search_bigrams('周星驰')
                  AND person.search_text LIKE '%周星驰%' ESCAPE '\\'
            )
            SELECT BTRIM(credit.name)
            FROM matched_people mp
            JOIN person_credits credit
              ON credit.identity_key = mp.identity_key
             AND credit.library_id = ANY(ARRAY[{movie_lib}, {tv_lib}]::bigint[])
            JOIN media_entities media_items ON media_items.id = credit.entity_id
            WHERE media_items.type = ANY(ARRAY['Movie', 'Series']::text[])
            LIMIT 30
        """,
    ),
    CorpusEntry(
        name="scanner_path_batch",
        source_file="crates/emby-db/src/repo/items/lookup.rs",
        sql_anchor="pub async fn get_scanner_items_by_paths(",
        sql="""
            SELECT version.id, version.path
            FROM media_versions version
            WHERE version.library_id = {movie_lib}
              AND version.path = ANY(ARRAY['{movie_path}']::text[])
        """,
    ),
    CorpusEntry(
        name="provider_id_lookup",
        source_file="crates/emby-db/src/repo/items/lookup.rs",
        sql_anchor="pub async fn entity_candidates_by_providers(",
        sql="""
            SELECT entity_id
            FROM media_entity_provider_ids
            WHERE lower(provider) = 'tmdb'
              AND lower(external_id) = '100010'
        """,
    ),
    CorpusEntry(
        name="studios_filter_jsonb",
        source_file="crates/emby-db/src/repo/items/query.rs",
        sql_anchor='("studios", "s", q.studios.as_deref())',
        sql="""
            SELECT version.id, media_items.name
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            WHERE media_items.library_id = {movie_lib}
              AND media_items.type = 'Movie'
              AND EXISTS (
                  SELECT 1 FROM jsonb_array_elements(
                      CASE WHEN jsonb_typeof(media_items.studios) = 'array' THEN media_items.studios ELSE '[]'::jsonb END
                  ) AS s(value)
                  WHERE LOWER(BTRIM(COALESCE(s.value->>'Name', ''))) = ANY(ARRAY['a24']::text[])
              )
            LIMIT 50
        """,
    ),
    CorpusEntry(
        name="emby_import_lookup",
        source_file="crates/emby-db/src/repo/items/lookup.rs",
        sql_anchor="LinlangEmbyImport",
        sql="""
            SELECT e.id, e.primary_version_id
            FROM media_entities e
            WHERE e.primary_version_id IS NOT NULL
              AND (e.extra_data -> 'LinlangEmbyImport' ->> 'ServerId') = '{emby_server}'
              AND (e.extra_data -> 'LinlangEmbyImport' ->> 'ItemId') = '{emby_item}'
        """,
    ),
    CorpusEntry(
        name="versions_get_by_path_cross_library",
        source_file="crates/emby-db/src/repo/items/lookup.rs",
        sql_anchor="pub async fn get_by_path(",
        sql="""
            SELECT version.id, version.entity_id
            FROM media_versions version
            WHERE version.path = '{movie_path}'
            LIMIT 1
        """,
    ),
    CorpusEntry(
        name="versions_get_by_path_in_library",
        source_file="crates/emby-db/src/repo/items/lookup.rs",
        sql_anchor="pub async fn get_by_path_in_library(",
        sql="""
            SELECT version.id, version.entity_id
            FROM media_versions version
            WHERE version.library_id = {movie_lib}
              AND version.path = '{movie_path}'
            LIMIT 1
        """,
    ),
    CorpusEntry(
        name="versions_count_physical_in_library",
        source_file="crates/emby-db/src/repo/items/lookup.rs",
        sql_anchor="SELECT COUNT(*) FROM media_versions WHERE library_id = $1 AND path IS NOT NULL AND is_synthetic = FALSE",
        sql="""
            SELECT COUNT(*) FROM media_versions
            WHERE library_id = {movie_lib} AND path IS NOT NULL AND is_synthetic = FALSE
        """,
    ),
    CorpusEntry(
        name="versions_list_episode_intros",
        source_file="crates/emby-db/src/repo/items/lookup.rs",
        sql_anchor="pub async fn list_episode_intros(",
        sql="""
            SELECT version.entity_id, version.id
            FROM media_versions version
            WHERE version.entity_type = 'Episode'
              AND version.intro_end_ticks IS NOT NULL
        """,
    ),
    CorpusEntry(
        name="people_search_chinese",
        source_file="crates/emby-db/src/repo/people.rs",
        sql_anchor="linlang_search_bigrams(person.search_text)",
        sql="""
            SELECT person.id, person.name
            FROM people AS person
            WHERE person.search_text <> ''
              AND linlang_search_bigrams(person.search_text) @> linlang_search_bigrams('周星驰')
              AND person.search_text LIKE '%周星驰%' ESCAPE '\\'
            ORDER BY lower(person.name), person.identity_key
            LIMIT 30
        """,
    ),
    CorpusEntry(
        name="people_by_name_ci",
        source_file="crates/emby-db/src/repo/people.rs",
        sql_anchor="WHERE lower(person.name) = lower($1)",
        sql="""
            SELECT id, identity_key, name
            FROM people
            WHERE lower(name) = lower('{person_name}')
            ORDER BY identity_key
            LIMIT 1
        """,
    ),
    CorpusEntry(
        name="people_mixed_items_ascii_sort",
        source_file="crates/emby-db/src/repo/people.rs",
        sql_anchor="translate(person.name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz')",
        sql="""
            SELECT person.id, person.name
            FROM people AS person
            ORDER BY translate(person.name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz') COLLATE "C" ASC, person.identity_key ASC
            LIMIT 50
        """,
    ),
    CorpusEntry(
        name="person_credits_by_identity_and_library",
        source_file="crates/emby-db/src/repo/people.rs",
        sql_anchor="WHERE credit.identity_key = person.identity_key",
        sql="""
            SELECT credit.entity_id
            FROM person_credits AS credit
            WHERE credit.identity_key = '{person_key}'
              AND credit.library_id = ANY(ARRAY[{movie_lib}, {tv_lib}]::bigint[])
            LIMIT 50
        """,
    ),
    CorpusEntry(
        name="person_credits_by_single_library_and_identity",
        source_file="crates/emby-db/src/repo/items/query.rs",
        sql_anchor=".identity_key = ANY(",
        sql="""
            SELECT person.entity_id
            FROM person_credits AS person
            WHERE person.identity_key = ANY(ARRAY['{person_key}']::text[])
              AND person.library_id = {movie_lib}
        """,
    ),
    CorpusEntry(
        name="person_credits_by_name_and_library",
        source_file="crates/emby-db/src/repo/items/query.rs",
        sql_anchor=".name) = ANY(",
        sql="""
            SELECT person.entity_id
            FROM person_credits AS person
            WHERE LOWER(person.name) = ANY(ARRAY[LOWER('{person_name}')]::text[])
              AND person.library_id = {movie_lib}
        """,
    ),
    CorpusEntry(
        name="person_credits_by_name_global",
        source_file="crates/emby-db/src/repo/items/query.rs",
        sql_anchor=".name) = ANY(",
        sql="""
            SELECT person.entity_id
            FROM person_credits AS person
            WHERE LOWER(person.name) = ANY(ARRAY[LOWER('{person_name}')]::text[])
        """,
    ),
    CorpusEntry(
        name="fk_delete_check_parent_id",
        source_file="migrations/001_initial_schema.sql",
        sql_anchor="media_entities_parent_version_fkey",
        sql="SELECT 1 FROM public.media_entities WHERE parent_id = {series_ver}",
    ),
    CorpusEntry(
        name="fk_delete_check_season_id",
        source_file="migrations/001_initial_schema.sql",
        sql_anchor="media_entities_season_version_fkey",
        sql="SELECT 1 FROM public.media_entities WHERE season_id = {season_ver}",
    ),
    CorpusEntry(
        name="fk_delete_check_series_id",
        source_file="migrations/001_initial_schema.sql",
        sql_anchor="media_entities_series_version_fkey",
        sql="SELECT 1 FROM public.media_entities WHERE series_id = {series_ver}",
    ),
    CorpusEntry(
        name="fk_delete_check_person_credits_library_id",
        source_file="migrations/001_initial_schema.sql",
        sql_anchor="person_credits_library_id_fkey",
        sql="SELECT 1 FROM public.person_credits WHERE library_id = {movie_lib}",
    ),
]


def load_indexes(database_url: str, docker_container: str | None) -> list[IndexMeta]:
    tables_lit = ", ".join(f"'{t}'" for t in TARGET_TABLES)
    sql = f"""
    SELECT COALESCE(json_agg(row_to_json(t) ORDER BY t.table_name, t.index_name), '[]'::json)
    FROM (
        SELECT
            i.tablename AS table_name,
            i.indexname AS index_name,
            am.amname AS access_method,
            ix.indisunique AS is_unique,
            i.indexdef AS indexdef,
            pg_relation_size(c.oid) AS size_bytes
        FROM pg_indexes i
        JOIN pg_class c ON c.relname = i.indexname
        JOIN pg_namespace n ON n.oid = c.relnamespace AND n.nspname = i.schemaname
        JOIN pg_index ix ON ix.indexrelid = c.oid
        JOIN pg_am am ON am.oid = c.relam
        WHERE i.schemaname = 'public'
          AND i.tablename IN ({tables_lit})
    ) t;
    """
    rows = json.loads(run_psql(database_url, sql, docker_container).strip())
    return [
        IndexMeta(
            table=r["table_name"],
            name=r["index_name"],
            access_method=r["access_method"],
            is_unique=bool(r["is_unique"]),
            columns=parse_index_columns(r["indexdef"]),
            predicate=parse_index_predicate(r["indexdef"]),
            indexdef=r["indexdef"],
            size_bytes=int(r["size_bytes"]),
        )
        for r in rows
    ]


def resolve_samples(database_url: str, docker_container: str | None) -> dict[str, Any]:
    sql = """
    SELECT json_build_object(
        'movie_lib', (SELECT id FROM libraries WHERE type = 'movies' ORDER BY id LIMIT 1),
        'tv_lib', (SELECT id FROM libraries WHERE type = 'tvshows' ORDER BY id LIMIT 1),
        'movie_ver', (SELECT primary_version_id FROM media_entities WHERE type = 'Movie' AND primary_version_id IS NOT NULL ORDER BY id LIMIT 1),
        'series_ver', (SELECT primary_version_id FROM media_entities WHERE type = 'Series' AND primary_version_id IS NOT NULL ORDER BY id LIMIT 1),
        'season_ver', (SELECT primary_version_id FROM media_entities WHERE type = 'Season' AND primary_version_id IS NOT NULL ORDER BY id LIMIT 1),
        'movie_path', (SELECT path FROM media_versions WHERE path IS NOT NULL AND entity_type = 'Movie' ORDER BY id LIMIT 1),
        'user_id', (SELECT id::text FROM users ORDER BY name LIMIT 1),
        'person_key', 'tmdb:10',
        'person_name', (SELECT name FROM people WHERE identity_key = 'tmdb:10' LIMIT 1),
        'emby_server', 'bench-emby-server',
        'emby_item', 'movie-500'
    );
    """
    return json.loads(run_psql(database_url, sql, docker_container).strip())


def run_explain_batch(
    database_url: str,
    docker_container: str | None,
    rendered_queries: list[tuple[str, str]],
    drop_indexes: list[str] | None = None,
) -> dict[str, dict[str, Any]]:
    lines = ["BEGIN;"]
    if drop_indexes:
        lines.append(
            "DO $$ BEGIN "
            "IF current_database() !~ '^(?:linlang_)?perf_bench(?:_[a-z0-9_]+)?$' THEN "
            "RAISE EXCEPTION 'Refusing --simulate-drop on non-benchmark database: %', current_database(); "
            "END IF; END $$;"
        )
        for idx in drop_indexes:
            if not re.fullmatch(r"[a-zA-Z_][a-zA-Z0-9_]*", idx):
                raise ValueError(f"Invalid index identifier: {idx!r}")
            lines.append(f"DROP INDEX public.{idx};")
    for _, sql in rendered_queries:
        stmt = sql.strip().rstrip(";")
        lines.append(f"EXPLAIN (FORMAT JSON) {stmt};")
    lines.append("ROLLBACK;")

    raw = run_psql(database_url, "\n".join(lines), docker_container)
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

    if len(plans) != len(rendered_queries):
        raise RuntimeError(
            f"Expected {len(rendered_queries)} EXPLAIN plans, parsed {len(plans)}"
        )
    return {
        name: extract_plan_scans(plan)
        for (name, _), plan in zip(rendered_queries, plans)
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="PG18 index audit & transactional simulate-drop")
    parser.add_argument("--database-url", default="", help="PG18 URL (or PERF_DATABASE_URL)")
    parser.add_argument("--docker-container", default=None, help="Optional Docker container running psql")
    parser.add_argument(
        "--simulate-drop",
        nargs="+",
        default=None,
        help="Index name(s) to drop inside a rolled-back transaction and re-EXPLAIN",
    )
    args = parser.parse_args(argv)

    anchor_errors = verify_anchors(REPO_ROOT, CORPUS)
    if anchor_errors:
        print("ERROR: Stale SQL corpus anchors detected:", file=sys.stderr)
        for err in anchor_errors:
            print(f"  - {err}", file=sys.stderr)
        return 2

    url = validate_database_url(
        args.database_url or os.environ.get("PERF_DATABASE_URL", ""),
        allow_readonly_protected=not bool(args.simulate_drop),
    )
    indexes = load_indexes(url, args.docker_container)
    samples = resolve_samples(url, args.docker_container)
    escaped_samples = {
        k: (v.replace("'", "''") if isinstance(v, str) else v)
        for k, v in samples.items()
    }
    rendered = [(e.name, e.sql.format(**escaped_samples)) for e in CORPUS]

    baseline = run_explain_batch(url, args.docker_container, rendered)

    if args.simulate_drop:
        simulated = run_explain_batch(url, args.docker_container, rendered, drop_indexes=args.simulate_drop)
        diffs = diff_simulation(baseline, simulated)
        print(f"### Simulated Drop: {', '.join(args.simulate_drop)}")
        print("| Query | Status | Base Cost | Sim Cost | Ratio | Base Indexes | Sim Indexes | New Seq Scans |")
        print("|---|---|---:|---:|---:|---|---|---|")
        has_regression = False
        for d in diffs:
            if d["status"] != "OK":
                has_regression = True
            if d["status"] != "OK" or d["base_indexes"] != d["sim_indexes"]:
                print(
                    f"| `{d['name']}` | **{d['status']}** | {d['base_cost']} | {d['sim_cost']} | {d['cost_ratio']}x | "
                    f"{', '.join(d['base_indexes']) or '—'} | {', '.join(d['sim_indexes']) or '—'} | "
                    f"{', '.join(d['new_seq_scans']) or '—'} |"
                )
        if not has_regression:
            print("\nPASS: Zero Seq Scan or >2x cost regressions detected across all corpus queries.")
            return 0
        print("\nFAIL: Regressions detected (see table above).")
        return 1

    hits: dict[str, list[str]] = {idx.name: [] for idx in indexes}
    for q_name, scan in baseline.items():
        for idx_name in scan["indexes"]:
            if idx_name in hits:
                hits[idx_name].append(q_name)

    print(f"### PG18 Index Coverage ({len(CORPUS)} anchored corpus queries)")
    print("| Table | Index | Method | Size (MiB) | Hits | Queries |")
    print("|---|---|---|---:|---:|---|")
    zero_hit: list[IndexMeta] = []
    for idx in indexes:
        q_list = hits.get(idx.name, [])
        if not q_list and not idx.is_unique:
            zero_hit.append(idx)
        q_str = ", ".join(q_list[:4]) + (" ..." if len(q_list) > 4 else "")
        print(
            f"| `{idx.table}` | `{idx.name}` | {idx.access_method}{' (U)' if idx.is_unique else ''} | "
            f"{idx.size_bytes / (1024 * 1024):.2f} | {len(q_list)} | {q_str or '—'} |"
        )

    print("\n### Zero-Hit Non-Unique Indexes (Candidates)")
    for idx in zero_hit:
        print(f"- `{idx.table}`.`{idx.name}` ({idx.access_method}, {idx.size_bytes / (1024 * 1024):.2f} MiB)")

    dups = find_left_prefix_duplicates(indexes)
    print("\n### Structural Left-Prefix B-Tree Candidates")
    if not dups:
        print("- None")
    for narrow, wide in dups:
        print(f"- `{narrow}` covered by `{wide}`")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
