#!/usr/bin/env python3
"""Compare a local Linlang instance against a reference Emby server.

Secrets are read from environment variables or .emby-compare.env.local.
The generated report redacts tokens and API keys.
"""

from __future__ import annotations

import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import time
from dataclasses import dataclass
from typing import Any
from urllib.parse import quote_plus, urlencode

import requests


ROOT = pathlib.Path(__file__).resolve().parents[1]
LOCAL_ENV = ROOT / ".emby-compare.env.local"
REPORT_PATH = ROOT / "docs" / "emby-compare-report.md"


def load_env_file(path: pathlib.Path) -> None:
    if not path.exists():
        return
    for raw in path.read_text().splitlines():
        line = raw.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        key, value = line.split("=", 1)
        os.environ.setdefault(key.strip(), value.strip().strip('"').strip("'"))


load_env_file(LOCAL_ENV)


REFERENCE_URL = os.environ.get("REFERENCE_EMBY_URL", "http://127.0.0.1:8096").rstrip("/")
REFERENCE_API_KEY = os.environ.get("REFERENCE_EMBY_API_KEY", "")
LOCAL_URL = os.environ.get("LOCAL_EMBY_URL", "http://127.0.0.1:8096").rstrip("/")
DATABASE_URL = os.environ.get(
    "COMPARE_DATABASE_URL", "postgres://linlang:password@127.0.0.1:55432/linlang"
)
LOCAL_ADMIN_USER = os.environ.get("LOCAL_ADMIN_USER", "compare-admin")
LOCAL_ADMIN_PASSWORD = os.environ.get("LOCAL_ADMIN_PASSWORD", "admin123")
LOCAL_TEST_USER = os.environ.get("LOCAL_TEST_USER", "compare-user")
LOCAL_TEST_PASSWORD = os.environ.get("LOCAL_TEST_PASSWORD", "compare123")
LOCAL_LIBRARY_NAME = os.environ.get("LOCAL_LIBRARY_NAME", "Codex Compare")
LOCAL_DEVICE_ID = os.environ.get("LOCAL_DEVICE_ID", "codex-audit-web-device")
LOCAL_DEVICE_NAME = os.environ.get("LOCAL_DEVICE_NAME", "Codex Audit Browser")
LOCAL_CLIENT_NAME = os.environ.get("LOCAL_CLIENT_NAME", "Emby Web")
LOCAL_CLIENT_VERSION = os.environ.get("LOCAL_CLIENT_VERSION", "4.9.5.0")
REFERENCE_SEARCH_TERM = os.environ.get("REFERENCE_SEARCH_TERM", "DOTA")
LOCAL_SEARCH_TERM = os.environ.get("LOCAL_SEARCH_TERM", "DOTA")
MEDIA_SOURCE = pathlib.Path(
    os.environ.get(
        "COMPARE_MEDIA_SOURCE",
        str(ROOT / "sample.mkv"),
    )
)
MEDIA_DIR = pathlib.Path(os.environ.get("COMPARE_MEDIA_DIR", str(ROOT / ".compare-run" / "media")))
TIMEOUT = float(os.environ.get("COMPARE_TIMEOUT_SECS", "30"))
EPISODE_PATTERN = re.compile(r"[Ss](\d{1,2})[Ee](\d{1,2})")
COMPARE_PROXY = (
    os.environ.get("COMPARE_HTTP_PROXY")
    or os.environ.get("COMPARE_HTTPS_PROXY")
    or os.environ.get("REFERENCE_HTTP_PROXY")
)
REQUEST_PROXIES = {"http": COMPARE_PROXY, "https": COMPARE_PROXY} if COMPARE_PROXY else None


@dataclass
class HttpResult:
    name: str
    method: str
    path: str
    status: int | None
    elapsed_ms: int | None
    content_type: str | None
    content_length: str | None
    body_shape: str
    error: str | None = None


