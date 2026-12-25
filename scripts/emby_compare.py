#!/usr/bin/env python3
"""Compare a local Linlang instance against a reference Emby server.

Secrets are read from environment variables or .emby-compare.env.local.
Set COMPARE_DATABASE_URL to the local fixture database if a new admin is needed.
The generated report redacts tokens and API keys.
"""

from __future__ import annotations

import argparse
import ipaddress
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
from urllib.parse import quote_plus, urlencode, urlsplit
from uuid import NAMESPACE_URL, uuid5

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


REFERENCE_URL = os.environ.get("REFERENCE_EMBY_URL", "").rstrip("/")
REFERENCE_API_KEY = os.environ.get("REFERENCE_EMBY_API_KEY", "")
LOCAL_URL = os.environ.get("LOCAL_EMBY_URL", "").rstrip("/")
DATABASE_URL = os.environ.get("COMPARE_DATABASE_URL", "")
LOCAL_ADMIN_USER = os.environ.get("LOCAL_ADMIN_USER", "compare-admin")
LOCAL_ADMIN_PASSWORD = os.environ.get("LOCAL_ADMIN_PASSWORD", "admin123")
LOCAL_TEST_PASSWORD = os.environ.get("LOCAL_TEST_PASSWORD", "compare123")
LOCAL_DEVICE_ID = os.environ.get("LOCAL_DEVICE_ID", "codex-audit-web-device")
LOCAL_DEVICE_NAME = os.environ.get("LOCAL_DEVICE_NAME", "Codex Audit Browser")
LOCAL_CLIENT_NAME = os.environ.get("LOCAL_CLIENT_NAME", "Emby Web")
LOCAL_CLIENT_VERSION = os.environ.get("LOCAL_CLIENT_VERSION", "4.10.3.0")
REFERENCE_SEARCH_TERM = os.environ.get("REFERENCE_SEARCH_TERM", "DOTA")
LOCAL_SEARCH_TERM = os.environ.get("LOCAL_SEARCH_TERM", "DOTA")
MEDIA_SOURCE = pathlib.Path(
    os.environ.get(
        "COMPARE_MEDIA_SOURCE",
        str(ROOT / "sample.mkv"),
    )
)
MEDIA_DIR = pathlib.Path(os.environ.get("COMPARE_MEDIA_DIR", str(ROOT / ".compare-run" / "media")))
# Keep defaults isolated across worktrees and stable across repeated comparisons.
FIXTURE_ID = uuid5(NAMESPACE_URL, MEDIA_DIR.resolve().as_uri()).hex[:12]
LOCAL_TEST_USER = os.environ.get("LOCAL_TEST_USER", f"linlang-compare-{FIXTURE_ID}")
LOCAL_LIBRARY_NAME = os.environ.get("LOCAL_LIBRARY_NAME", f"Linlang Compare {FIXTURE_ID}")
TIMEOUT = float(os.environ.get("COMPARE_TIMEOUT_SECS", "30"))
EPISODE_PATTERN = re.compile(r"[Ss](\d{1,2})[Ee](\d{1,2})")
COMPARE_PROXY = (
    os.environ.get("COMPARE_HTTP_PROXY")
    or os.environ.get("COMPARE_HTTPS_PROXY")
    or os.environ.get("REFERENCE_HTTP_PROXY")
)
REQUEST_PROXIES = {"http": COMPARE_PROXY, "https": COMPARE_PROXY} if COMPARE_PROXY else None


class SetupError(RuntimeError):
    """Fixture setup would affect existing data or cannot proceed safely."""


def origin(url: str) -> tuple[str, str, int]:
    parsed = urlsplit(url)
    if (
        parsed.scheme not in ("http", "https")
        or not parsed.hostname
        or parsed.username is not None
        or parsed.query
        or parsed.fragment
        or "\\" in url
    ):
        raise ValueError("Expected an HTTP(S) base URL without credentials, query or fragment")
    host = parsed.hostname.rstrip(".")
    if ":" in host:
        host = str(ipaddress.IPv6Address(host))
    else:
        host = host.encode("idna").decode("ascii").lower()
    port = parsed.port if parsed.port is not None else (443 if parsed.scheme == "https" else 80)
    return parsed.scheme, host, port


