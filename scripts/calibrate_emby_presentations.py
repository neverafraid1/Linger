#!/usr/bin/env python3
"""Persist Emby's movie presentation groups in a local Linlang test library.

This is an explicit one-time calibration tool for a shared media tree. The
server never calls Emby at runtime. By default it only reports path coverage;
pass --apply after reviewing that report.
"""

from __future__ import annotations

import argparse
import json
import os
import posixpath
import subprocess
import sys
from typing import Any
from urllib.parse import urlencode
from urllib.request import Request, urlopen


def env(name: str, default: str = "") -> str:
    return os.environ.get(name, default)


def arguments() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference-url", default=env("REFERENCE_EMBY_URL"))
    parser.add_argument("--reference-api-key", default=env("REFERENCE_EMBY_API_KEY"))
    parser.add_argument("--reference-library-id", default=env("REFERENCE_LIBRARY_ID"))
    parser.add_argument("--linlang-library-name", default=env("LINLANG_LIBRARY_NAME"))
    parser.add_argument(
        "--reference-path-prefix", default=env("REFERENCE_MEDIA_PREFIX", "/strm/115open")
    )
    parser.add_argument("--linlang-path-prefix", default=env("LINLANG_MEDIA_PREFIX", "/media"))
    parser.add_argument("--db-container", default=env("LINLANG_DB_CONTAINER", "linlang-db"))
    parser.add_argument("--db-user", default=env("LINLANG_DB_USER", "linlang"))
    parser.add_argument("--db-name", default=env("LINLANG_DB_NAME", "linlang"))
    parser.add_argument("--strict", action="store_true", help="fail when either side has unmatched paths")
    parser.add_argument("--apply", action="store_true", help="persist the verified grouping")
    return parser.parse_args()


def require(value: str, flag: str) -> str:
    if not value.strip():
        raise RuntimeError(f"{flag} is required")
    return value.strip()


def sql_literal(value: str) -> str:
    return "'" + value.replace("'", "''") + "'"


