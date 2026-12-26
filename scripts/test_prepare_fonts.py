"""Offline regression tests for the shared release and local font stage."""

import hashlib
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest
import zipfile


ROOT = Path(__file__).resolve().parents[1]
DOCKER = ROOT / "docker"


class FontManifestTest(unittest.TestCase):
    def test_pinned_assets_match_cover_generator(self):
        names = set()
        for line in (DOCKER / "fonts.sha256").read_text().splitlines():
            digest, name, spec = line.split()
            self.assertRegex(digest, r"^[0-9a-f]{64}$")
            self.assertNotIn(name, names)
            names.add(name)
            self.assertRegex(spec, r"^https://(raw\.githubusercontent\.com|github\.com)/")
            self.assertNotRegex(spec, r"/(main|master|HEAD|latest)/")
            if "/google/fonts/" in spec:
                self.assertRegex(spec, r"/google/fonts/[0-9a-f]{40}/")
        source = ROOT / "crates/emby-media/src/cover_generator/fonts.rs"
        expected = set(re.findall(r'file_name: "([^"]+\.(?:otf|ttf))"', source.read_text()))
        self.assertSetEqual({name for name in names if "/" not in name}, expected)
        self.assertGreaterEqual(sum(name.startswith("licenses/") for name in names), 9)


class PrepareFontsTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.script = shutil.copy(DOCKER / "prepare-fonts.sh", self.root)
        self.calls = self.root / "calls"
        self.cache = self.root / "cache"
        self.output = self.root / "fonts"
        curl = self.root / "curl"
        curl.write_text("""#!/bin/bash
set -eu
url="${@: -3:1}"
echo "$url" >> calls
case "$url" in
    https://cdn.jsdelivr.net/*) printf 'bad mirror response' > "${!#}" ;;
    https://raw.githubusercontent.com/*) printf 'origin' > "${!#}" ;;
    https://example.org/*.zip) cp source.zip "${!#}" ;;
    *) exit 22 ;;
esac
""")
        curl.chmod(0o755)

    def prepare(self, rows, cached=True, success=True):
        manifest = "".join(f"{hashlib.sha256(data).hexdigest()} {name} {url}\n"
                           for data, name, url in rows)
        (self.root / "fonts.sha256").write_text(manifest)
        args = ["bash", self.script, self.output]
        if cached:
            args.append(self.cache)
        result = subprocess.run(args, cwd=self.root, capture_output=True, text=True,
                                env={**os.environ, "PATH": f"{self.root}:{os.environ['PATH']}"})
        self.assertEqual(result.returncode == 0, success, result.stderr)
        return result

    def test_repairs_corruption_falls_back_and_reuses_cache(self):
        self.cache.mkdir()
        (self.cache / "a.ttf").write_bytes(b"broken")
        (self.cache / "extra").touch()
        url = "https://raw.githubusercontent.com/org/repo/v1/a.ttf"
        rows = [(b"origin", "a.ttf", url)]
        self.prepare(rows)
        self.assertEqual(self.calls.read_text().splitlines(),
                         ["https://cdn.jsdelivr.net/gh/org/repo@v1/a.ttf", url])
        self.assertEqual((self.cache / "a.ttf").read_bytes(), b"origin")
        self.calls.unlink()
        shutil.rmtree(self.output)
        self.prepare(rows)
        self.assertFalse(self.calls.exists())
        self.assertEqual((self.output / "a.ttf").read_bytes(), b"origin")
        self.assertFalse((self.output / "extra").exists())

    def test_local_build_shares_archive_for_different_members(self):
        with zipfile.ZipFile(self.root / "source.zip", "w") as archive:
            archive.writestr("a.otf", b"font")
            archive.writestr("LICENSE", b"license")
        url = "https://example.org/font.zip"
        self.prepare([(b"font", "a.otf", url),
                      (b"license", "licenses/a.txt", url + "#LICENSE")], cached=False)
        self.assertEqual(self.calls.read_text().splitlines(), [url])
        self.assertEqual((self.output / "licenses/a.txt").read_bytes(), b"license")

    def test_rejects_wrong_hash_before_publishing(self):
        result = self.prepare([(b"expected", "a.ttf", "https://raw.githubusercontent.com/o/r/v1/a.ttf")],
                              success=False)
        self.assertIn("SHA-256 mismatch", result.stderr)
        self.assertFalse((self.output / "a.ttf").exists())
        self.assertFalse((self.cache / "a.ttf").exists())