def redact(text: str) -> str:
    for secret in [REFERENCE_API_KEY, os.environ.get("LOCAL_ADMIN_TOKEN", "")]:
        if secret:
            text = text.replace(secret, "***redacted***")
    text = re.sub(r"api_key=[^&\\s)]+", "api_key=***redacted***", text)
    text = re.sub(r'Token="[^"]+"', 'Token="***redacted***"', text)
    return text


def api_url(base: str, path: str, token: str | None = None) -> str:
    if not path.startswith("/"):
        path = "/" + path
    url = base + path
    if token:
        sep = "&" if "?" in url else "?"
        url += sep + urlencode({"api_key": token})
    return url


def request_kwargs(base: str, *, timeout: float = TIMEOUT) -> dict[str, Any]:
    kwargs: dict[str, Any] = {"timeout": timeout}
    if REQUEST_PROXIES and base.rstrip("/") == REFERENCE_URL:
        kwargs["proxies"] = REQUEST_PROXIES
    return kwargs


def body_shape(resp: requests.Response) -> str:
    ctype = resp.headers.get("content-type", "")
    if "application/json" not in ctype.lower():
        return f"bytes:{len(resp.content)}"
    try:
        value = resp.json()
    except Exception:
        return f"invalid-json-bytes:{len(resp.content)}"
    return summarize_json(value)


def summarize_json(value: Any) -> str:
    if isinstance(value, dict):
        keys = sorted(value.keys())
        preview = ",".join(keys[:18])
        suffix = "" if len(keys) <= 18 else f",...(+{len(keys) - 18})"
        if "Items" in value and isinstance(value["Items"], list):
            return f"object[{preview}{suffix}] Items={len(value['Items'])}"
        return f"object[{preview}{suffix}]"
    if isinstance(value, list):
        first = summarize_json(value[0]) if value else "empty"
        return f"array[{len(value)}] first={first}"
    return type(value).__name__


def http_call(
    name: str,
    base: str,
    method: str,
    path: str,
    token: str | None,
    headers: dict[str, str] | None = None,
    body: Any | None = None,
    timeout: float = TIMEOUT,
) -> HttpResult:
    url = api_url(base, path, token)
    start = time.perf_counter()
    try:
        resp = requests.request(
            method,
            url,
            headers=headers or {},
            json=body,
            allow_redirects=False,
            verify=True,
            **request_kwargs(base, timeout=timeout),
        )
        elapsed = int((time.perf_counter() - start) * 1000)
        return HttpResult(
            name=name,
            method=method,
            path=path,
            status=resp.status_code,
            elapsed_ms=elapsed,
            content_type=resp.headers.get("content-type"),
            content_length=resp.headers.get("content-length"),
            body_shape=body_shape(resp) if method != "HEAD" else "",
        )
    except Exception as exc:
        elapsed = int((time.perf_counter() - start) * 1000)
        return HttpResult(
            name=name,
            method=method,
            path=path,
            status=None,
            elapsed_ms=elapsed,
            content_type=None,
            content_length=None,
            body_shape="",
            error=str(exc),
        )


def post_json(base: str, path: str, token: str | None, payload: Any) -> requests.Response:
    url = api_url(base, path, token)
    return requests.post(url, json=payload, **request_kwargs(base))


def get_json(base: str, path: str, token: str | None) -> Any:
    url = api_url(base, path, token)
    resp = requests.get(url, **request_kwargs(base))
    resp.raise_for_status()
    return resp.json()


def run(cmd: list[str], *, cwd: pathlib.Path = ROOT, env: dict[str, str] | None = None) -> str:
    proc = subprocess.run(
        cmd,
        cwd=cwd,
        env={**os.environ, **(env or {})},
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=True,
    )
    return proc.stdout.strip()


def psql(sql: str) -> None:
    exe = shutil.which("psql") or "/opt/homebrew/opt/libpq/bin/psql"
    if not pathlib.Path(exe).exists() and not shutil.which(exe):
        raise RuntimeError("psql not found")
    run([exe, DATABASE_URL, "-v", "ON_ERROR_STOP=1", "-c", sql])