def psql(args: argparse.Namespace, statement: str) -> str:
    result = subprocess.run(
        [
            "docker",
            "exec",
            "-i",
            args.db_container,
            "psql",
            "-U",
            args.db_user,
            "-d",
            args.db_name,
            "-X",
            "-q",
            "-v",
            "ON_ERROR_STOP=1",
            "-At",
        ],
        input=statement,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    if result.returncode:
        raise RuntimeError(result.stderr.strip() or "psql failed")
    return result.stdout.strip()


def remap_path(path: str, source_prefix: str, target_prefix: str) -> str | None:
    path = posixpath.normpath(path)
    source_prefix = posixpath.normpath(source_prefix)
    target_prefix = posixpath.normpath(target_prefix)
    if path == source_prefix:
        return target_prefix
    if not path.startswith(source_prefix + "/"):
        return None
    return target_prefix + path[len(source_prefix) :]


def reference_items(args: argparse.Namespace) -> list[dict[str, Any]]:
    base = require(args.reference_url, "--reference-url").rstrip("/")
    token = require(args.reference_api_key, "--reference-api-key")
    library_id = require(args.reference_library_id, "--reference-library-id")
    fields = "Path,PresentationUniqueKey,ProviderIds"
    items: list[dict[str, Any]] = []
    start_index = 0
    while True:
        query = urlencode(
            {
                "ParentId": library_id,
                "Recursive": "true",
                "IncludeItemTypes": "Movie",
                "Fields": fields,
                "StartIndex": start_index,
                "Limit": 500,
            }
        )
        request = Request(f"{base}/Items?{query}", headers={"X-Emby-Token": token})
        with urlopen(request, timeout=30) as response:
            page = json.load(response)
        page_items = page.get("Items") or []
        if not isinstance(page_items, list):
            raise RuntimeError("reference Emby returned a non-list Items value")
        items.extend(item for item in page_items if isinstance(item, dict))
        total = page.get("TotalRecordCount", len(items))
        if not page_items or len(items) >= int(total):
            return items
        start_index += len(page_items)


def local_rows(args: argparse.Namespace, library_name: str) -> tuple[str, list[dict[str, str]]]:
    migration_ready = psql(
        args,
        """
        SELECT to_regclass('public.media_presentations') IS NOT NULL
           AND EXISTS (
               SELECT 1 FROM information_schema.columns
               WHERE table_name = 'media_versions' AND column_name = 'presentation_id'
           );
        """,
    )
    if migration_ready.strip() != "t":
        raise RuntimeError("migration 031_media_presentations.sql has not been applied")

    library_rows = [line for line in psql(
        args, f"SELECT id::text FROM libraries WHERE name = {sql_literal(library_name)} ORDER BY id;"
    ).splitlines() if line]
    if len(library_rows) != 1:
        raise RuntimeError(f"expected one Linlang library named {library_name!r}, found {len(library_rows)}")
    library_id = library_rows[0]
    rows_json = psql(
        args,
        f"""
        SELECT COALESCE(json_agg(json_build_object(
            'id', version.id::text,
            'path', version.path
        )), '[]'::json)
        FROM media_versions version
        JOIN media_entities entity ON entity.id = version.entity_id
        WHERE entity.library_id = {sql_literal(library_id)}::uuid
          AND entity.type = 'Movie'
        """,
    )
    rows = json.loads(rows_json or "[]")
    if not isinstance(rows, list):
        raise RuntimeError("could not decode local movie rows")
    return library_id, rows


def verified_assignments(
    args: argparse.Namespace, rows: list[dict[str, str]]
) -> tuple[list[tuple[str, str]], dict[str, int]]:
    by_reference_path: dict[str, str] = {}
    for item in reference_items(args):
        path = item.get("Path")
        puk = item.get("PresentationUniqueKey")
        if not isinstance(path, str) or not isinstance(puk, str) or not puk.strip():
            raise RuntimeError("reference physical movie item is missing Path or PresentationUniqueKey")
        mapped = remap_path(path, args.reference_path_prefix, args.linlang_path_prefix)
        if mapped is None:
            raise RuntimeError(f"reference path is outside --reference-path-prefix: {path}")
        prior = by_reference_path.setdefault(mapped, puk)
        if prior != puk:
            raise RuntimeError(f"one reference path maps to multiple presentations: {path}")

    by_local_path: dict[str, str] = {}
    for row in rows:
        item_id = row.get("id")
        path = row.get("path")
        if not isinstance(item_id, str) or not isinstance(path, str):
            continue
        if path in by_local_path:
            raise RuntimeError(f"duplicate Linlang movie path: {path}")
        by_local_path[path] = item_id

    assignments = [
        (item_id, by_reference_path[path])
        for path, item_id in by_local_path.items()
        if path in by_reference_path
    ]
    stats = {
        "reference_physical_movies": len(by_reference_path),
        "linlang_physical_movies": len(by_local_path),
        "matched_paths": len(assignments),
        "reference_only_paths": len(set(by_reference_path) - set(by_local_path)),
        "linlang_only_paths": len(set(by_local_path) - set(by_reference_path)),
        "reference_presentations_for_matches": len({puk for _, puk in assignments}),
    }
    if args.strict and (stats["reference_only_paths"] or stats["linlang_only_paths"]):
        raise RuntimeError(f"strict path coverage failed: {json.dumps(stats, ensure_ascii=True)}")
    if not assignments:
        raise RuntimeError("no reference paths matched Linlang movie paths")
    return assignments, stats


def apply(args: argparse.Namespace, library_id: str, assignments: list[tuple[str, str]]) -> dict[str, Any]:
    values = ",\n".join(
        f"({sql_literal(version_id)}::uuid, {sql_literal(puk)})" for version_id, puk in assignments
    )
    sql = f"""
    BEGIN ISOLATION LEVEL SERIALIZABLE;
    SET CONSTRAINTS ALL DEFERRED;
    SELECT pg_advisory_xact_lock(hashtextextended('emby-presentation-calibration:{library_id}', 0));
    LOCK TABLE media_versions, media_presentations, media_entities, media_entity_provider_ids, images
        IN SHARE ROW EXCLUSIVE MODE;

    CREATE TEMP TABLE calibration_stage (
        version_id UUID PRIMARY KEY,
        puk TEXT NOT NULL
    ) ON COMMIT DROP;
    INSERT INTO calibration_stage (version_id, puk) VALUES
    {values};

    DO $$
    BEGIN
        IF EXISTS (
            SELECT 1
            FROM calibration_stage stage
            JOIN media_versions version ON version.id = stage.version_id
            JOIN media_entity_provider_ids provider ON provider.entity_id = version.entity_id
            GROUP BY stage.puk, provider.provider
            HAVING COUNT(DISTINCT provider.external_id) > 1
        ) THEN
            RAISE EXCEPTION 'refusing to merge Linlang entities with conflicting provider identities';
        END IF;
    END $$;

    CREATE TEMP TABLE calibration_groups ON COMMIT DROP AS
    SELECT DISTINCT ON (stage.puk)
        stage.puk,
        version.library_id,
        version.entity_id AS target_entity_id,
        gen_random_uuid() AS presentation_id
    FROM calibration_stage stage
    JOIN media_versions version ON version.id = stage.version_id
    JOIN media_entities entity ON entity.id = version.entity_id
    ORDER BY stage.puk,
        EXISTS (SELECT 1 FROM media_entity_provider_ids provider WHERE provider.entity_id = entity.id) DESC,
        ((entity.overview IS NOT NULL)::integer + (entity.original_title IS NOT NULL)::integer
            + (entity.production_year IS NOT NULL)::integer) DESC,
        (SELECT COUNT(*) FROM images image WHERE image.owner_type = 'Entity' AND image.owner_id = entity.id) DESC,
        entity.date_modified DESC NULLS LAST,
        version.entity_id;

    INSERT INTO media_presentations (
        id, entity_id, library_id, source_group, date_created, date_modified
    )
    SELECT presentation_id, target_entity_id, library_id, NULL, NOW(), NOW()
    FROM calibration_groups;

    CREATE TEMP TABLE calibration_assignments ON COMMIT DROP AS
    SELECT
        stage.version_id,
        version.entity_id AS old_entity_id,
        group_row.target_entity_id,
        group_row.presentation_id
    FROM calibration_stage stage
    JOIN media_versions version ON version.id = stage.version_id
    JOIN calibration_groups group_row ON group_row.puk = stage.puk;

    INSERT INTO images (
        owner_id, owner_type, image_type, image_index, path, tag, width, height, size, format
    )
    SELECT DISTINCT ON (assignment.target_entity_id, image.image_type, image.image_index)
        assignment.target_entity_id, 'Entity', image.image_type, image.image_index,
        image.path, image.tag, image.width, image.height, image.size, image.format
    FROM calibration_assignments assignment
    JOIN images image ON image.owner_type = 'Entity' AND image.owner_id = assignment.old_entity_id
    WHERE assignment.old_entity_id <> assignment.target_entity_id
    ORDER BY assignment.target_entity_id, image.image_type, image.image_index, image.id
    ON CONFLICT (owner_type, owner_id, image_type, image_index) DO NOTHING;

    INSERT INTO media_entity_provider_ids (entity_id, library_id, media_type, provider, external_id)
    SELECT DISTINCT
        assignment.target_entity_id,
        provider.library_id,
        provider.media_type,
        provider.provider,
        provider.external_id
    FROM calibration_assignments assignment
    JOIN media_entity_provider_ids provider ON provider.entity_id = assignment.old_entity_id
    WHERE assignment.old_entity_id <> assignment.target_entity_id
      AND NOT EXISTS (
          SELECT 1
          FROM media_entity_provider_ids target_provider
          WHERE target_provider.entity_id = assignment.target_entity_id
            AND target_provider.provider = provider.provider
      )
    ON CONFLICT (library_id, media_type, provider, external_id) DO NOTHING;

    UPDATE media_versions version
    SET entity_id = assignment.target_entity_id,
        presentation_id = assignment.presentation_id,
        date_modified = NOW()
    FROM calibration_assignments assignment
    WHERE version.id = assignment.version_id;

    DELETE FROM media_presentations presentation
    WHERE presentation.library_id = {sql_literal(library_id)}::uuid
      AND NOT EXISTS (
          SELECT 1 FROM media_versions version WHERE version.presentation_id = presentation.id
      );

    CREATE TEMP TABLE orphan_entities ON COMMIT DROP AS
    SELECT DISTINCT assignment.old_entity_id AS id
    FROM calibration_assignments assignment
    WHERE assignment.old_entity_id <> assignment.target_entity_id
      AND NOT EXISTS (
          SELECT 1 FROM media_versions version WHERE version.entity_id = assignment.old_entity_id
      );
    DELETE FROM images image
    WHERE image.owner_type = 'Entity'
      AND image.owner_id IN (SELECT id FROM orphan_entities);
    DELETE FROM media_entities entity
    WHERE entity.id IN (SELECT id FROM orphan_entities)
      AND NOT EXISTS (SELECT 1 FROM media_versions version WHERE version.entity_id = entity.id);

    SET CONSTRAINTS ALL IMMEDIATE;
    SELECT json_build_object(
        'presentations', COUNT(DISTINCT version.presentation_id),
        'physical_movies', COUNT(*)
    )
    FROM media_versions version
    JOIN media_entities entity ON entity.id = version.entity_id
    WHERE entity.library_id = {sql_literal(library_id)}::uuid
      AND entity.type = 'Movie';
    COMMIT;
    """
    output = psql(args, sql).splitlines()
    for line in reversed(output):
        if line.startswith("{"):
            return json.loads(line)
    raise RuntimeError("calibration transaction did not return a summary")


def main() -> int:
    args = arguments()
    try:
        library_name = require(args.linlang_library_name, "--linlang-library-name")
        library_id, rows = local_rows(args, library_name)
        assignments, stats = verified_assignments(args, rows)
        result: dict[str, Any] = {"dry_run": not args.apply, **stats}
        if args.apply:
            result["after"] = apply(args, library_id, assignments)
        print(json.dumps(result, ensure_ascii=True, sort_keys=True))
        return 0
    except Exception as error:
        print(f"calibration failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
