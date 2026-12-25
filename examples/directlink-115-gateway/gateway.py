#!/usr/bin/env python3
"""Minimal single-cookie 115 DirectLink 302 gateway for Linlang.

Zero third-party dependencies (Python 3.10+ standard library only).
Implements Linlang's POST /resolve protocol so beginners can enable 115 302
direct playback with a single COOKIE_115 environment variable.
"""

from __future__ import annotations

import base64
import hashlib
import hmac
import json
import logging
import os
import posixpath
import secrets
import signal
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from collections import OrderedDict
from dataclasses import dataclass
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, Callable, Generic, TypeVar

# ── m115 cipher (RSA-1024 + XOR envelope for /app/chrome/downurl) ─────────────

_M115_N = int(
    "8686980c0f5a24c4b9d43020cd2c22703ff3f450756529058b1cf88f09b86021"
    "36477198a6e2683149659bd122c33592fdb5ad47944ad1ea4d36c6b172aad633"
    "8c3bb6ac6227502d010993ac967d1aef00f0c8e038de2e4d3bc2ec368af2e9f1"
    "0a6f1eda4f7262f136420c07c331b871bf139f74f3010e3c4fe57df3afb71683",
    16,
)
_M115_E = 0x10001
_M115_KEY_LEN = _M115_N.bit_length() // 8  # 128 bytes

_XOR_KEY_SEED = bytes(
    [
        0xF0, 0xE5, 0x69, 0xAE, 0xBF, 0xDC, 0xBF, 0x8A,
        0x1A, 0x45, 0xE8, 0xBE, 0x7D, 0xA6, 0x73, 0xB8,
        0xDE, 0x8F, 0xE7, 0xC4, 0x45, 0xDA, 0x86, 0xC4,
        0x9B, 0x64, 0x8B, 0x14, 0x6A, 0xB4, 0xF1, 0xAA,
        0x38, 0x01, 0x35, 0x9E, 0x26, 0x69, 0x2C, 0x86,
        0x00, 0x6B, 0x4F, 0xA5, 0x36, 0x34, 0x62, 0xA6,
        0x2A, 0x96, 0x68, 0x18, 0xF2, 0x4A, 0xFD, 0xBD,
        0x6B, 0x97, 0x8F, 0x4D, 0x8F, 0x89, 0x13, 0xB7,
        0x6C, 0x8E, 0x93, 0xED, 0x0E, 0x0D, 0x48, 0x3E,
        0xD7, 0x2F, 0x88, 0xD8, 0xFE, 0xFE, 0x7E, 0x86,
        0x50, 0x95, 0x4F, 0xD1, 0xEB, 0x83, 0x26, 0x34,
        0xDB, 0x66, 0x7B, 0x9C, 0x7E, 0x9D, 0x7A, 0x81,
        0x32, 0xEA, 0xB6, 0x33, 0xDE, 0x3A, 0xA9, 0x59,
        0x34, 0x66, 0x3B, 0xAA, 0xBA, 0x81, 0x60, 0x48,
        0xB9, 0xD5, 0x81, 0x9C, 0xF8, 0x6C, 0x84, 0x77,
        0xFF, 0x54, 0x78, 0x26, 0x5F, 0xBE, 0xE8, 0x1E,
        0x36, 0x9F, 0x34, 0x80, 0x5C, 0x45, 0x2C, 0x9B,
        0x76, 0xD5, 0x1B, 0x8F, 0xCC, 0xC3, 0xB8, 0xF5,
    ]
)

_XOR_CLIENT_KEY = bytes(
    [0x78, 0x06, 0xAD, 0x4C, 0x33, 0x86, 0x5D, 0x18, 0x4C, 0x01, 0x3F, 0x46]
)

_NOT_FOUND_CODES = {"20018", "31003", "50015", "70005", "70008", "90008", "430004", "50003"}
_LOOKUP_MISS_CODES = {"10014", "20009", "20013"}

MAX_REQUEST_BODY_BYTES = 64 * 1024
MAX_UPSTREAM_BODY_BYTES = 2 * 1024 * 1024
DEFAULT_USER_AGENT = "Mozilla/5.0"

log = logging.getLogger("linlang-115-gateway")