def sql_literal(value: str) -> str:
    return "'" + value.replace("'", "''") + "'"


def prepare_media_dir() -> pathlib.Path:
    MEDIA_DIR.mkdir(parents=True, exist_ok=True)
    if not MEDIA_SOURCE.exists():
        raise FileNotFoundError(f"Media source not found: {MEDIA_SOURCE}")
    dest = MEDIA_DIR / MEDIA_SOURCE.name
    if dest.exists() or dest.is_symlink():
        return MEDIA_DIR
    try:
        dest.symlink_to(MEDIA_SOURCE)
    except OSError:
        shutil.copy2(MEDIA_SOURCE, dest)
    return MEDIA_DIR


def seed_admin() -> None:
    # Most contract audits run against an already-started local Linlang server.
    # Avoid rebuilding the password-hash helper for every script invocation:
    # it is both needless and can contend with the server's development build.
    try:
        authenticate_local(LOCAL_ADMIN_USER, LOCAL_ADMIN_PASSWORD)
        return
    except (KeyError, ValueError, requests.RequestException):
        pass

    if LOCAL_ADMIN_PASSWORD != "admin123":
        raise RuntimeError("gen_hash example currently seeds password admin123")
    password_hash = run(["cargo", "run", "--quiet", "--package", "linlang-server", "--example", "gen_hash"])
    policy = {
        "IsAdministrator": True,
        "IsHidden": False,
        "IsDisabled": False,
        "EnableMediaPlayback": True,
        "EnableAudioPlaybackTranscoding": True,
        "EnableVideoPlaybackTranscoding": True,
        "EnablePlaybackRemuxing": True,
        "EnableAllDevices": True,
        "EnableAllChannels": True,
        "EnableAllFolders": True,
        "EnableUserPreferenceAccess": True,
        "EnableRemoteAccess": True,
    }
    configuration = {
        "PlayDefaultAudioTrack": True,
        "EnableNextEpisodeAutoPlay": True,
    }
    sql = f"""
    INSERT INTO users (name, password_hash, policy, configuration, is_disabled)
    VALUES ({sql_literal(LOCAL_ADMIN_USER)}, {sql_literal(password_hash)},
            {sql_literal(json.dumps(policy))}::jsonb,
            {sql_literal(json.dumps(configuration))}::jsonb,
            FALSE)
    ON CONFLICT (name) DO UPDATE SET
        password_hash = EXCLUDED.password_hash,
        policy = EXCLUDED.policy,
        configuration = EXCLUDED.configuration,
        is_disabled = FALSE;
    """
    psql(sql)


def authenticate_local(username: str, password: str) -> tuple[str, dict[str, Any]]:
    auth_header = (
        f'MediaBrowser Client="{LOCAL_CLIENT_NAME}", '
        f'Device="{LOCAL_DEVICE_NAME}", '
        f'DeviceId="{LOCAL_DEVICE_ID}", '
        f'Version="{LOCAL_CLIENT_VERSION}"'
    )
    url = api_url(LOCAL_URL, "/Users/AuthenticateByName")
    resp = requests.post(
        url,
        headers={
            "X-Emby-Authorization": auth_header,
            "X-Forwarded-For": "127.0.0.1",
        },
        json={"Username": username, "Pw": password},
        **request_kwargs(LOCAL_URL),
    )
    resp.raise_for_status()
    data = resp.json()
    return data["AccessToken"], data


def ensure_local_test_user(admin_token: str) -> str:
    users = get_json(LOCAL_URL, "/Users/Query", admin_token).get("Items", [])
    for user in users:
        if user.get("Name") == LOCAL_TEST_USER:
            return user["Id"]
    resp = post_json(
        LOCAL_URL,
        "/Users/New",
        admin_token,
        {"Name": LOCAL_TEST_USER, "Password": LOCAL_TEST_PASSWORD},
    )
    resp.raise_for_status()
    return resp.json()["Id"]


def first_user_id(base: str, token: str) -> str | None:
    users = get_json(base, "/Users/Query", token).get("Items", [])
    for user in users:
        user_id = user.get("Id")
        if user_id:
            return user_id
    return None


