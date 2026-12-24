"""Unit tests for scripts/check-arch-boundaries.py."""

from __future__ import annotations

import importlib.util
import io
import pathlib
import sys
import tempfile
import tomllib
import unittest
from contextlib import redirect_stderr, redirect_stdout

GUARD_SCRIPT = pathlib.Path(__file__).resolve().with_name("check-arch-boundaries.py")
APP = "crates/emby-app"
API = "crates/emby-api"
ROUTES = f"{API}/src/routes"
CEILING_RULE = "emby-api-route-complexity-ceiling"
DOCKER_RULE = "dockerfile-workspace-members"
DOCKERFILE = "docker/Dockerfile"


def load_guard_module():
    if not GUARD_SCRIPT.exists():
        raise ModuleNotFoundError(f"Missing module file: {GUARD_SCRIPT}")
    spec = importlib.util.spec_from_file_location("check_arch_boundaries", GUARD_SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


class ArchitectureBoundaryTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.guard = load_guard_module()

    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = pathlib.Path(directory.name)
        self.write(f"{APP}/Cargo.toml", '[dependencies]\nemby-db = { path = "../emby-db" }')
        self.write(f"{API}/Cargo.toml", '[dependencies]\nemby-app = { path = "../emby-app" }')
        self.write("crates/emby-db/Cargo.toml", "[dependencies]\nsqlx.workspace = true")
        self.write(f"{APP}/src/lib.rs", "pub use emby_db::models;")
        self.write(f"{API}/src/lib.rs", "use axum::Json;")

    def write(self, relative: str, source: str) -> None:
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(source + "\n", encoding="utf-8")

    def write_routes(self, declarations: str) -> None:
        self.write(f"{API}/src/lib.rs", "pub mod routes;")
        self.write(f"{ROUTES}/mod.rs", declarations)

    def run_guard(self, ceiling: int | None = None) -> tuple[int, str]:
        options = {} if ceiling is None else {"max_api_route_complexity_exemptions": ceiling}
        output = io.StringIO()
        with redirect_stdout(output), redirect_stderr(output):
            status = self.guard.main(["--root", str(self.root)], **options)
        return status, output.getvalue()

    def assert_clean(self, ceiling: int | None = None) -> None:
        status, output = self.run_guard(ceiling)
        self.assertEqual(status, 0, output)
        self.assertIn("0 violations", output)

    def assert_violation(
        self, path: str, line: int, rule: str, ceiling: int | None = None
    ) -> None:
        status, output = self.run_guard(ceiling)
        self.assertEqual(status, 1, output)
        self.assertIn(f"{path}:{line}: {rule}: ", output)
        self.assertEqual(output.count(f": {rule}: "), 1, output)

    def test_clean_workspace(self) -> None:
        self.write(f"{APP}/Cargo.toml", """\
[package]
name = "emby-app"
[dependencies]
tar.workspace = true
quick-xml = "0.41"
flate2 = { workspace = true }
[features]
axum = []
""")
        self.write(f"{API}/Cargo.toml", '[dependencies]\naxum = "0.8"\ntower-http = "0.7"')
        self.write("crates/emby-server/Cargo.toml", "[dependencies]\nemby-api.workspace = true")
        self.write(f"{ROUTES}/items.rs", "use sqlx_helper::Row;")
        self.write(f"{APP}/src/http.rs", "use tower_service::Service; use my_axum::Json;")
        self.assert_clean()

    def test_requires_app_manifest(self) -> None:
        path = f"{APP}/Cargo.toml"
        (self.root / path).unlink()
        self.assert_violation(path, 1, "emby-app-manifest")

    def test_dockerfile_requires_each_crate_manifest_and_placeholder(self) -> None:
        self.write("Cargo.toml", f'[workspace]\nmembers = ["{APP}", "crates/server"]')
        self.assert_clean()  # A workspace without a Dockerfile has no cache layer.
        server = '''COPY crates/server/Cargo.toml crates/server/
RUN mkdir -p crates/server/src && \\
    echo "fn main() {}" > crates/server/src/main.rs'''
        copy = f"COPY {APP}/Cargo.toml {APP}/"
        stub = f'RUN echo "pub fn placeholder() {{}}" > {APP}/src/lib.rs'
        self.write(DOCKERFILE, f"{server}\n{copy}\n{stub}\nRUN cargo build")
        self.assert_clean()

        for missing, source in (
            ("COPY", f"{server}\n# {copy}\n{stub}"),
            ("COPY", f"{server}\nCOPY {APP}/Cargo.toml crates/server/\n{stub}"),
            ("placeholder", f'{server}\n{copy}\n# {stub}\nRUN echo "> {APP}/src/lib.rs"'),
        ):
            with self.subTest(source=source):
                self.write(DOCKERFILE, f"{source}\nRUN cargo build")
                status, output = self.run_guard()
                self.assertEqual(status, 1, output)
                self.assertIn(f"{DOCKERFILE}:1: {DOCKER_RULE}: missing {missing}", output)
                self.assertIn(APP, output)
                self.assertIn("1 violations", output)

        self.write(DOCKERFILE, f"{server}\nRUN cargo build")
        status, output = self.run_guard()
        self.assertEqual(status, 1, output)
        self.assertEqual(output.count(f": {DOCKER_RULE}: "), 2, output)
        self.assertIn(f"{APP}/Cargo.toml", output)
        self.assertIn(f"{APP}/src/lib.rs", output)

    def test_dockerfile_requires_tests_manifest_and_integration_placeholder(self) -> None:
        self.write("Cargo.toml", '[workspace]\nmembers = ["tests"]')
        copy = "COPY tests/Cargo.toml tests/"
        stub = 'echo "" > tests/integration.rs'
        self.write(DOCKERFILE, f"{copy}\nRUN {stub} && cargo build")
        self.assert_clean()
        for missing, source in (
            ("tests/Cargo.toml", f"RUN {stub} && cargo build"),
            ("tests/integration.rs", f"{copy}\nRUN cargo build"),
            ("tests/integration.rs", f"{copy}\nRUN cargo build && {stub}"),
        ):
            with self.subTest(source=source):
                self.write(DOCKERFILE, source)
                status, output = self.run_guard()
                self.assertEqual(status, 1, output)
                self.assertIn(f"{DOCKER_RULE}: missing", output)
                self.assertIn(missing, output)
                self.assertIn("1 violations", output)

    def test_dockerfile_only_counts_copies_in_stage_before_first_build(self) -> None:
        self.write("Cargo.toml", f'[workspace]\nmembers = ["{APP}"]')
        copy = f"COPY {APP}/Cargo.toml {APP}/"
        builder = f'FROM rust AS builder\nRUN echo "" > {APP}/src/lib.rs && cargo build'
        for source in (
            f"{builder}\n{copy}\nRUN cargo build --release",
            f"{builder}\nFROM scratch AS runtime\n{copy}",
            f"FROM node AS web-builder\n{copy}\n{builder}",
        ):
            with self.subTest(source=source):
                self.write(DOCKERFILE, source)
                status, output = self.run_guard()
                self.assertEqual(status, 1, output)
                self.assertIn(f"{DOCKER_RULE}: missing {copy}", output)
                self.assertIn("1 violations", output)

    def test_repository_dockerfile_covers_workspace_before_first_build(self) -> None:
        root = self.guard.ROOT
        self.assertTrue((root / DOCKERFILE).is_file())
        workspace = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]
        self.assertEqual(list(self.guard.dockerfile_violations(root, workspace)), [])

    def test_dockerfile_without_build_has_no_cache_stage(self) -> None:
        self.write("Cargo.toml", f'[workspace]\nmembers = ["{APP}"]')
        self.write(DOCKERFILE, f'''FROM rust AS builder
COPY {APP}/Cargo.toml {APP}/
RUN echo "" > {APP}/src/lib.rs
# RUN cargo build
RUN echo "cargo build"''')
        self.assert_violation(DOCKERFILE, 1, DOCKER_RULE)

    def test_dockerfile_expands_workspace_globs_and_exclusions(self) -> None:
        self.write("Cargo.toml", """[workspace]
members = ["crates/*", "tools/*"]
exclude = ["crates/emby-db"]""")
        cache = "\n".join(
            f"COPY {member}/Cargo.toml {member}/\n"
            f"RUN echo 'pub fn placeholder() {{}}' > {member}/src/lib.rs"
            for member in (APP, API)
        )
        self.write(DOCKERFILE, f"{cache}\nRUN cargo build")
        self.assert_clean()
        self.write("tools/new/Cargo.toml", "[dependencies]")
        self.write(DOCKERFILE, f"{cache}\nCOPY tools/new/Cargo.toml tools/new/\nRUN cargo build")
        self.assert_violation(DOCKERFILE, 1, DOCKER_RULE)

    def test_app_manifest_rejects_http_and_upper_layers(self) -> None:
        path = f"{APP}/Cargo.toml"
        for table, dependency in (
            ("dependencies", 'axum = "0.8"'),
            ("dependencies", "tower-http.workspace = true"),
            ("dependencies", 'web = { package = "axum", version = "0.8" }'),
            ("dev-dependencies", "tower = { workspace = true }"),
            ("build-dependencies", 'emby-api = { path = "../emby-api" }'),
            ("target.'cfg(unix)'.dependencies", 'server = { package = "linlang-server" }'),
        ):
            with self.subTest(dependency=dependency):
                self.write(path, f"# Dependencies\n[{table}]\n{dependency}")
                self.assert_violation(path, 3, "emby-app-manifest")

    def test_api_manifest_rejects_database_archives_xml_and_server(self) -> None:
        path = f"{API}/Cargo.toml"
        for name in ("sqlx", "flate2", "tar", "quick-xml", "linlang-server"):
            with self.subTest(name=name):
                self.write(path, f"[dependencies]\n{name} = {{ workspace = true }}")
                self.assert_violation(path, 2, "emby-api-manifest")
        self.write(path, """\
[dependencies]
db = "1"
[target.'cfg(windows)'.dev-dependencies]
db = { package = "sqlx", version = "0.9" }
""")
        self.assert_violation(path, 4, "emby-api-manifest")

    def test_all_lower_crates_reject_upward_dependencies(self) -> None:
        for crate in (
            "emby-core", "emby-dto", "emby-db", "emby-media", "emby-scanner",
            "emby-metadata", "emby-clouddrive",
        ):
            path = f"crates/{crate}/Cargo.toml"
            for package in ("emby-app", "emby-api", "linlang-server"):
                with self.subTest(crate=crate, package=package):
                    self.write(path, f'[dependencies]\n{package} = {{ path = "../{package}" }}')
                    self.assert_violation(path, 2, "lower-crate-dag")
            self.write(path, "[dependencies]")
        path = "crates/emby-core/Cargo.toml"
        self.write(path, """\
[target.'cfg(unix)'.build-dependencies.adapter]
package = "emby-api"
path = "../emby-api"
""")
        self.assert_violation(path, 1, "lower-crate-dag")

    def test_inherited_workspace_alias_only_applies_when_used(self) -> None:
        self.write("Cargo.toml", '[workspace.dependencies]\nweb = { package = "axum" }')
        self.assert_clean()
        path = f"{APP}/Cargo.toml"
        self.write(path, "[dev-dependencies]\nweb.workspace = true")
        self.assert_violation(path, 2, "emby-app-manifest")

    def test_api_rejects_production_sqlx_paths_and_imports(self) -> None:
        path = f"{API}/src/nested/service.rs"
        for source in (
            'fn fetch() { sqlx::query("select 1"); }',
            "use sqlx;",
            "pub use ::sqlx as db;",
            "extern crate sqlx as db;",
            "use {std::io, sqlx as db};",
            "use r#sqlx /* comment */ ::\n    PgPool;",
            "#[sqlx::query] fn fetch() {}",
        ):
            with self.subTest(source=source):
                self.write(path, f"// use sqlx;\n{source}")
                self.assert_violation(path, 2, "emby-api-no-sqlx")

    def test_ignores_nested_comments_and_literals_in_both_crates(self) -> None:
        source = r'''// use sqlx; use tower;
/* outer /* nested */ extern crate axum; sqlx::query(); */
fn examples<'a>(value: &'a str) {
    let quoted = "\" sqlx::query // axum::Json";
    let raw = r##"sqlx::query("x") "# tower_http::trace"##;
    let bytes = br#"use tower; extern crate sqlx;"#;
    let chars = ('"', b'{', '\u{7d}');
}'''
        for crate in (API, APP):
            self.write(f"{crate}/src/examples.rs", source)
        self.assert_clean()

    def test_api_skips_only_test_items_and_preserves_lines(self) -> None:
        path = f"{ROUTES}/nested.rs"
        source = r'''#[cfg(all(unix, test))]
#[allow(dead_code)]
pub(crate) mod tests {
    fn nested() { let _ = ('}', r#"}"#); sqlx::query("x"); }
}
#[cfg(test)] use sqlx::{PgPool, Row};
#[test] fn example() { use sqlx; }
mod local { #![cfg(test)] extern crate sqlx; }
#[cfg(test)] fn helper(x: [u8; 2]) { sqlx::query("y"); }'''
        self.write(path, source)
        self.write_routes("mod items { #[cfg(test)] mod tests; }")
        self.write(f"{ROUTES}/items/tests.rs", "use sqlx;")
        self.assert_clean()
        for cfg in ("not(test)", "any(test, unix)"):
            with self.subTest(cfg=cfg):
                self.write(path, f"{source}\n#[cfg({cfg})]\nuse sqlx;")
                self.assert_violation(path, 11, "emby-api-no-sqlx")

    def test_api_test_filenames_alone_never_exempt_production(self) -> None:
        for declaration, file in (
            ("mod tests;", "tests.rs"),
            ("pub(crate) mod test_mock;", "test_mock.rs"),
            ("mod tests { mod helper; }", "tests/helper.rs"),
            ("", "tests/orphan.rs"),
        ):
            with self.subTest(file=file):
                self.write_routes(declaration)
                path = f"{ROUTES}/{file}"
                self.write(path, "use sqlx::Row;")
                self.assert_violation(path, 1, "emby-api-no-sqlx")
                self.write(path, "#[expect(clippy::cognitive_complexity)] fn f() {}")
                self.assert_violation(path, 1, CEILING_RULE, ceiling=0)
                self.write(path, "")

    def test_api_external_test_modules_inherit_parent_gates(self) -> None:
        self.write_routes("#[cfg(test)] pub(crate) mod tests;\nmod service;")
        self.write(f"{ROUTES}/tests.rs", "mod helper;\nuse sqlx::Row;")
        self.write(f"{ROUTES}/tests/helper.rs", "#[expect(clippy::cognitive_complexity)] fn f() {}")
        self.write(f"{ROUTES}/service.rs", "#[cfg(all(test, unix))] mod fixtures;")
        self.write(f"{ROUTES}/service/fixtures/mod.rs", "mod db;")
        self.write(f"{ROUTES}/service/fixtures/db.rs", "use sqlx;")
        self.assert_clean(ceiling=0)

    def test_api_any_production_declaration_wins_even_across_roots(self) -> None:
        self.write(f"{API}/src/lib.rs", "#[cfg(test)] mod tests;")
        self.write(f"{API}/src/tests/mod.rs", "mod helper;")
        path = f"{API}/src/tests/helper.rs"
        self.write(path, "use sqlx::Row;")
        self.assert_clean()
        for gate in (
            "", "#[cfg(not(test))]", "#[cfg(any(test, unix))]",
            "#[cfg_attr(test, allow(dead_code))]",
        ):
            with self.subTest(gate=gate):
                self.write(f"{API}/src/main.rs", f"{gate} mod tests;")
                self.assert_violation(path, 1, "emby-api-no-sqlx")

    def test_api_test_only_path_does_not_exempt_default_module(self) -> None:
        self.write_routes('#[cfg_attr(test, path = "test_mock.rs")] mod service;')
        self.write(f"{ROUTES}/test_mock.rs", "use sqlx;")
        self.assert_clean()
        path = f"{ROUTES}/service.rs"
        self.write(path, "use sqlx;")
        self.assert_violation(path, 1, "emby-api-no-sqlx")
        self.write(path, "")
        self.write_routes('#[cfg(test)] mod test_mock;\n#[path = r#"../routes/test_mock.rs"#] mod live;')
        self.assert_violation(f"{ROUTES}/test_mock.rs", 1, "emby-api-no-sqlx")

    def test_api_module_gates_respect_scope_and_ignore_quoted_declarations(self) -> None:
        self.write_routes('''mod tests {
    #![cfg(test)]
    mod helper;
}
// #[cfg(test)] mod test_mock;
const EXAMPLE: &str = "#[cfg(test)] mod test_mock;";''')
        self.write(f"{ROUTES}/tests/helper.rs", "use sqlx;")
        self.assert_clean()
        path = f"{ROUTES}/test_mock.rs"
        self.write(path, "use sqlx;")
        self.assert_violation(path, 1, "emby-api-no-sqlx")

    def test_app_rejects_http_in_external_test_module(self) -> None:
        self.write(f"{APP}/src/lib.rs", "#[cfg(test)] mod tests;")
        path = f"{APP}/src/tests.rs"
        self.write(path, "use axum::Json;")
        self.assert_violation(path, 1, "emby-app-no-http")

    def test_test_only_attributes_do_not_hide_production_code(self) -> None:
        path = f"{ROUTES}/handler.rs"
        self.write(path, """\
mod helpers {
    #![allow(clippy::cognitive_complexity)]
    #![cfg(test)]
    use sqlx;
}
#[cfg_attr(test, sqlx::test)]
fn handler() {}
""")
        self.assert_clean(ceiling=0)
        self.write(path, "#[cfg_attr(test, allow(dead_code))]\nfn handler() { use sqlx; }")
        self.assert_violation(path, 2, "emby-api-no-sqlx")

    def test_app_rejects_http_even_in_tests(self) -> None:
        path = f"{APP}/src/nested/tests.rs"
        for crate in ("axum", "tower", "tower_http"):
            for source in (
                f"use {crate}::Service;",
                f"use {crate} as alias;",
                f"extern crate {crate};",
                f"fn helper() {{ {crate}::build(); }}",
            ):
                with self.subTest(source=source):
                    self.write(path, f"#[cfg(test)] mod tests {{\n{source}\n}}")
                    self.assert_violation(path, 2, "emby-app-no-http")

    def test_reports_all_manifest_and_source_violations(self) -> None:
        self.write(f"{APP}/Cargo.toml", '[dependencies]\naxum = "0.8"\ntower = "0.5"')
        self.write(f"{APP}/src/lib.rs", "fn live() { axum::Json(()); }")
        self.write(f"{APP}/src/tests.rs", "use tower_http::trace;")
        status, output = self.run_guard()
        self.assertEqual(status, 1, output)
        self.assertIn(f"{APP}/Cargo.toml:2: emby-app-manifest: ", output)
        self.assertIn(f"{APP}/Cargo.toml:3: emby-app-manifest: ", output)
        self.assertIn(f"{APP}/src/lib.rs:1: emby-app-no-http: ", output)
        self.assertIn(f"{APP}/src/tests.rs:1: emby-app-no-http: ", output)
        self.assertIn("4 violations", output)

    def test_route_ceiling_is_shared_across_files_and_inclusive(self) -> None:
        self.write(f"{ROUTES}/a.rs", "#[expect(clippy::cognitive_complexity)] fn a() {}")
        path = f"{ROUTES}/b/items.rs"
        for attribute in (
            "#[expect(clippy::cognitive_complexity)]",
            "#[allow(clippy::cognitive_complexity)]",
            "#[expect(dead_code, clippy::cognitive_complexity)]",
            "#[cfg_attr(not(test), allow(clippy::cognitive_complexity))]",
            '#[allow(\n clippy::foo, clippy /* gap */ :: cognitive_complexity,\n reason = "x")]',
        ):
            with self.subTest(attribute=attribute):
                self.write(path, f"// route\n{attribute}\nfn b() {{}}")
                self.assert_clean(ceiling=2)
                self.assert_violation(path, 2, CEILING_RULE, ceiling=1)

    def test_ceiling_ignores_tests_other_lints_literals_and_non_routes(self) -> None:
        self.write_routes("mod a;\n#[cfg(test)] mod tests;")
        self.write(f"{ROUTES}/a.rs", r'''// #[expect(clippy::cognitive_complexity)]
/* #[allow(clippy::cognitive_complexity)] */
const EXAMPLE: &str = r#"#[allow(clippy::cognitive_complexity)]"#;
#[allow(dead_code, reason = "clippy::cognitive_complexity")] fn a() {}
#[expect(clippy::cognitive_complexity)] #[cfg(test)] fn b() {}
#[cfg(test)] mod tests { #[allow(clippy::cognitive_complexity)] fn c() {} }
#[cfg_attr(test, allow(clippy::cognitive_complexity))] fn d() {}
''')
        for path in (f"{API}/src/other.rs", f"{APP}/src/routes/a.rs", f"{ROUTES}/tests.rs"):
            self.write(path, "#[allow(clippy::cognitive_complexity)] fn f() {}")
        self.assert_clean(ceiling=0)

    def test_default_route_ceiling_counts_each_attribute(self) -> None:
        path = f"{ROUTES}/a.rs"
        limit = self.guard.MAX_API_ROUTE_COMPLEXITY_EXEMPTIONS
        attribute = "#[allow(clippy::cognitive_complexity)]\n"
        self.write(path, attribute * limit + "fn f() {}")
        self.assert_clean()
        self.write(path, attribute * (limit + 1) + "fn f() {}")
        self.assert_violation(path, limit + 1, CEILING_RULE)


if __name__ == "__main__":
    unittest.main()
