#!/usr/bin/env python3
"""Generate the current OpenAPI implementation-gap inventory.

The report is intentionally source-derived: route coverage comes from the
same parser used by the Emby contract audit, while route descriptions come
directly from ``openapi.json``. This keeps the product-scope decisions visible
without allowing an old hand-maintained snapshot to masquerade as coverage.
"""

from __future__ import annotations

import datetime as dt
import json
import pathlib
import sys
from collections import defaultdict
from dataclasses import dataclass
from typing import Any


ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))

from emby_web_audit import coverage_summary  # noqa: E402


REPORT_PATH = ROOT / "docs" / "emby-openapi-gaps.md"
EXCLUDED_GROUPS = {
    "Live TV / IPTV / DVR",
    "DLNA / UPnP",
    "Music / Audio",
}


@dataclass(frozen=True)
class MissingOperation:
    method: str
    path: str
    tags: tuple[str, ...]
    summary: str


def group_for(path: str, tags: tuple[str, ...]) -> str:
    if path.startswith("/LiveTv/"):
        return "Live TV / IPTV / DVR"
    if path.startswith("/Sync/"):
        return "Offline Sync"
    if path.startswith("/Dlna/"):
        return "DLNA / UPnP"
    if path.startswith(("/Artists", "/Albums", "/Audio", "/AudioBooks", "/MusicGenres", "/Songs", "/AudioCodecs", "/AudioLayouts")):
        return "Music / Audio"
    if path.startswith("/Packages"):
        return "Package Repository"
    if path.startswith("/Plugins"):
        return "Plugin Management"
    if path.startswith("/Parties"):
        return "Watch Together"
    if path.startswith("/BackupRestore"):
        return "Backup & Restore"
    if path.startswith("/Connect/"):
        return "Emby Connect"
    if path.startswith("/Notifications/"):
        return "Notifications / Webhook"
    if path.startswith("/UI/"):
        return "UI Resources"
    if path.startswith(("/Games", "/GameGenres")):
        return "Games"
    if path.startswith("/Channels"):
        return "Channels"
    if path.startswith("/Playlists/") and path.endswith("/InstantMix"):
        return "Playlist InstantMix"
    return tags[0] if tags else "Other"


def scope_note(group: str) -> str:
    if group in EXCLUDED_GROUPS:
        return "Explicitly unsupported"
    if group == "Notifications / Webhook":
        return "Webhooks implemented; legacy per-user inbox endpoints remain optional"
    if group == "Offline Sync":
        return "Third-party mobile client compatibility risk"
    return "Separate feature decision required"


def missing_operations() -> list[MissingOperation]:
    _, _, missing = coverage_summary()
    wanted = {(entry.split(" ", 1)[0], entry.split(" ", 1)[1]) for entry in missing}
    spec: dict[str, Any] = json.loads((ROOT / "openapi.json").read_text())
    operations: list[MissingOperation] = []
    for path, path_item in spec.get("paths", {}).items():
        for method, operation in path_item.items():
            if method.upper() not in {"GET", "POST", "PUT", "PATCH", "DELETE", "HEAD"}:
                continue
            key = (method.upper(), path)
            if key not in wanted:
                continue
            operation = operation if isinstance(operation, dict) else {}
            tags = tuple(str(tag) for tag in operation.get("tags", []) if isinstance(tag, str))
            operations.append(
                MissingOperation(
                    method=method.upper(),
                    path=path,
                    tags=tags,
                    summary=str(operation.get("summary") or "-"),
                )
            )
    return sorted(operations, key=lambda entry: (group_for(entry.path, entry.tags), entry.path, entry.method))


def write_report() -> None:
    implemented, local_extra, missing = coverage_summary()
    grouped: dict[str, list[MissingOperation]] = defaultdict(list)
    for operation in missing_operations():
        grouped[group_for(operation.path, operation.tags)].append(operation)

    now = dt.datetime.now(dt.timezone.utc).replace(microsecond=0).isoformat().replace("+00:00", "Z")
    lines = [
        "# Emby OpenAPI Gaps",
        "",
        f"- Generated: `{now}`",
        f"- Implemented OpenAPI operations: `{len(implemented)}`",
        f"- Local-only/compat operations: `{len(local_extra)}`",
        f"- Missing OpenAPI operations: `{len(missing)}`",
        "",
        "This inventory is generated from `openapi.json` and Axum route declarations. "
        "It reports route-level coverage only; a route is not treated as behaviorally complete "
        "until its request/response and side effects have been verified against real Emby.",
        "",
        "## Scope Decisions",
        "",
        "The following modules are explicitly out of scope and must not be represented as supported:",
        "",
        "- Live TV / IPTV / DVR",
        "- Music and audio libraries/playback",
        "- DLNA / UPnP",
        "",
        "Core Webhook notification endpoints are implemented; legacy per-user notification inbox "
        "routes and all other missing groups require an explicit product decision before "
        "implementation; returning a placeholder response is not support.",
        "",
        "## Summary By Module",
        "",
        "| Module | Operations | Status |",
        "|---|---:|---|",
    ]
    for group in sorted(grouped, key=lambda name: (-len(grouped[name]), name)):
        lines.append(f"| {group} | {len(grouped[group])} | {scope_note(group)} |")

    lines.extend(["", "## Detailed Routes", ""])
    for group in sorted(grouped, key=lambda name: (-len(grouped[name]), name)):
        lines.extend([f"### {group} ({len(grouped[group])})", "", f"{scope_note(group)}.", ""])
        lines.extend(["| Route | Methods | Tags | OpenAPI summary |", "|---|---|---|---|"])
        by_path: dict[str, list[MissingOperation]] = defaultdict(list)
        for operation in grouped[group]:
            by_path[operation.path].append(operation)
        for path, operations in sorted(by_path.items()):
            methods = ", ".join(operation.method for operation in operations)
            tags = ", ".join(operations[0].tags) or "-"
            summary = operations[0].summary.replace("|", "\\|")
            lines.append(f"| `{path}` | `{methods}` | {tags} | {summary} |")
        lines.append("")

    REPORT_PATH.parent.mkdir(parents=True, exist_ok=True)
    REPORT_PATH.write_text("\n".join(lines))


if __name__ == "__main__":
    write_report()
    print(f"Wrote {REPORT_PATH}")