def ensure_local_library(admin_token: str, media_dir: pathlib.Path) -> str | None:
    folders = get_json(LOCAL_URL, "/Library/VirtualFolders/Query", admin_token).get("Items", [])
    for folder in folders:
        if folder.get("Name") == LOCAL_LIBRARY_NAME:
            lib_id = folder.get("Id") or folder.get("ItemId")
            collection_type = folder.get("CollectionType")
            locations = folder.get("Locations") or []
            if collection_type == "tvshows" and str(media_dir) in locations:
                return lib_id
            if lib_id:
                url = api_url(
                    LOCAL_URL,
                    f"/Library/VirtualFolders?{urlencode({'Id': lib_id, 'RefreshLibrary': 'false'})}",
                    admin_token,
                )
                resp = requests.delete(url, **request_kwargs(LOCAL_URL))
                resp.raise_for_status()
            break
    resp = post_json(
        LOCAL_URL,
        f"/Library/VirtualFolders?Name={quote_plus(LOCAL_LIBRARY_NAME)}&CollectionType=tvshows",
        admin_token,
        {
            "Name": LOCAL_LIBRARY_NAME,
            "CollectionType": "tvshows",
            "Paths": [str(media_dir)],
            "LibraryOptions": {"EnableRealtimeMonitor": False},
        },
    )
    resp.raise_for_status()
    folders = get_json(LOCAL_URL, "/Library/VirtualFolders/Query", admin_token).get("Items", [])
    for folder in folders:
        if folder.get("Name") == LOCAL_LIBRARY_NAME:
            return folder.get("Id") or folder.get("ItemId")
    return None


def media_episode_hint() -> tuple[int, int] | None:
    match = EPISODE_PATTERN.search(MEDIA_SOURCE.name)
    if not match:
        return None
    return int(match.group(1)), int(match.group(2))


def item_match_score(item: dict[str, Any], episode_hint: tuple[int, int] | None) -> tuple[int, int, str]:
    item_type = str(item.get("Type") or "")
    media_sources = item.get("MediaSources") if isinstance(item.get("MediaSources"), list) else []
    score = 0
    if item_type in {"Episode", "Movie", "Video"}:
        score += 100
    if media_sources:
        score += 50
    if item.get("Path"):
        score += 5
    if episode_hint and item_type == "Episode":
        season, episode = episode_hint
        if item.get("ParentIndexNumber") == season:
            score += 30
        if item.get("IndexNumber") == episode:
            score += 30
        if item.get("ParentIndexNumber") == season and item.get("IndexNumber") == episode:
            score += 200
    return score, len(media_sources), str(item.get("Name") or "")


def trigger_scan(admin_token: str) -> None:
    url = api_url(LOCAL_URL, "/Library/Refresh", admin_token)
    resp = requests.post(url, **request_kwargs(LOCAL_URL))
    if resp.status_code not in (200, 204):
        resp.raise_for_status()


def find_item(base: str, token: str, term: str) -> dict[str, Any] | None:
    query = urlencode(
        {
            "Recursive": "true",
            "SearchTerm": term,
            "IncludeItemTypes": "Movie,Episode,Video,Series",
            "Limit": "50",
            "Fields": "MediaSources,MediaStreams,Path,Chapters",
        }
    )
    data = get_json(base, f"/Items?{query}", token)
    items = data.get("Items", []) if isinstance(data, dict) else []
    if not items:
        return None
    episode_hint = media_episode_hint()
    return max(items, key=lambda item: item_match_score(item, episode_hint))


def wait_for_local_item(token: str, timeout_secs: int = 180) -> dict[str, Any] | None:
    deadline = time.time() + timeout_secs
    while time.time() < deadline:
        item = find_item(LOCAL_URL, token, LOCAL_SEARCH_TERM)
        if item:
            return item
        time.sleep(5)
    return None