def arguments(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--local-url", default=LOCAL_URL, help="Local server (LOCAL_EMBY_URL)")
    parser.add_argument(
        "--reference-url", default=REFERENCE_URL, help="Reference server (REFERENCE_EMBY_URL)"
    )
    parser.add_argument(
        "--allow-destructive-setup",
        action="store_true",
        help="Allow replacing the local admin, deleting a conflicting library or sharing its path",
    )
    args = parser.parse_args(argv)
    args.local_url = args.local_url.strip().rstrip("/")
    args.reference_url = args.reference_url.strip().rstrip("/")
    if not args.local_url or not args.reference_url:
        parser.error("Set --local-url and --reference-url or LOCAL_EMBY_URL and REFERENCE_EMBY_URL")
    try:
        if origin(args.local_url) == origin(args.reference_url):
            parser.error("--local-url and --reference-url must have distinct origins (scheme, host, port)")
    except ValueError as exc:
        parser.error(str(exc))
    return args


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
    kwargs: dict[str, Any] = {"timeout": timeout, "allow_redirects": False}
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


def psql(sql: str) -> str:
    exe = shutil.which("psql") or "/opt/homebrew/opt/libpq/bin/psql"
    if not pathlib.Path(exe).exists() and not shutil.which(exe):
        raise SetupError("psql not found")
    try:
        return run([exe, DATABASE_URL, "-X", "-qAt", "-v", "ON_ERROR_STOP=1", "-c", sql])
    except subprocess.CalledProcessError:
        # The command line contains database credentials and a password hash.
        raise SetupError("Admin setup failed. Check COMPARE_DATABASE_URL and the local database.") from None


def sql_literal(value: str) -> str:
    return "'" + value.replace("'", "''") + "'"


def link_media_sample() -> None:
    dest = MEDIA_DIR / MEDIA_SOURCE.name
    if dest.exists() or dest.is_symlink():
        return
    try:
        dest.symlink_to(MEDIA_SOURCE)
    except OSError:
        shutil.copy2(MEDIA_SOURCE, dest)


def seed_admin(*, allow_destructive_setup: bool = False) -> tuple[str, dict[str, Any]]:
    # Most contract audits run against an already-started local Linlang server.
    # Avoid rebuilding the password-hash helper for every script invocation:
    # it is both needless and can contend with the server's development build.
    try:
        return authenticate_local(LOCAL_ADMIN_USER, LOCAL_ADMIN_PASSWORD)
    except requests.HTTPError as exc:
        # Missing users and incorrect passwords both produce 401. Never seed
        # accounts on an outage, a malformed response or a device restriction.
        if exc.response is None or exc.response.status_code != 401:
            raise

    if LOCAL_ADMIN_PASSWORD != "admin123":
        raise SetupError("Local admin login failed. Check LOCAL_ADMIN_USER and LOCAL_ADMIN_PASSWORD.")
    if not DATABASE_URL:
        raise SetupError(
            "Local admin login failed. Check the credentials or set COMPARE_DATABASE_URL "
            "to the disposable local database to seed an admin."
        )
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
    # Enforce the guard in the INSERT itself, including concurrent creations.
    conflict = "ON CONFLICT DO NOTHING"
    if allow_destructive_setup:
        conflict = """
        ON CONFLICT (name) DO UPDATE SET
            password_hash = EXCLUDED.password_hash,
            policy = EXCLUDED.policy,
            configuration = EXCLUDED.configuration,
            is_disabled = FALSE
        """
    sql = f"""
    INSERT INTO users (name, password_hash, policy, configuration, is_disabled)
    VALUES ({sql_literal(LOCAL_ADMIN_USER)}, {sql_literal(password_hash)},
            {sql_literal(json.dumps(policy))}::jsonb,
            {sql_literal(json.dumps(configuration))}::jsonb,
            FALSE)
    {conflict} RETURNING 1;
    """
    if psql(sql) != "1":
        raise SetupError(
            f"Refusing to overwrite existing account {LOCAL_ADMIN_USER!r}. "
            "Check LOCAL_ADMIN_USER and LOCAL_ADMIN_PASSWORD or use --allow-destructive-setup "
            "to replace a disposable account."
        )
    return authenticate_local(LOCAL_ADMIN_USER, LOCAL_ADMIN_PASSWORD)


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


def fixture_folder(
    admin_token: str, target: pathlib.Path, allow_destructive_setup: bool
) -> tuple[dict[str, Any], list[pathlib.Path]] | None:
    folders = get_json(LOCAL_URL, "/Library/VirtualFolders/Query", admin_token).get("Items")
    if not isinstance(folders, list):
        raise SetupError("Cannot query local libraries. Aborting setup.")
    matches = []
    for folder in folders:
        locations = [pathlib.Path(path).resolve() for path in folder.get("Locations") or []]
        if folder["Name"].casefold() == LOCAL_LIBRARY_NAME.casefold():
            matches.append((folder, locations))
        elif not allow_destructive_setup and any(
            target.is_relative_to(path) or path.is_relative_to(target) for path in locations
        ):
            raise SetupError(
                f"Media directory {target} overlaps library {folder['Name']!r}. "
                "Choose a separate COMPARE_MEDIA_DIR or explicitly allow sharing it "
                "with --allow-destructive-setup."
            )

    if len(matches) > 1:
        raise SetupError("Multiple libraries match LOCAL_LIBRARY_NAME. Choose a unique fixture name.")
    return matches[0] if matches else None


def require_library_id(value: str | int | None) -> str:
    library_id = str(value or "").strip()
    if not library_id:
        raise SetupError("Cannot resolve the fixture library ID. Aborting setup.")
    return library_id


def ensure_local_library(
    admin_token: str, media_dir: pathlib.Path, *, allow_destructive_setup: bool = False
) -> str:
    target = media_dir.resolve()
    match = fixture_folder(admin_token, target, allow_destructive_setup)
    if match:
        folder, locations = match
        lib_id = folder.get("Id") or folder.get("ItemId")
        if folder.get("CollectionType") == "tvshows" and locations == [target]:
            return require_library_id(lib_id)
        if not allow_destructive_setup:
            raise SetupError(
                f"Refusing to delete conflicting library {folder['Name']!r}. "
                "Choose a different LOCAL_LIBRARY_NAME or use --allow-destructive-setup "
                "to replace a disposable library."
            )
        lib_id = require_library_id(lib_id)
        url = api_url(
            LOCAL_URL,
            f"/Library/VirtualFolders?{urlencode({'Id': lib_id, 'RefreshLibrary': 'false'})}",
            admin_token,
        )
        resp = requests.delete(url, **request_kwargs(LOCAL_URL))
        resp.raise_for_status()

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
    match = fixture_folder(admin_token, target, allow_destructive_setup)
    if not match or match[0].get("CollectionType") != "tvshows" or match[1] != [target]:
        raise SetupError("Cannot resolve the newly created fixture library. Aborting setup.")
    folder, _ = match
    return require_library_id(folder.get("Id") or folder.get("ItemId"))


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


def trigger_scan(admin_token: str, library_id: str) -> None:
    query = urlencode({"LibraryId": require_library_id(library_id)})
    url = api_url(LOCAL_URL, f"/Library/Refresh?{query}", admin_token)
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


def main(argv: list[str] | None = None) -> int:
    global LOCAL_URL, REFERENCE_URL
    args = arguments(argv)
    LOCAL_URL, REFERENCE_URL = args.local_url, args.reference_url
    if not REFERENCE_API_KEY:
        print("REFERENCE_EMBY_API_KEY is required", file=sys.stderr)
        return 2
    try:
        return run_comparison(allow_destructive_setup=args.allow_destructive_setup)
    except SetupError as exc:
        print(f"Comparison setup failed: {exc}", file=sys.stderr)
        return 2


def run_comparison(*, allow_destructive_setup: bool) -> int:
    setup_notes: list[str] = []
    if not MEDIA_SOURCE.is_file():
        raise SetupError(f"Media source not found: {MEDIA_SOURCE}")
    MEDIA_DIR.mkdir(parents=True, exist_ok=True)

    local_admin_token, local_auth = seed_admin(allow_destructive_setup=allow_destructive_setup)
    os.environ["LOCAL_ADMIN_TOKEN"] = local_admin_token
    setup_notes.append(f"Authenticated local admin {LOCAL_ADMIN_USER}")

    library_id = ensure_local_library(
        local_admin_token, MEDIA_DIR, allow_destructive_setup=allow_destructive_setup
    )
    setup_notes.append(f"Ensured local test library {LOCAL_LIBRARY_NAME} ({library_id})")
    link_media_sample()
    setup_notes.append(f"Prepared local media directory {MEDIA_DIR}")

    test_user_id = ensure_local_test_user(local_admin_token)
    setup_notes.append(f"Ensured local test user {LOCAL_TEST_USER} ({test_user_id}) through API")

    trigger_scan(local_admin_token, library_id)
    setup_notes.append(f"Triggered refresh for fixture library {library_id}")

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