def _xor_derive_key(seed: bytes, size: int) -> bytes:
    return bytes(
        ((seed[i] + _XOR_KEY_SEED[size * i]) & 0xFF) ^ _XOR_KEY_SEED[size * (size - i - 1)]
        for i in range(size)
    )


def _xor_transform(data: bytearray, key: bytes) -> None:
    data_size = len(data)
    key_size = len(key)
    mod = data_size % 4
    for i in range(mod):
        data[i] ^= key[i % key_size]
    for i in range(mod, data_size):
        data[i] ^= key[(i - mod) % key_size]


def _rsa_encrypt(raw: bytes) -> bytes:
    out = bytearray()
    max_slice = _M115_KEY_LEN - 11
    for pos in range(0, len(raw), max_slice):
        chunk = raw[pos : pos + max_slice]
        pad_len = _M115_KEY_LEN - len(chunk) - 3
        pad = bytes((b % 0xFF) + 1 for b in secrets.token_bytes(pad_len))
        block = b"\x00\x02" + pad + b"\x00" + chunk
        enc = pow(int.from_bytes(block, "big"), _M115_E, _M115_N)
        out.extend(enc.to_bytes(_M115_KEY_LEN, "big"))
    return bytes(out)


def _rsa_decrypt(raw: bytes) -> bytes:
    out = bytearray()
    for pos in range(0, len(raw), _M115_KEY_LEN):
        chunk = raw[pos : pos + _M115_KEY_LEN]
        dec_int = pow(int.from_bytes(chunk, "big"), _M115_E, _M115_N)
        dec_len = max(1, (dec_int.bit_length() + 7) // 8)
        dec = dec_int.to_bytes(dec_len, "big")
        sep = dec.find(b"\x00", 1)
        if sep != -1:
            out.extend(dec[sep + 1 :])
    return bytes(out)


def m115_generate_key() -> bytes:
    return secrets.token_bytes(16)


def m115_encode(plaintext: bytes, key: bytes) -> str:
    if len(key) != 16:
        raise ValueError("m115 key must be 16 bytes")
    payload = bytearray(plaintext)
    _xor_transform(payload, _xor_derive_key(key, 4))
    payload.reverse()
    _xor_transform(payload, _XOR_CLIENT_KEY)
    return base64.b64encode(_rsa_encrypt(key + bytes(payload))).decode("ascii")


def m115_decode(encoded_b64: str, key: bytes) -> bytes:
    if len(key) != 16:
        raise ValueError("m115 key must be 16 bytes")
    raw = base64.b64decode(encoded_b64)
    decrypted = _rsa_decrypt(raw)
    if len(decrypted) < 16:
        raise ValueError("decrypted m115 payload too short")
    server_key = decrypted[:16]
    body = bytearray(decrypted[16:])
    _xor_transform(body, _xor_derive_key(server_key, 12))
    body.reverse()
    _xor_transform(body, _xor_derive_key(key, 4))
    return bytes(body)


# ── Configuration & path validation ───────────────────────────────────────────


class GatewayError(Exception):
    pass


class CookieInvalidError(GatewayError):
    pass


class FileNotFoundInCloudError(GatewayError):
    pass


class StalePickcodeError(GatewayError):
    pass


class CooldownActiveError(GatewayError):
    pass


class UpstreamError(GatewayError):
    pass


def parse_cookie(raw: str) -> str:
    if len(raw) > 16384:
        raise CookieInvalidError("COOKIE_115 exceeds 16 KiB")
    cleaned = raw.strip()
    if not cleaned:
        raise CookieInvalidError("COOKIE_115 is empty")
    for ch in cleaned:
        code = ord(ch)
        if code < 32 or code == 127:
            raise CookieInvalidError("COOKIE_115 contains invalid control characters")
    fields: dict[str, str] = {}
    for part in cleaned.split(";"):
        part = part.strip()
        if "=" not in part:
            continue
        k, v = part.split("=", 1)
        k = k.strip()
        v = v.strip()
        if k in ("UID", "CID", "SEID") and k in fields:
            raise CookieInvalidError(f"COOKIE_115 contains duplicate {k}")
        fields[k] = v
    missing = [k for k in ("UID", "CID", "SEID") if not fields.get(k)]
    if missing:
        raise CookieInvalidError(f"COOKIE_115 missing required fields: {', '.join(missing)}")
    return cleaned


def is_valid_cloud_path(path: str) -> bool:
    if not path.startswith("/") or path.endswith("/") or len(path) > 16384:
        return False
    if any(ord(ch) < 32 or ord(ch) == 127 for ch in path):
        return False
    parts = path[1:].split("/")
    return all(seg not in ("", ".", "..") for seg in parts)


def normalize_prefix(raw: str) -> str:
    s = raw.strip().replace("\\", "/")
    if not s or s == "/":
        return "/"
    return "/" + s.strip("/")


def map_local_path(
    raw_path: str,
    local_prefixes: tuple[str, ...],
    remote_prefix: str = "",
) -> str | None:
    if not raw_path or any(ord(ch) < 32 or ord(ch) == 127 for ch in raw_path):
        return None
    normalized = raw_path.strip().replace("\\", "/")
    if not normalized.startswith("/"):
        return None
    # Reject raw traversal segments before any prefix stripping.
    if any(seg in ("", ".", "..") for seg in normalized[1:].split("/")):
        return None

    matched_rel: str | None = None
    for prefix in local_prefixes:
        if prefix == "/":
            matched_rel = normalized
            break
        if normalized.startswith(prefix + "/"):
            matched_rel = normalized[len(prefix) :]
            break
    if matched_rel is None:
        return None

    if remote_prefix and remote_prefix != "/":
        cloud_path = remote_prefix + matched_rel
    else:
        cloud_path = matched_rel

    return cloud_path if is_valid_cloud_path(cloud_path) else None


@dataclass(frozen=True)
class GatewayConfig:
    listen_addr: str
    cookie: str
    path_prefixes: tuple[str, ...]
    remote_prefix: str
    auth_token: str
    web_base: str
    app_base: str
    link_cache_ttl_sec: int
    file_cache_ttl_sec: int
    dir_cache_ttl_sec: int
    min_request_interval_ms: int
    cooldown_sec: int
    request_timeout_sec: float

    @classmethod
    def from_env(cls) -> "GatewayConfig":
        cookie_raw = os.environ.get("COOKIE_115", "").strip()
        cookie_file = os.environ.get("COOKIE_115_FILE", "").strip()
        if not cookie_raw and cookie_file:
            with open(cookie_file, "r", encoding="utf-8") as fh:
                cookie_raw = fh.read(16385)
        cookie = parse_cookie(cookie_raw)

        raw_prefixes = os.environ.get("PATH_PREFIX", "/CloudNAS/CloudDrive/115")
        prefixes = tuple(
            sorted(
                {normalize_prefix(p) for p in raw_prefixes.split(",") if p.strip()},
                key=len,
                reverse=True,
            )
        )
        if not prefixes:
            prefixes = ("/",)

        raw_remote = os.environ.get("REMOTE_PREFIX", "").strip()
        remote_prefix = normalize_prefix(raw_remote) if raw_remote else ""
        if remote_prefix == "/":
            remote_prefix = ""

        return cls(
            listen_addr=os.environ.get("LISTEN_ADDR", "0.0.0.0:19803").strip() or "0.0.0.0:19803",
            cookie=cookie,
            path_prefixes=prefixes,
            remote_prefix=remote_prefix,
            auth_token=os.environ.get("AUTH_TOKEN", "").strip(),
            web_base=os.environ.get("P115_WEB_BASE", "https://webapi.115.com").rstrip("/"),
            app_base=os.environ.get("P115_APP_BASE", "https://proapi.115.com").rstrip("/"),
            link_cache_ttl_sec=max(30, min(1800, int(os.environ.get("LINK_CACHE_TTL_SEC", "900")))),
            file_cache_ttl_sec=max(60, int(os.environ.get("FILE_CACHE_TTL_SEC", "21600"))),
            dir_cache_ttl_sec=max(60, int(os.environ.get("DIR_CACHE_TTL_SEC", "3600"))),
            min_request_interval_ms=max(0, int(os.environ.get("MIN_REQUEST_INTERVAL_MS", "300"))),
            cooldown_sec=max(60, int(os.environ.get("COOLDOWN_MINUTES", "30")) * 60),
            request_timeout_sec=max(2.0, float(os.environ.get("REQUEST_TIMEOUT_SEC", "10"))),
        )


# ── Bounded LRU+TTL cache with single-flight deduplication ────────────────────

T = TypeVar("T")


class TTLCache(Generic[T]):
    def __init__(self, max_entries: int) -> None:
        self._max_entries = max_entries
        self._lock = threading.Lock()
        self._data: OrderedDict[Any, tuple[T, float]] = OrderedDict()

    def get(self, key: Any, now: float | None = None) -> tuple[T | None, float]:
        ts = time.monotonic() if now is None else now
        with self._lock:
            entry = self._data.get(key)
            if entry is None:
                return None, 0.0
            value, expires_at = entry
            if ts >= expires_at:
                del self._data[key]
                return None, 0.0
            self._data.move_to_end(key)
            return value, expires_at - ts

    def put(self, key: Any, value: T, ttl_sec: float, now: float | None = None) -> None:
        if ttl_sec <= 0:
            return
        ts = time.monotonic() if now is None else now
        with self._lock:
            self._data[key] = (value, ts + ttl_sec)
            self._data.move_to_end(key)
            while len(self._data) > self._max_entries:
                self._data.popitem(last=False)

    def delete(self, key: Any) -> None:
        with self._lock:
            self._data.pop(key, None)


class SingleFlight(Generic[T]):
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._inflight: dict[Any, tuple[threading.Event, list[Any]]] = {}

    def do(self, key: Any, fn: Callable[[], T]) -> T:
        with self._lock:
            existing = self._inflight.get(key)
            if existing is None:
                event = threading.Event()
                box: list[Any] = [None, None]  # [value, exc]
                self._inflight[key] = (event, box)
                leader = True
            else:
                event, box = existing
                leader = False

        if not leader:
            event.wait()
            if box[1] is not None:
                raise box[1]
            return box[0]

        try:
            box[0] = fn()
            return box[0]
        except BaseException as exc:
            box[1] = exc
            raise
        finally:
            with self._lock:
                self._inflight.pop(key, None)
            event.set()


# ── Single-cookie 115 client ──────────────────────────────────────────────────


@dataclass(frozen=True)
class CloudFile:
    file_id: str
    pickcode: str
    name: str
    size: int


@dataclass(frozen=True)
class DirectLinkResult:
    url: str
    ttl_seconds: int
    cache_hit: bool


def _json_str_num(value: Any) -> str:
    if isinstance(value, str):
        return value.strip()
    if isinstance(value, int) and not isinstance(value, bool):
        return str(value)
    return ""


def parse_signed_link(raw_url: str, max_ttl_sec: int, now_unix: float | None = None) -> tuple[str, int]:
    now = time.time() if now_unix is None else now_unix
    if not raw_url or any(ch in raw_url for ch in ("\r", "\n", "\t", " ")):
        raise UpstreamError("invalid download url")
    parsed = urllib.parse.urlsplit(raw_url)
    if parsed.scheme not in ("http", "https") or not parsed.hostname or parsed.username or parsed.password:
        raise UpstreamError("invalid download url")

    ttl = 30
    qs = urllib.parse.parse_qs(parsed.query)
    if "t" in qs and qs["t"]:
        try:
            expiry_unix = int(qs["t"][0])
        except ValueError as exc:
            raise UpstreamError("invalid download url expiry") from exc
        remaining = int(expiry_unix - now - 60)
        if remaining <= 0:
            raise UpstreamError("download url already expired")
        ttl = remaining

    ttl = max(30, min(ttl, max_ttl_sec))
    return raw_url, ttl


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


class P115Gateway:
    def __init__(self, cfg: GatewayConfig) -> None:
        self.cfg = cfg
        self._opener = urllib.request.build_opener(
            urllib.request.ProxyHandler({}),
            _NoRedirectHandler(),
        )
        self._dir_cache: TTLCache[str] = TTLCache(1024)
        self._file_cache: TTLCache[CloudFile] = TTLCache(8192)
        self._link_cache: TTLCache[str] = TTLCache(2048)

        self._dir_sf: SingleFlight[str] = SingleFlight()
        self._file_sf: SingleFlight[CloudFile] = SingleFlight()
        self._link_sf: SingleFlight[DirectLinkResult] = SingleFlight()

        self._gate_lock = threading.Lock()
        self._next_request_at = 0.0
        self._cooldown_until = 0.0
        self._cooldown_reason = ""

    def cooldown_remaining_sec(self) -> int:
        with self._gate_lock:
            rem = self._cooldown_until - time.monotonic()
            return max(0, int(rem))

    def _trip_cooldown(self, reason: str) -> None:
        with self._gate_lock:
            self._cooldown_until = time.monotonic() + self.cfg.cooldown_sec
            self._cooldown_reason = reason
        log.warning(
            "115 safety cooldown activated for %ds (reason=%s); falling back to direct play",
            self.cfg.cooldown_sec,
            reason,
        )

    def _wait_gate(self) -> None:
        interval = self.cfg.min_request_interval_ms / 1000.0
        with self._gate_lock:
            now = time.monotonic()
            if now < self._cooldown_until:
                raise CooldownActiveError(self._cooldown_reason or "cooldown")
            wait_for = self._next_request_at - now
            scheduled = max(now, self._next_request_at)
            self._next_request_at = scheduled + interval
        if wait_for > 0:
            time.sleep(wait_for)

    def _api_request(
        self,
        method: str,
        url: str,
        user_agent: str,
        form: dict[str, str] | None = None,
    ) -> dict[str, Any]:
        self._wait_gate()
        body: bytes | None = None
        headers = {
            "Cookie": self.cfg.cookie,
            "User-Agent": user_agent or DEFAULT_USER_AGENT,
            "Accept": "application/json",
        }
        if form is not None:
            body = urllib.parse.urlencode(form).encode("utf-8")
            headers["Content-Type"] = "application/x-www-form-urlencoded"

        req = urllib.request.Request(url, data=body, headers=headers, method=method)
        try:
            with self._opener.open(req, timeout=self.cfg.request_timeout_sec) as resp:
                status = resp.status
                raw = resp.read(MAX_UPSTREAM_BODY_BYTES + 1)
        except urllib.error.HTTPError as exc:
            status = exc.code
            if status in (401, 403, 405, 429):
                self._trip_cooldown(f"http_{status}")
                raise CooldownActiveError(f"http_{status}") from exc
            raise UpstreamError(f"http_{status}") from exc
        except (urllib.error.URLError, TimeoutError, OSError) as exc:
            raise UpstreamError("upstream_transport_error") from exc

        if status != 200 or len(raw) > MAX_UPSTREAM_BODY_BYTES:
            raise UpstreamError(f"unexpected_http_{status}")

        try:
            payload = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise UpstreamError("invalid_json") from exc
        if not isinstance(payload, dict):
            raise UpstreamError("invalid_json_object")

        state = payload.get("state")
        if state is not True and state != 1 and str(state).lower() != "true":
            code = ""
            for field in ("errno", "errNo", "errcode", "errCode", "code", "msg_code"):
                candidate = _json_str_num(payload.get(field))
                if candidate and candidate != "0":
                    code = candidate
                    break
            path_part = urllib.parse.urlsplit(url).path
            if code in _NOT_FOUND_CODES:
                if path_part == "/app/chrome/downurl":
                    raise StalePickcodeError(f"stale_code_{code}")
                raise FileNotFoundInCloudError(f"not_found_{code}")
            if code in _LOOKUP_MISS_CODES:
                raise FileNotFoundInCloudError(f"not_found_{code}")
            self._trip_cooldown(f"api_code_{code or 'unknown'}")
            raise CooldownActiveError(f"api_code_{code or 'unknown'}")

        return payload

    def _get_dir_id(self, directory: str) -> str:
        if directory == "/":
            return "0"
        cached, _ = self._dir_cache.get(directory)
        if cached is not None:
            return cached

        def _fetch() -> str:
            again, _ = self._dir_cache.get(directory)
            if again is not None:
                return again
            qs = urllib.parse.urlencode({"path": directory.lstrip("/")})
            data = self._api_request("GET", f"{self.cfg.web_base}/files/getid?{qs}", DEFAULT_USER_AGENT)
            cid = _json_str_num(data.get("id"))
            if not cid or cid == "0":
                raise FileNotFoundInCloudError("directory_not_found")
            self._dir_cache.put(directory, cid, self.cfg.dir_cache_ttl_sec)
            return cid

        return self._dir_sf.do(directory, _fetch)

    def _parse_listing_file(self, entry: dict[str, Any], expected_cid: str) -> CloudFile | None:
        fid = _json_str_num(entry.get("fid"))
        name = entry.get("n") if isinstance(entry.get("n"), str) else ""
        pickcode = entry.get("pc") if isinstance(entry.get("pc"), str) else ""
        cid = _json_str_num(entry.get("cid"))
        size_raw = _json_str_num(entry.get("s"))
        try:
            size = int(size_raw) if size_raw else 0
        except ValueError:
            size = 0
        if not fid or fid == "0" or not pickcode or not name or "/" in name:
            return None
        if cid and cid != expected_cid:
            return None
        return CloudFile(file_id=fid, pickcode=pickcode, name=name, size=size)

    def _search_in_dir(self, cid: str, name: str) -> CloudFile:
        qs = urllib.parse.urlencode(
            {
                "aid": "7",
                "cid": cid,
                "search_value": name,
                "limit": "200",
                "offset": "0",
                "type": "0",
            }
        )
        data = self._api_request("GET", f"{self.cfg.web_base}/files/search?{qs}", DEFAULT_USER_AGENT)
        entries = data.get("data")
        if not isinstance(entries, list):
            raise UpstreamError("invalid_search_response")
        matches: list[CloudFile] = []
        for entry in entries:
            if not isinstance(entry, dict):
                continue
            f = self._parse_listing_file(entry, cid)
            if f is not None and f.name == name:
                matches.append(f)
        if len(matches) == 1:
            return matches[0]
        raise FileNotFoundInCloudError("search_miss_or_ambiguous")

    def _find_file(self, remote_path: str) -> CloudFile:
        cached, _ = self._file_cache.get(remote_path)
        if cached is not None:
            return cached

        def _fetch() -> CloudFile:
            again, _ = self._file_cache.get(remote_path)
            if again is not None:
                return again
            directory = posixpath.dirname(remote_path)
            name = posixpath.basename(remote_path)
            cid = self._get_dir_id(directory)
            qs = urllib.parse.urlencode(
                {
                    "aid": "1",
                    "cid": cid,
                    "offset": "0",
                    "limit": "200",
                    "show_dir": "1",
                    "record_open_time": "0",
                    "o": "file_name",
                    "asc": "1",
                }
            )
            data = self._api_request("GET", f"{self.cfg.web_base}/files?{qs}", DEFAULT_USER_AGENT)
            entries = data.get("data")
            if not isinstance(entries, list):
                raise UpstreamError("invalid_list_response")
            total_str = _json_str_num(data.get("count"))
            total = int(total_str) if total_str.isdigit() else len(entries)

            if total > len(entries):
                found = self._search_in_dir(cid, name)
                self._file_cache.put(remote_path, found, self.cfg.file_cache_ttl_sec)
                return found

            name_counts: dict[str, int] = {}
            parsed_files: list[CloudFile] = []
            for entry in entries:
                if not isinstance(entry, dict):
                    continue
                n = entry.get("n") if isinstance(entry.get("n"), str) else ""
                if n:
                    name_counts[n] = name_counts.get(n, 0) + 1
                f = self._parse_listing_file(entry, cid)
                if f is not None:
                    parsed_files.append(f)

            matched: CloudFile | None = None
            for f in parsed_files:
                if name_counts.get(f.name, 0) != 1:
                    continue
                sibling_path = f"/{f.name}" if directory == "/" else f"{directory}/{f.name}"
                self._file_cache.put(sibling_path, f, self.cfg.file_cache_ttl_sec)
                if f.name == name:
                    matched = f

            if matched is None:
                raise FileNotFoundInCloudError("file_not_found")
            return matched

        return self._file_sf.do(remote_path, _fetch)

    def _fetch_downurl(self, cloud_file: CloudFile, user_agent: str) -> tuple[str, int]:
        key = m115_generate_key()
        body = json.dumps({"pickcode": cloud_file.pickcode}, separators=(",", ":")).encode("utf-8")
        encoded = m115_encode(body, key)
        endpoint = f"{self.cfg.app_base}/app/chrome/downurl?t={int(time.time())}"
        resp = self._api_request("POST", endpoint, user_agent, form={"data": encoded})
        enc_data = resp.get("data")
        if not isinstance(enc_data, str) or not enc_data:
            raise UpstreamError("missing_downurl_data")
        try:
            decoded = m115_decode(enc_data, key)
            parsed = json.loads(decoded.decode("utf-8"))
        except Exception as exc:
            raise UpstreamError("invalid_downurl_payload") from exc

        if not isinstance(parsed, dict) or len(parsed) != 1:
            raise UpstreamError("unexpected_downurl_map")
        fid, item = next(iter(parsed.items()))
        if cloud_file.file_id and str(fid) != cloud_file.file_id:
            raise UpstreamError("mismatched_file_id")
        if not isinstance(item, dict):
            raise UpstreamError("invalid_downurl_item")
        url_obj = item.get("url")
        raw_url = url_obj.get("url") if isinstance(url_obj, dict) else ""
        if not isinstance(raw_url, str) or not raw_url:
            raise UpstreamError("empty_downurl")
        return parse_signed_link(raw_url, self.cfg.link_cache_ttl_sec)

    def resolve(self, local_path: str, user_agent: str) -> DirectLinkResult | None:
        remote_path = map_local_path(local_path, self.cfg.path_prefixes, self.cfg.remote_prefix)
        if remote_path is None:
            return None
        ua = (user_agent or "").strip() or DEFAULT_USER_AGENT
        cache_key = (remote_path, ua)

        cached_url, rem = self._link_cache.get(cache_key)
        if cached_url is not None and rem >= 5:
            return DirectLinkResult(url=cached_url, ttl_seconds=int(rem), cache_hit=True)

        def _work() -> DirectLinkResult:
            again_url, again_rem = self._link_cache.get(cache_key)
            if again_url is not None and again_rem >= 5:
                return DirectLinkResult(url=again_url, ttl_seconds=int(again_rem), cache_hit=True)

            cloud_file = self._find_file(remote_path)
            try:
                signed_url, ttl_sec = self._fetch_downurl(cloud_file, ua)
            except StalePickcodeError:
                # Cached pickcode became stale (file replaced/moved): refresh once.
                self._file_cache.delete(remote_path)
                self._dir_cache.delete(posixpath.dirname(remote_path))
                fresh_file = self._find_file(remote_path)
                signed_url, ttl_sec = self._fetch_downurl(fresh_file, ua)

            self._link_cache.put(cache_key, signed_url, ttl_sec)
            return DirectLinkResult(url=signed_url, ttl_seconds=ttl_sec, cache_hit=False)

        return self._link_sf.do(cache_key, _work)


# ── HTTP Server ───────────────────────────────────────────────────────────────


def make_handler(gateway: P115Gateway):
    auth_token = gateway.cfg.auth_token

    class DirectLinkHandler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, format: str, *args: Any) -> None:
            # Suppress default stderr access log; we log structured safe messages.
            return

        def _send_json(self, status: int, body: dict[str, Any]) -> None:
            raw = json.dumps(body, ensure_ascii=False).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(raw)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(raw)

        def _send_no_content(self) -> None:
            self.send_response(HTTPStatus.NO_CONTENT)
            self.send_header("Content-Length", "0")
            self.send_header("Cache-Control", "no-store")
            self.end_headers()

        def _authorized(self) -> bool:
            if not auth_token:
                return True
            header = self.headers.get("Authorization", "")
            prefix = "Bearer "
            if not header.startswith(prefix):
                return False
            supplied = header[len(prefix) :].strip()
            return hmac.compare_digest(supplied.encode("utf-8"), auth_token.encode("utf-8"))

        def do_GET(self) -> None:
            path = urllib.parse.urlsplit(self.path).path
            if path == "/healthz":
                rem = gateway.cooldown_remaining_sec()
                self._send_json(
                    HTTPStatus.OK,
                    {"status": "ok", "cooldown_active": rem > 0, "cooldown_remaining_sec": rem},
                )
                return
            self._send_json(HTTPStatus.NOT_FOUND, {"error": "not found"})

        def do_POST(self) -> None:
            path = urllib.parse.urlsplit(self.path).path
            if path != "/resolve":
                self._send_json(HTTPStatus.NOT_FOUND, {"error": "not found"})
                return
            if not self._authorized():
                self._send_json(HTTPStatus.UNAUTHORIZED, {"error": "unauthorized"})
                return

            try:
                content_len = int(self.headers.get("Content-Length", "0"))
            except ValueError:
                self._send_json(HTTPStatus.BAD_REQUEST, {"error": "invalid content-length"})
                return
            if content_len <= 0 or content_len > MAX_REQUEST_BODY_BYTES:
                self._send_json(HTTPStatus.BAD_REQUEST, {"error": "request body out of range"})
                return

            raw = self.rfile.read(content_len)
            try:
                req = json.loads(raw.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                self._send_json(HTTPStatus.BAD_REQUEST, {"error": "invalid json"})
                return
            if not isinstance(req, dict):
                self._send_json(HTTPStatus.BAD_REQUEST, {"error": "expected json object"})
                return

            media_path = req.get("path") if isinstance(req.get("path"), str) else ""
            user_agent = req.get("user_agent") if isinstance(req.get("user_agent"), str) else ""
            if not media_path:
                self._send_no_content()
                return

            started = time.monotonic()
            try:
                result = gateway.resolve(media_path, user_agent)
            except (FileNotFoundInCloudError, CooldownActiveError, UpstreamError) as exc:
                latency_ms = int((time.monotonic() - started) * 1000)
                log.info("fallback path=%s reason=%s latency_ms=%d", media_path, exc, latency_ms)
                self._send_no_content()
                return
            except Exception:
                latency_ms = int((time.monotonic() - started) * 1000)
                log.exception("unexpected error resolving path=%s latency_ms=%d", media_path, latency_ms)
                self._send_no_content()
                return

            latency_ms = int((time.monotonic() - started) * 1000)
            if result is None:
                log.info("skip path=%s reason=prefix_mismatch latency_ms=%d", media_path, latency_ms)
                self._send_no_content()
                return

            target_host = urllib.parse.urlsplit(result.url).hostname or ""
            log.info(
                "redirect path=%s host=%s ttl=%ds cache_hit=%s latency_ms=%d",
                media_path,
                target_host,
                result.ttl_seconds,
                result.cache_hit,
                latency_ms,
            )
            self._send_json(
                HTTPStatus.OK,
                {"url": result.url, "ttl_seconds": result.ttl_seconds},
            )

    return DirectLinkHandler


def parse_listen_addr(addr: str) -> tuple[str, int]:
    if ":" not in addr:
        raise ValueError(f"invalid LISTEN_ADDR: {addr!r}")
    host, port_str = addr.rsplit(":", 1)
    return host or "0.0.0.0", int(port_str)


def main() -> int:
    logging.basicConfig(
        level=os.environ.get("LOG_LEVEL", "INFO").upper(),
        format="%(asctime)s %(levelname)s %(name)s: %(message)s",
    )
    try:
        cfg = GatewayConfig.from_env()
    except Exception as exc:
        log.error("configuration error: %s", exc)
        return 1

    host, port = parse_listen_addr(cfg.listen_addr)
    gateway = P115Gateway(cfg)
    server = ThreadingHTTPServer((host, port), make_handler(gateway))
    server.daemon_threads = True

    def _shutdown(_signum: int, _frame: Any) -> None:
        log.info("shutting down 115 direct-link gateway...")
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, _shutdown)
    signal.signal(signal.SIGINT, _shutdown)

    cookie_fingerprint = hashlib.sha256(cfg.cookie.encode("utf-8")).hexdigest()[:8]
    log.info(
        "listening on %s:%d prefixes=%s remote_prefix=%r auth=%s cookie_sha256=%s...",
        host,
        port,
        list(cfg.path_prefixes),
        cfg.remote_prefix or "/",
        "bearer" if cfg.auth_token else "none",
        cookie_fingerprint,
    )
    try:
        server.serve_forever()
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
