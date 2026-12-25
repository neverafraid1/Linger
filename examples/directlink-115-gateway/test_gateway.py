#!/usr/bin/env python3
"""Unit and HTTP integration tests for examples/directlink-115-gateway/gateway.py."""

from __future__ import annotations

import base64
import json
import threading
import time
import unittest
import urllib.error
import urllib.parse
import urllib.request
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import gateway as gw


def _mock_m115_server_encrypt(plaintext: bytes, client_key: bytes, server_key: bytes) -> str:
    """Inverse of gw.m115_decode for deterministic unit tests (using raw RSA test bypass)."""
    body = bytearray(plaintext)
    gw._xor_transform(body, gw._xor_derive_key(client_key, 4))
    body.reverse()
    gw._xor_transform(body, gw._xor_derive_key(server_key, 12))
    return base64.b64encode(server_key + bytes(body)).decode("ascii")


class TestCookieAndPath(unittest.TestCase):
    def test_parse_cookie_valid_and_invalid(self) -> None:
        valid = "UID=12345_A1_1700000000; CID=abcdef123456; SEID=9988776655"
        self.assertEqual(gw.parse_cookie(f"  {valid}  "), valid)

        for bad in [
            "",
            "UID=123; CID=456",
            "UID=1; UID=2; CID=3; SEID=4",
            "UID=1; CID=2; SEID=3\nInjected: yes",
        ]:
            with self.assertRaises(gw.CookieInvalidError):
                gw.parse_cookie(bad)

    def test_map_local_path(self) -> None:
        prefixes = ("/CloudNAS/CloudDrive/115", "/media/115")
        self.assertEqual(
            gw.map_local_path("/CloudNAS/CloudDrive/115/影视库/电影/盗梦空间.mkv", prefixes),
            "/影视库/电影/盗梦空间.mkv",
        )
        self.assertEqual(
            gw.map_local_path("/media/115/Anime/Frieren.mkv", prefixes, "/影视库"),
            "/影视库/Anime/Frieren.mkv",
        )
        # Non-matching prefix returns None (clean 204 fallback)
        self.assertIsNone(gw.map_local_path("/local/movies/foo.mkv", prefixes))
        # Path traversal is rejected
        self.assertIsNone(gw.map_local_path("/CloudNAS/CloudDrive/115/../secret.mkv", prefixes))
        self.assertIsNone(gw.map_local_path("/CloudNAS/CloudDrive/115/a//b.mkv", prefixes))

    def test_m115_encode_produces_valid_base64_and_decode_roundtrip(self) -> None:
        key = gw.m115_generate_key()
        encoded = gw.m115_encode(b'{"pickcode":"abc1234567890defg"}', key)
        raw = base64.b64decode(encoded)
        self.assertEqual(len(raw), gw._M115_KEY_LEN)

        # Verify XOR layer parity independently of RSA private key
        server_key = gw.m115_generate_key()
        sample = b'{"1001":{"pick_code":"abc1234567890defg","url":{"url":"https://cdn.example/video.mkv?t=9999999999"}}}'
        orig_rsa_decrypt = gw._rsa_decrypt
        try:
            gw._rsa_decrypt = lambda data: data  # type: ignore[assignment]
            wire = _mock_m115_server_encrypt(sample, key, server_key)
            self.assertEqual(gw.m115_decode(wire, key), sample)
        finally:
            gw._rsa_decrypt = orig_rsa_decrypt  # type: ignore[assignment]