def compare_endpoint_set(
    local_token: str,
    reference_token: str,
    local_item_id: str | None,
    reference_item_id: str | None,
    local_user_id: str | None,
    reference_user_id: str | None,
) -> tuple[list[HttpResult], list[HttpResult]]:
    common = [
        ("public-info", "GET", "/System/Info/Public", None),
        ("system-info", "GET", "/System/Info", "auth"),
        ("users-public", "GET", "/Users/Public", None),
        ("users-query", "GET", "/Users/Query", "auth"),
        ("media-folders", "GET", "/Library/MediaFolders", "auth"),
        ("virtual-folders", "GET", "/Library/VirtualFolders/Query", "auth"),
        (
            "items-search",
            "GET",
            f"/Items?{urlencode({'Recursive':'true','SearchTerm':'DOTA','IncludeItemTypes':'Movie,Episode,Video,Series','Limit':'5','Fields':'MediaSources,MediaStreams,Path,Chapters'})}",
            "auth",
        ),
    ]
    item_paths = [
        (
            "item-detail",
            "GET",
            "/Users/{user_id}/Items/{id}?Fields=MediaSources,MediaStreams,Path,Chapters",
            "auth-user",
        ),
        ("playback-info", "POST", "/Items/{id}/PlaybackInfo", "auth"),
        ("stream-head", "HEAD", "/Videos/{id}/stream.mp4?Static=true", "auth"),
        ("stream-range", "GET", "/Videos/{id}/stream.mp4?Static=true", "auth-range"),
        ("thumbnail-set", "GET", "/Items/{id}/ThumbnailSet?Width=320", "auth-slow"),
        ("bif-range", "GET", "/Videos/{id}/index.bif?Width=320", "auth-range-slow"),
        ("hls-master", "GET", "/Videos/{id}/master.m3u8", "auth-slow"),
        ("hls-subtitles", "GET", "/Videos/{id}/subtitles.m3u8", "auth"),
        ("additional-parts", "GET", "/Videos/{id}/AdditionalParts", "auth"),
    ]

    def run_side(
        base: str,
        token: str,
        item_id: str | None,
        user_id: str | None,
        side: str,
    ) -> list[HttpResult]:
        results: list[HttpResult] = []
        for name, method, path, auth in common:
            results.append(http_call(f"{side}:{name}", base, method, path, token if auth else None))
        if item_id:
            for name, method, path, auth in item_paths:
                if "{user_id}" in path and not user_id:
                    continue
                headers = {}
                timeout = TIMEOUT
                if "range" in (auth or ""):
                    headers["Range"] = "bytes=0-1023"
                if "slow" in (auth or ""):
                    timeout = max(TIMEOUT, 180)
                request_body = {} if method == "POST" else None
                results.append(
                    http_call(
                        f"{side}:{name}",
                        base,
                        method,
                        path.replace("{id}", item_id).replace("{user_id}", user_id or ""),
                        token,
                        headers=headers,
                        body=request_body,
                        timeout=timeout,
                    )
                )
        return results

    return (
        run_side(LOCAL_URL, local_token, local_item_id, local_user_id, "local"),
        run_side(REFERENCE_URL, reference_token, reference_item_id, reference_user_id, "reference"),
    )


