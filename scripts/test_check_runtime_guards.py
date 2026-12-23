"""Unit tests for scripts/check-runtime-guards.py."""

from __future__ import annotations

import importlib.util
import io
import pathlib
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout

GUARD_SCRIPT = pathlib.Path(__file__).resolve().with_name("check-runtime-guards.py")


def load_guard_module():
    if not GUARD_SCRIPT.exists():
        raise ModuleNotFoundError(f"Missing module file: {GUARD_SCRIPT}")
    spec = importlib.util.spec_from_file_location("check_runtime_guards", GUARD_SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


class RuntimeGuardTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.guard = load_guard_module()

    def run_guard(self, source: str) -> tuple[int, str]:
        with tempfile.TemporaryDirectory() as root:
            path = pathlib.Path(root) / "crates/emby-api/src/lib.rs"
            path.parent.mkdir(parents=True)
            path.write_text(source + "\n", encoding="utf-8")
            output = io.StringIO()
            with redirect_stdout(output), redirect_stderr(output):
                status = self.guard.main(["--root", root])
            return status, output.getvalue()

    def assert_violation(self, source: str, line: int) -> None:
        status, output = self.run_guard(source)
        self.assertEqual(status, 1, output)
        self.assertRegex(output, rf"crates/emby-api/src/lib\.rs:{line}: [^:\n]+: \S")

    def test_reports_production_blocking_io(self) -> None:
        self.assert_violation("use std::fs;", 1)
        for call in (
            'std::fs::read_to_string("config.toml")',
            "std::thread::sleep(std::time::Duration::from_secs(1))",
            'std::process::Command::new("ffmpeg")',
            'std::net::TcpStream::connect("127.0.0.1:80")',
            'reqwest::blocking::get("https://example.com")',
            'Path::new("/a").exists()',
            "some_path.exists()",
        ):
            with self.subTest(call=call):
                self.assert_violation(f"async fn handler() {{\n    let _ = {call};\n}}", 2)

    def test_reports_blocking_path_alias_and_tempfile_calls(self) -> None:
        for source in (
            "async fn f(p: &Path) { let _ = p.try_exists(); }",
            "async fn f(path: &Path) { let metadata = path; let _ = metadata.is_dir(); }",
            'use std as s; fn f() { let _ = s::fs::read("/a"); }',
            "async fn f() { let _ = tempfile::tempfile(); }",
            "async fn f() { let _ = tempfile::NamedTempFile::new(); }",
            "fn f(p: &Path) { let metadata = p; metadata.is_file(); }",
            "fn f(p: &Path) { let ft = p; ft.is_dir(); }",
        ):
            with self.subTest(source=source):
                self.assert_violation(source, 1)

    def test_metadata_binding_requires_evidence_after_shadowing(self) -> None:
        for binding in ("let meta = p", "let meta = tokio::fs::metadata(p).await.map(|_| p)?"):
            source = f"""async fn f(p: &Path) {{
    let meta = tokio::fs::metadata(p).await?;
    {binding};
    meta.is_file();
}}"""
            self.assert_violation(source, 4)

    def test_reports_qualified_path_and_aliased_tempfile(self) -> None:
        self.assert_violation("fn f(p: &Path) { Path::try_exists(p); }", 1)
        self.assert_violation(
            "use tempfile::NamedTempFile as Temp;\nfn f() { Temp::new(); }", 2
        )
        self.assert_violation("use std as s;\nfn f() { s::fs::read(p); }", 2)

    def test_reports_function_complexity_suppressions_without_reason(self) -> None:
        for source in (
            "#[allow(clippy::cognitive_complexity)] fn f() {}",
            "#[expect(clippy::cognitive_complexity)] fn f() {}",
        ):
            with self.subTest(source=source):
                self.assert_violation(source, 1)

    def test_reports_blocking_calls_through_imported_std_modules(self) -> None:
        for source in (
            "use std::thread; fn f() { thread::sleep(d); }",
            'use std::process; fn f() { let _ = process::Command::new("ls"); }',
            'use std::net; fn f() { let _ = net::UdpSocket::bind("0.0.0.0:0"); }',
        ):
            with self.subTest(source=source):
                self.assert_violation(source, 1)

    def test_aliases_are_scoped_and_support_grouped_imports(self) -> None:
        for binding, call in (
            ("thread as worker", "worker::sleep(d)"),
            ("process as child", 'child::Command::new("ls")'),
            ("net::{self as sockets}", "sockets::TcpListener::bind(addr)"),
            ("net as sockets", "sockets::TcpStream::connect(addr)"),
        ):
            self.assert_violation(f"use std::{{{binding}}};\nfn f() {{ {call}; }}", 2)
        self.assert_violation("fn f() { worker::sleep(d); }\nuse std::thread as worker;", 1)
        status, output = self.run_guard("""
mod outer { use std::net; }
use tokio::net;
async fn f() { net::TcpListener::bind(addr).await; }
""")
        self.assertEqual(status, 0, output)

    def test_metadata_exemptions_do_not_hide_path_checks(self) -> None:
        for expression in (
            "tokio::time::timeout(d, p.metadata()).await",
            "tokio::fs::metadata(p).await.is_ok_and(|info| p.is_file())",
            "tokio::fs::metadata(p).await.map(|_| p).is_ok_and(|value| value.is_dir())",
            "tokio::fs::metadata(p).await.is_ok_and(|p| p.is_dir()); p.is_dir()",
        ):
            self.assert_violation(f"async fn f(p: &Path) {{ {expression}; }}", 1)
        status, output = self.run_guard("""
async fn f(p: &Path) {
    tokio::fs::metadata(p).await.ok().is_some_and(|details| { details.is_file() });
    let details = tokio::fs::metadata(p).await?;
    let kind = details.file_type();
    kind.is_dir();
    let handle = tokio::fs::File::open(p).await?;
    tokio::time::timeout(d, handle.metadata()).await;
}
""")
        self.assertEqual(status, 0, output)

    def test_lint_reasons_and_restricted_module_visibility(self) -> None:
        for attribute in ("allow", "expect"):
            suppression = f'#[{attribute}(clippy::expect_used, reason = "static regex")]'
            self.assert_violation(f"{suppression} pub(in crate::outer) mod inner {{}}", 1)
            self.assert_violation(f'#[{attribute}(clippy::expect_used, reason = "")] fn f() {{}}', 1)
            status, output = self.run_guard(f"{suppression} pub(in crate::outer) fn f() {{}}")
            self.assertEqual(status, 0, output)

    def test_allows_async_metadata_in_predicates_and_timeouts(self) -> None:
        for source in (
            "async fn f(p: &Path) { let _ = tokio::fs::metadata(p).await.is_ok_and(|info| info.is_dir()); }",
            "async fn f(file: tokio::fs::File) { let _ = tokio::time::timeout(d, file.metadata()).await; }",
        ):
            with self.subTest(source=source):
                status, output = self.run_guard(source)
                self.assertEqual(status, 0, output)

    def test_reports_forbidden_function_lint_suppressions(self) -> None:
        for source in (
            "pub(in crate::outer) mod inner { #[allow(clippy::expect_used)] fn f() {} }",
            '#[expect(clippy::unwrap_used, reason = "no")] fn f() {}',
            "#[allow(clippy::expect_used)] fn f() {}",
            "#[expect(clippy::expect_used)] fn f() {}",
        ):
            with self.subTest(source=source):
                self.assert_violation(source, 1)

    def test_reports_forbidden_clippy_allows(self) -> None:
        for attribute in (
            "#![allow(clippy::unwrap_used)]",
            "#![allow(clippy::expect_used)]",
            "#![allow(clippy::cognitive_complexity)]",
            "#[allow(clippy::unwrap_used)]",
        ):
            with self.subTest(attribute=attribute):
                self.assert_violation(f"{attribute}\nfn helper() {{}}", 1)

    def test_reports_grouped_imports_and_multiline_paths(self) -> None:
        for source in (
            "use std::net::{IpAddr, UdpSocket as StdUdpSocket};",
            "use std::{io, fs::{self, Metadata}};",
            "use std::{net::{SocketAddr, TcpListener}, sync::Arc};",
            "use reqwest::{Client, blocking as sync};",
            'std /* comment */ ::fs::\n    read("data");',
        ):
            with self.subTest(source=source):
                self.assert_violation(source, 1)

    def test_path_methods_and_metadata_receivers(self) -> None:
        methods = ("is_dir", "is_file", "metadata", "symlink_metadata", "canonicalize", "read_dir")
        for method in methods:
            with self.subTest(method=method):
                self.assert_violation(f"fn check(p: &Path) {{ p.{method}(); }}", 1)
                self.assert_violation(f'fn check() {{ Path::new("x").{method}(); }}', 1)
        status, output = self.run_guard("""\
use std::fs::{FileType, Metadata, Permissions};
async fn inspect(info: &Metadata, path: &Path) {
    let _ = info.is_file();
    let _ = tokio::fs::metadata(path).await.unwrap_or_else(fallback).is_dir();
    let _ = path_to_entry(path).file_type().await?.is_file();
}""")
        self.assertEqual(status, 0, output)

    def test_ignores_nonblocking_code_types_comments_and_strings(self) -> None:
        for source in (
            'async fn probe() { let _ = tokio::fs::metadata("/a").await; }',
            "fn inspect(meta: &std::fs::Metadata) {}",
            "fn inspect(kind: std::fs::FileType) {}",
            "async fn probe(file: tokio::fs::File) { let _ = file.metadata().await; }",
            'fn route() { let _ = ROUTE_TRIE.canonicalize("/a"); }',
            "// std::fs::remove_file",
            'const EXAMPLE: &str = "std::fs::write";',
        ):
            with self.subTest(source=source):
                status, output = self.run_guard(source)
                self.assertEqual(status, 0, output)

    def test_ignores_test_only_modules_and_functions(self) -> None:
        helper = 'fn helper() {\n    let _ = std::fs::write("a", b"data");\n}'
        for source in (
            f"#[cfg(test)]\nmod tests {{\n{helper}\n}}",
            f"#[cfg(all(test, unix))]\nmod tests {{\n{helper}\n}}",
            f"#[cfg(test)]\n{helper}",
        ):
            with self.subTest(source=source):
                status, output = self.run_guard(source)
                self.assertEqual(status, 0, output)

    def test_literals_nested_comments_and_cfg_end_at_the_right_token(self) -> None:
        source = r'''/* /* a */ std::fs::read("b"); */
#[cfg(all(unix, test))]
#[tokio::test]
async fn helper() {
    let braces = ('}', b'{', '\u{7d}');
    let text = br##"} "# std::fs::read("x")"##;
    if true { std::fs::write("a", b""); }
}
#[cfg(not(test))]
fn live<'a>(p: &'a Path) {
    let s = "\" // runtime-guard: allow-blocking(boot)";
    p.exists();
}'''
        status, output = self.run_guard(source.replace("p.exists();", ""))
        self.assertEqual(status, 0, output)
        self.assert_violation(source, 12)
        self.assert_violation("#[cfg(any(test, unix))]\nuse std::fs;", 2)

    def test_marker_is_local_and_never_disables_lint_checks(self) -> None:
        marker = "// runtime-guard: allow-blocking(boot)"
        self.assert_violation(f"fn boot() {{ {marker}\n    std::fs::read(p);\n}}\nuse std::fs;", 4)
        self.assert_violation(f"fn boot() {{ std::fs::read(p); {marker}\n    p.exists();\n}}", 2)
        self.assert_violation(f"{marker}\nasync fn f() {{ std::fs::read(p); }}", 2)
        self.assert_violation(f"{marker}\nfn boot() {{\n    async {{ std::fs::read(p); }};\n}}", 3)
        self.assert_violation(f"{marker}\nfn boot() {{\n    #![allow(clippy::expect_used)]\n}}", 3)
        self.assert_violation("#![allow(dead_code,\n    clippy::cognitive_complexity)]", 1)

    def test_scans_crates_recursively_excluding_test_build_and_example_files(self) -> None:
        with tempfile.TemporaryDirectory() as root:
            for name in (
                "crates/a/build.rs",
                "crates/a/src/tests.rs",
                "crates/a/src/test_mock.rs",
                "crates/a/examples/demo.rs",
                "tests/integration.rs",
                "crates/b/src/nested/live.rs",
            ):
                path = pathlib.Path(root) / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("use std::fs;\n", encoding="utf-8")
            output = io.StringIO()
            with redirect_stdout(output), redirect_stderr(output):
                status = self.guard.main(["--root", root])
            self.assertEqual(status, 1, output.getvalue())
            self.assertIn("crates/b/src/nested/live.rs:1:", output.getvalue())
            self.assertEqual(output.getvalue().count(".rs:"), 1, output.getvalue())

    def test_allows_inline_marker_and_annotated_sync_helper(self) -> None:
        source = """\
fn read() {
    let _ = std::fs::read_to_string("a"); // runtime-guard: allow-blocking(spawn_blocking)
}
// runtime-guard: allow-blocking(boot)
fn boot() {
    if Path::new("/a").exists() {
        let _ = std::fs::read_to_string("/a");
    }
    let _ = std::fs::read_to_string("/b");
}"""
        status, output = self.run_guard(source)
        self.assertEqual(status, 0, output)

    def test_allow_blocking_on_async_fn_does_not_suppress_violation(self) -> None:
        marker = "// runtime-guard: allow-blocking(reason)"
        for signature in (
            f"{marker}\nasync fn handler() {{",
            f"async fn handler() {{ {marker}",
        ):
            with self.subTest(signature=signature):
                source = signature + '\n    let _ = std::fs::read_to_string("/a");\n}'
                self.assert_violation(source, signature.count("\n") + 2)


if __name__ == "__main__":
    unittest.main()