class TestGatewayHTTPIntegration(unittest.TestCase):
    def setUp(self) -> None:
        self.state = {
            "getid_calls": 0,
            "list_calls": 0,
            "search_calls": 0,
            "downurl_calls": 0,
            "last_ua": "",
            "last_cookie": "",
            "force_stale_once": False,
            "force_429": False,
            "large_dir": False,
            "current_pickcode": "pc1234567890abcde",
        }
        state = self.state
        self.orig_rsa_decrypt = gw._rsa_decrypt
        self.orig_m115_encode = gw.m115_encode

        # Record keys passed into m115_encode so our mock 115 server can reply validly.
        last_key: list[bytes] = []

        def fake_encode(plaintext: bytes, key: bytes) -> str:
            last_key.clear()
            last_key.append(key)
            return base64.b64encode(plaintext).decode("ascii")

        gw.m115_encode = fake_encode  # type: ignore[assignment]
        gw._rsa_decrypt = lambda data: data  # type: ignore[assignment]

        class Mock115Handler(BaseHTTPRequestHandler):
            def log_message(self, format, *args):
                return

            def _json(self, code: int, obj: dict):
                raw = json.dumps(obj).encode("utf-8")
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_GET(self):
                state["last_cookie"] = self.headers.get("Cookie", "")
                if state["force_429"]:
                    self._json(429, {"state": False})
                    return
                parsed = urllib.parse.urlsplit(self.path)
                qs = urllib.parse.parse_qs(parsed.query)
                if parsed.path == "/files/getid":
                    state["getid_calls"] += 1
                    p = qs.get("path", [""])[0]
                    if p == "Movies/SciFi":
                        self._json(200, {"state": True, "id": "555"})
                    else:
                        self._json(200, {"state": True, "id": "0"})
                elif parsed.path == "/files":
                    state["list_calls"] += 1
                    if state["large_dir"]:
                        self._json(200, {"state": True, "cid": "555", "count": 250, "data": []})
                        return
                    self._json(
                        200,
                        {
                            "state": True,
                            "cid": "555",
                            "count": 2,
                            "data": [
                                {
                                    "fid": "1001",
                                    "cid": "555",
                                    "n": "Inception.mkv",
                                    "pc": state["current_pickcode"],
                                    "s": 123456,
                                },
                                {
                                    "fid": "1002",
                                    "cid": "555",
                                    "n": "Interstellar.mkv",
                                    "pc": "pc2222222222abcde",
                                    "s": 654321,
                                },
                            ],
                        },
                    )
                elif parsed.path == "/files/search":
                    state["search_calls"] += 1
                    self._json(
                        200,
                        {
                            "state": True,
                            "count": 1,
                            "data": [
                                {
                                    "fid": "1001",
                                    "cid": "555",
                                    "n": "Inception.mkv",
                                    "pc": state["current_pickcode"],
                                    "s": 123456,
                                }
                            ],
                        },
                    )
                else:
                    self._json(404, {"state": False})

            def do_POST(self):
                state["last_ua"] = self.headers.get("User-Agent", "")
                state["last_cookie"] = self.headers.get("Cookie", "")
                if state["force_429"]:
                    self._json(429, {"state": False})
                    return
                parsed = urllib.parse.urlsplit(self.path)
                if parsed.path != "/app/chrome/downurl":
                    self._json(404, {"state": False})
                    return
                length = int(self.headers.get("Content-Length", "0"))
                _ = self.rfile.read(length)
                state["downurl_calls"] += 1
                if state["force_stale_once"]:
                    state["force_stale_once"] = False
                    state["current_pickcode"] = "pc9999999999fresh"
                    self._json(200, {"state": False, "errno": 50003})
                    return

                expiry = int(time.time()) + 1200
                fid = "1001" if state["downurl_calls"] != 2 else "1002"
                # Return matching file id based on cached lookup
                pc = state["current_pickcode"]
                if "Interstellar" in state.get("expect_file", ""):
                    fid = "1002"
                    pc = "pc2222222222abcde"
                else:
                    fid = "1001"
                resp_obj = {
                    fid: {
                        "pick_code": pc,
                        "url": {
                            "url": f"https://cdn115.example/stream/{fid}.mkv?t={expiry}&ua={urllib.parse.quote(state['last_ua'], safe='')}"
                        },
                    }
                }
                wire = _mock_m115_server_encrypt(
                    json.dumps(resp_obj).encode("utf-8"),
                    last_key[0],
                    b"0123456789abcdef",
                )
                self._json(200, {"state": True, "data": wire})

        self.mock_115 = ThreadingHTTPServer(("127.0.0.1", 0), Mock115Handler)
        threading.Thread(target=self.mock_115.serve_forever, daemon=True).start()
        mock_base = f"http://127.0.0.1:{self.mock_115.server_address[1]}"

        self.cfg = gw.GatewayConfig(
            listen_addr="127.0.0.1:0",
            cookie="UID=99_A1_1; CID=cidval; SEID=seidval",
            path_prefixes=("/CloudNAS/CloudDrive/115",),
            remote_prefix="",
            auth_token="test-secret-token",
            web_base=mock_base,
            app_base=mock_base,
            link_cache_ttl_sec=600,
            file_cache_ttl_sec=3600,
            dir_cache_ttl_sec=3600,
            min_request_interval_ms=0,
            cooldown_sec=300,
            request_timeout_sec=5.0,
        )
        self.gateway = gw.P115Gateway(self.cfg)
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), gw.make_handler(self.gateway))
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.base_url = f"http://127.0.0.1:{self.server.server_address[1]}"

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.mock_115.shutdown()
        self.mock_115.server_close()
        gw._rsa_decrypt = self.orig_rsa_decrypt  # type: ignore[assignment]
        gw.m115_encode = self.orig_m115_encode  # type: ignore[assignment]

    def _post_resolve(self, payload: dict, token: str | None = "test-secret-token"):
        headers = {"Content-Type": "application/json"}
        if token is not None:
            headers["Authorization"] = f"Bearer {token}"
        req = urllib.request.Request(
            self.base_url + "/resolve",
            data=json.dumps(payload).encode("utf-8"),
            headers=headers,
            method="POST",
        )
        try:
            with urllib.request.urlopen(req, timeout=5) as resp:
                raw = resp.read()
                return resp.status, json.loads(raw.decode("utf-8")) if raw else None
        except urllib.error.HTTPError as exc:
            return exc.code, None

    def test_auth_health_resolve_sibling_cache_and_ua_separation(self) -> None:
        # Healthz works without auth
        with urllib.request.urlopen(self.base_url + "/healthz", timeout=5) as resp:
            self.assertEqual(resp.status, 200)
            self.assertEqual(json.loads(resp.read().decode("utf-8"))["status"], "ok")

        # Missing or wrong Bearer token returns 401
        code, _ = self._post_resolve({"path": "/CloudNAS/CloudDrive/115/Movies/SciFi/Inception.mkv"}, token=None)
        self.assertEqual(code, HTTPStatus.UNAUTHORIZED)

        # Non-matching path prefix returns clean 204 fallback
        code, body = self._post_resolve({"path": "/local/other/video.mkv"})
        self.assertEqual(code, HTTPStatus.NO_CONTENT)
        self.assertIsNone(body)

        # First resolve hits getid + list + downurl
        code, body = self._post_resolve(
            {"path": "/CloudNAS/CloudDrive/115/Movies/SciFi/Inception.mkv", "user_agent": "LinlangPlayer/1.0"}
        )
        self.assertEqual(code, HTTPStatus.OK)
        self.assertIn("https://cdn115.example/stream/1001.mkv", body["url"])
        self.assertEqual(body["ttl_seconds"], 600)
        self.assertEqual(self.state["last_ua"], "LinlangPlayer/1.0")
        self.assertEqual(self.state["getid_calls"], 1)
        self.assertEqual(self.state["list_calls"], 1)
        self.assertEqual(self.state["downurl_calls"], 1)

        # Repeat resolve with same UA hits link cache (0 upstream calls)
        code, body2 = self._post_resolve(
            {"path": "/CloudNAS/CloudDrive/115/Movies/SciFi/Inception.mkv", "user_agent": "LinlangPlayer/1.0"}
        )
        self.assertEqual(code, HTTPStatus.OK)
        self.assertEqual(body2["url"], body["url"])
        self.assertEqual(self.state["downurl_calls"], 1)

        # Different UA reuses file cache (0 getid/list calls) but fetches UA-bound link
        code, body3 = self._post_resolve(
            {"path": "/CloudNAS/CloudDrive/115/Movies/SciFi/Inception.mkv", "user_agent": "VLC/3.0"}
        )
        self.assertEqual(code, HTTPStatus.OK)
        self.assertIn("VLC%2F3.0", body3["url"])
        self.assertEqual(self.state["getid_calls"], 1)
        self.assertEqual(self.state["list_calls"], 1)
        self.assertEqual(self.state["downurl_calls"], 2)

        # Sibling file in same directory already cached for free!
        self.state["expect_file"] = "Interstellar"
        code, body4 = self._post_resolve(
            {"path": "/CloudNAS/CloudDrive/115/Movies/SciFi/Interstellar.mkv", "user_agent": "LinlangPlayer/1.0"}
        )
        self.assertEqual(code, HTTPStatus.OK)
        self.assertIn("/1002.mkv", body4["url"])
        self.assertEqual(self.state["list_calls"], 1)

    def test_stale_pickcode_retries_once_and_429_trips_cooldown(self) -> None:
        self.state["force_stale_once"] = True
        code, body = self._post_resolve(
            {"path": "/CloudNAS/CloudDrive/115/Movies/SciFi/Inception.mkv", "user_agent": "Player/1"}
        )
        self.assertEqual(code, HTTPStatus.OK)
        self.assertIsNotNone(body)
        self.assertEqual(self.state["downurl_calls"], 2)
        self.assertEqual(self.state["list_calls"], 2)

        # 429 triggers cooldown and returns clean 204 fallback without hammering upstream
        self.state["force_429"] = True
        code, _ = self._post_resolve(
            {"path": "/CloudNAS/CloudDrive/115/Movies/SciFi/Inception.mkv", "user_agent": "Player/2"}
        )
        self.assertEqual(code, HTTPStatus.NO_CONTENT)
        self.assertGreater(self.gateway.cooldown_remaining_sec(), 0)
        calls_before = self.state["downurl_calls"]
        code, _ = self._post_resolve(
            {"path": "/CloudNAS/CloudDrive/115/Movies/SciFi/Inception.mkv", "user_agent": "Player/3"}
        )
        self.assertEqual(code, HTTPStatus.NO_CONTENT)
        self.assertEqual(self.state["downurl_calls"], calls_before)

    def test_large_directory_falls_back_to_exact_search(self) -> None:
        self.state["large_dir"] = True
        code, body = self._post_resolve(
            {"path": "/CloudNAS/CloudDrive/115/Movies/SciFi/Inception.mkv", "user_agent": "Player/Search"}
        )
        self.assertEqual(code, HTTPStatus.OK)
        self.assertIn("/1001.mkv", body["url"])
        self.assertEqual(self.state["search_calls"], 1)


if __name__ == "__main__":
    unittest.main()
