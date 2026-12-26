#!/usr/bin/env python3
"""Repeatable scale benchmark and A/B latency comparison for Linlang vs Emby.

Read-only HTTP benchmark covering home, browse, deep paging, CJK search,
show expand, item detail, and PlaybackInfo.
"""

from __future__ import annotations

import argparse
import json
import os
import statistics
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

    return run_benchmark(parser.parse_args())


if __name__ == "__main__":
    raise SystemExit(main())