def write_report(
    local_results: list[HttpResult],
    reference_results: list[HttpResult],
    local_item: dict[str, Any] | None,
    reference_item: dict[str, Any] | None,
    setup_notes: list[str],
) -> None:
    REPORT_PATH.parent.mkdir(parents=True, exist_ok=True)
    lines = [
        "# Emby Reference Comparison Report",
        "",
        f"- Reference: `{redact(REFERENCE_URL)}`",
        f"- Local: `{LOCAL_URL}`",
        f"- Local media dir: `{MEDIA_DIR}`",
        f"- Local item: `{(local_item or {}).get('Name', 'not found')}` / `{(local_item or {}).get('Id', '')}`",
        f"- Reference search item: `{(reference_item or {}).get('Name', 'not found')}` / `{(reference_item or {}).get('Id', '')}`",
        "",
        "## Setup Notes",
        "",
    ]
    lines.extend(f"- {redact(note)}" for note in setup_notes)
    lines.extend(
        [
            "",
            "## Endpoint Results",
            "",
            "| Side | Case | Method | Path | Status | ms | Type | Length | Shape/Error |",
            "|---|---|---|---|---:|---:|---|---:|---|",
        ]
    )
    for result in local_results + reference_results:
        side, _, case = result.name.partition(":")
        status = "" if result.status is None else str(result.status)
        elapsed = "" if result.elapsed_ms is None else str(result.elapsed_ms)
        shape = result.error or result.body_shape
        lines.append(
            "| "
            + " | ".join(
                [
                    side,
                    case,
                    result.method,
                    f"`{redact(result.path)}`",
                    status,
                    elapsed,
                    result.content_type or "",
                    result.content_length or "",
                    redact(shape).replace("|", "\\|"),
                ]
            )
            + " |"
        )

    by_case: dict[str, dict[str, HttpResult]] = {}
    for result in local_results + reference_results:
        side, _, case = result.name.partition(":")
        by_case.setdefault(case, {})[side] = result
    observations: list[str] = []
    for case, sides in sorted(by_case.items()):
        local = sides.get("local")
        ref = sides.get("reference")
        if local and ref and local.status != ref.status:
            observations.append(
                f"- `{case}` status differs: local `{local.status}`, reference `{ref.status}`."
            )
    if observations:
        lines.extend(["", "## Immediate Observations", "", *observations])
    REPORT_PATH.write_text("\n".join(lines) + "\n")


def main() -> int:
    if not REFERENCE_API_KEY:
        print("REFERENCE_EMBY_API_KEY is required", file=sys.stderr)
        return 2
    setup_notes: list[str] = []
    media_dir = prepare_media_dir()
    setup_notes.append(f"Prepared local media directory {media_dir}")

    seed_admin()
    setup_notes.append(f"Seeded local admin user {LOCAL_ADMIN_USER}")

    local_admin_token, local_auth = authenticate_local(LOCAL_ADMIN_USER, LOCAL_ADMIN_PASSWORD)
    os.environ["LOCAL_ADMIN_TOKEN"] = local_admin_token
    setup_notes.append("Authenticated local admin")

    test_user_id = ensure_local_test_user(local_admin_token)
    setup_notes.append(f"Ensured local test user {LOCAL_TEST_USER} ({test_user_id}) through API")

    library_id = ensure_local_library(local_admin_token, media_dir)
    setup_notes.append(f"Ensured local test library {LOCAL_LIBRARY_NAME} ({library_id or 'unknown id'})")

    trigger_scan(local_admin_token)
    setup_notes.append("Triggered local library refresh")

    local_item = wait_for_local_item(local_admin_token)
    setup_notes.append(
        f"Local search result: {(local_item or {}).get('Name', 'not found')} ({(local_item or {}).get('Id', '')})"
    )
    reference_item = find_item(REFERENCE_URL, REFERENCE_API_KEY, REFERENCE_SEARCH_TERM)
    setup_notes.append(
        f"Reference search result: {(reference_item or {}).get('Name', 'not found')} ({(reference_item or {}).get('Id', '')})"
    )
    local_user_id = (
        ((local_auth or {}).get("User") or {}).get("Id")
        or test_user_id
        or first_user_id(LOCAL_URL, local_admin_token)
    )
    reference_user_id = first_user_id(REFERENCE_URL, REFERENCE_API_KEY)
    setup_notes.append(f"Local item-detail user id: {local_user_id or 'not found'}")
    setup_notes.append(f"Reference item-detail user id: {reference_user_id or 'not found'}")

    local_results, reference_results = compare_endpoint_set(
        local_admin_token,
        REFERENCE_API_KEY,
        (local_item or {}).get("Id"),
        (reference_item or {}).get("Id"),
        local_user_id,
        reference_user_id,
    )
    write_report(local_results, reference_results, local_item, reference_item, setup_notes)
    print(f"Wrote {REPORT_PATH}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
