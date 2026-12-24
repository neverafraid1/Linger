#!/usr/bin/env python3
"""Check Docker workspace coverage, Cargo dependencies and Rust source boundaries."""

from __future__ import annotations

import argparse
import os
import re
import shlex
import sys
import tomllib
from itertools import pairwise
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
# Post-extraction baseline in crates/emby-api/src/routes/ (down from 12 to 7).
MAX_API_ROUTE_COMPLEXITY_EXEMPTIONS = 7
LOWER_CRATES = (
    "emby-core", "emby-dto", "emby-db", "emby-media", "emby-scanner",
    "emby-metadata", "emby-clouddrive",
)
DEPENDENCY_TABLES = ("dependencies", "dev-dependencies", "build-dependencies")
MANIFEST_RULES = {
    "emby-app": (
        "emby-app-manifest", {"axum", "tower", "tower-http", "emby-api", "linlang-server"},
    ),
    "emby-api": ("emby-api-manifest", {"sqlx", "flate2", "tar", "quick-xml", "linlang-server"}),
    **{
        crate: ("lower-crate-dag", {"emby-app", "emby-api", "linlang-server"})
        for crate in LOWER_CRATES
    },
}
SOURCE_RULES = {
    "emby-api": ("emby-api-no-sqlx", {"sqlx"}),
    "emby-app": ("emby-app-no-http", {"axum", "tower", "tower_http"}),
}


def dependency_line(source: str, keys: tuple[str, ...]) -> int:
    """Locate a rejected dependency by its full table path, including the target."""
    # tomllib does not retain positions. Parse just the headers and assignment
    # keys so quoted targets, dotted keys and [dependencies.foo] agree with it.
    header = ""
    for number, raw in enumerate(source.splitlines(), 1):
        line = raw.strip()
        if line.startswith("["):
            header = declaration = line
        elif "=" in line and not line.startswith("#"):
            declaration = f"{header}\n{line.partition('=')[0]} = true"
        else:
            continue
        try:
            entry = tomllib.loads(declaration)
            for key in keys:
                entry = entry[key]
        except (tomllib.TOMLDecodeError, KeyError, TypeError):
            continue
        return number
    return 1


def dependencies(manifest: dict, inherited: dict):
    """Resolve package aliases while keeping the local key for diagnostics."""
    scopes = [((), manifest)]
    for target, tables in manifest.get("target", {}).items():
        scopes.append((("target", target), tables))
    for prefix, scope in scopes:
        for table in DEPENDENCY_TABLES:
            for name, spec in scope.get(table, {}).items():
                if isinstance(spec, dict) and spec.get("workspace"):
                    spec = inherited.get(name, spec)
                package = spec.get("package", name) if isinstance(spec, dict) else name
                yield (*prefix, table, name), package


def workspace_members(root: Path, patterns: list[str]):
    for pattern in patterns:
        member = Path(pattern).as_posix()
        if any(char in member for char in "*?["):
            for manifest in root.glob(f"{member}/Cargo.toml"):
                yield manifest.parent.relative_to(root).as_posix()
        else:
            yield member


def docker_cache_inputs(path: Path):
    """Collect inputs from the stage running the first cargo build."""
    # Join Docker continuations before parsing shell redirections. A comment
    # or a quoted example of a stub must not satisfy the cache layer check.
    lines = path.read_text(encoding="utf-8").splitlines()
    source = "\n".join(line for line in lines if not line.lstrip().startswith("#"))
    copies, stubs = set(), set()
    for line in source.replace("\\\n", " ").splitlines():
        fields = line.split(maxsplit=1)
        if len(fields) != 2:
            continue
        instruction, args = fields
        if instruction.upper() == "FROM":
            copies.clear()
            stubs.clear()
        elif instruction.upper() == "COPY":
            copies.add(tuple(shlex.split(args)))
        elif instruction.upper() == "RUN":
            shell = shlex.shlex(args, posix=True, punctuation_chars=True)
            shell.whitespace_split = True
            # The final stubs and the first build can share one RUN.
            for op, target in pairwise(shell):
                if (op, target) == ("cargo", "build"):
                    return copies, stubs
                if op == ">":
                    stubs.add(target)
    return None


def dockerfile_violations(root: Path, workspace: dict):
    path = root / "docker/Dockerfile"
    if not path.is_file():
        return

    rule = "dockerfile-workspace-members"
    inputs = docker_cache_inputs(path)
    if inputs is None:
        yield path, 1, rule, "missing cargo build for dependency cache"
        return
    copies, stubs = inputs
    members = set(workspace_members(root, workspace.get("members", [])))
    members.difference_update(workspace_members(root, workspace.get("exclude", [])))
    for member in sorted(members):
        manifest = (f"{member}/Cargo.toml", f"{member}/")
        if manifest not in copies:
            yield path, 1, rule, f"missing COPY {manifest[0]} {manifest[1]} before first cargo build"
        targets = [f"{member}/src/lib.rs", f"{member}/src/main.rs"]
        if member == "tests":
            targets = ["tests/integration.rs"]
        if stubs.isdisjoint(targets):
            expected = " or ".join(targets)
            yield path, 1, rule, f"missing placeholder for {expected} before first cargo build"


def manifest_violations(root: Path):
    workspace = root / "Cargo.toml"
    inherited = {}
    if workspace.is_file():
        data = tomllib.loads(workspace.read_text(encoding="utf-8")).get("workspace", {})
        inherited = data.get("dependencies", {})
        yield from dockerfile_violations(root, data)

    for crate, (rule, forbidden) in MANIFEST_RULES.items():
        path = root / "crates" / crate / "Cargo.toml"
        if not path.is_file():
            if crate == "emby-app":
                yield path, 1, rule, "missing application crate manifest"
            continue
        source = path.read_text(encoding="utf-8")
        try:
            manifest = tomllib.loads(source)
        except tomllib.TOMLDecodeError as error:
            yield path, 1, rule, f"invalid Cargo manifest: {error}"
            continue
        for keys, package in dependencies(manifest, inherited):
            name = keys[-1]
            if name in forbidden or package in forbidden:
                line = dependency_line(source, keys)
                alias = f" (as {name})" if name != package else ""
                yield path, line, rule, f"{crate} must not depend on {package}{alias}"


# Keep tokenization in sync with check-runtime-guards.py. Literals are opaque
# tokens so braces, comment delimiters and attributes in them have no effect.
COMMENT_DELIMITER = re.compile(r"/\*|\*/")
TOKEN = re.compile(
    r"""//[^\n]* | /\*
    | (?P<literal>
        [bc]?r(?P<hashes>\#*)".*?"(?P=hashes)
        | [bc]?"(?:[^"\\]|\\.)*"
        | b?'(?:[^'\\\n]|\\(?:x\w{2}|u\{[\da-fA-F_]+\}|.))'
      )
    | (?:r\#)?\w+ | :: | \S
    """,
    re.VERBOSE | re.DOTALL,
)


def comment_end(source: str, start: int) -> int:
    """Rust block comments can nest, even inside doc comments."""
    depth = 1
    for delimiter in COMMENT_DELIMITER.finditer(source, start):
        depth += 1 if delimiter[0] == "/*" else -1
        if not depth:
            return delimiter.end()
    return len(source)


def lex(source: str) -> tuple[list[str], list[int]]:
    words, lines = [], []
    pos, line = 0, 1
    while match := TOKEN.search(source, pos):
        line += source.count("\n", pos, match.start())
        word = match[0]
        pos = match.end()
        if word == "/*":
            pos = comment_end(source, pos)
        elif not word.startswith("//"):
            # Keep the opaque literal for resolving #[path = "..."] modules.
            words.append(word if match["literal"] else word.removeprefix("r#"))
            lines.append(line)
        line += source.count("\n", match.start(), pos)
    return words, lines


def delimiter_pairs(words: list[str]) -> dict[int, int]:
    stack, pairs = [], {}
    for i, word in enumerate(words):
        if word in ("(", "[", "{"):
            stack.append(i)
        elif word in (")", "]", "}") and stack:
            pairs[stack.pop()] = i
    return pairs


def arguments(attr: list[str]):
    """Split an attribute or cfg predicate at top-level commas."""
    depth, start = 0, 2
    for i in range(start, len(attr)):
        if depth == 0 and attr[i] in (",", ")"):
            if start < i:
                yield attr[start:i]
            start = i + 1
        elif attr[i] == "(":
            depth += 1
        elif attr[i] == ")":
            depth -= 1


def test_only(expr: list[str]) -> bool:
    """Skip only predicates that require test, never not(test) or any(test, unix)."""
    if expr[:2] in (["cfg", "("], ["all", "("]):
        return any(map(test_only, arguments(expr)))
    if expr[:2] == ["any", "("]:
        return all(map(test_only, arguments(expr)))
    return expr == ["test"]


def attributes(
    words: list[str], pairs: dict[int, int], i: int
) -> tuple[int, list[tuple[int, bool, list[str]]]]:
    """Read all attributes together so cfg(test) applies regardless of order."""
    attrs = []
    while words[i:i + 1] == ["#"]:
        inner = words[i + 1:i + 2] == ["!"]
        if attrs and attrs[0][1] != inner:
            break  # Inner attributes and the next item's attributes have different scopes.
        bracket = i + 1 + inner
        if words[bracket:bracket + 1] != ["["] or bracket not in pairs:
            break
        end = pairs[bracket]
        attrs.append((i, inner, words[bracket + 1:end]))
        i = end + 1
    return i, attrs


def skip_test_item(words: list[str], pairs: dict[int, int], i: int, inner: bool) -> int:
    if inner:  # #![cfg(test)] covers the rest of the enclosing scope.
        while i < len(words) and words[i] != "}":
            i = pairs.get(i, i) + 1
        return i
    while i < len(words) and words[i] not in ("{", ";", "}"):
        i = pairs.get(i, i) + 1
    return pairs.get(i, i) + 1


def complexity_exemptions(attr: list[str]) -> int:
    if attr[:2] == ["cfg_attr", "("]:
        args = arguments(attr)
        if not test_only(next(args, [])):
            return sum(map(complexity_exemptions, args))
    if attr[:2] in (["allow", "("], ["expect", "("]):
        return int(["clippy", "::", "cognitive_complexity"] in arguments(attr))
    return 0


def use_roots(words: list[str], pairs: dict[int, int], i: int):
    """Find bare crate imports, including use ::name and use {name as alias, ...}."""
    if words[i:i + 1] == ["::"]:
        i += 1
    if i in pairs and words[i] == "{":
        end = pairs[i]
        i += 1
        while i < end:
            yield from use_roots(words, pairs, i)
            while i < end and words[i] != ",":
                i = pairs.get(i, i) + 1
            i += 1
    else:
        yield i


def path_attribute(attr: list[str], base: Path) -> Path | None:
    if len(attr) == 3 and attr[:2] == ["path", "="]:
        match = re.fullmatch(r'(?:r#*)?"([^"]+)"#*', attr[2])
        if match:
            return Path(os.path.normpath(base / match[1]))
    return None


def module_paths(attrs, directory: Path, path_base: Path, name: str, gated: bool):
    """A conditional path can select a test file without gating the default file."""
    for _, _, attr in attrs:
        if path := path_attribute(attr, path_base):
            yield path, gated
            return
        if attr[:2] == ["cfg_attr", "("]:
            args = arguments(attr)
            test_path = test_only(next(args, []))
            for arg in args:
                if path := path_attribute(arg, path_base):
                    yield path, gated or test_path
    yield directory / f"{name}.rs", gated
    yield directory / name / "mod.rs", gated


def module_declarations(
    words: list[str], pairs: dict[int, int], directory: Path, path_base: Path,
    i: int = 0, in_tests: bool = False,
):
    """Resolve external modules, descending into inline modules but skipping other bodies."""
    while i < len(words) and words[i] != "}":
        i, attrs = attributes(words, pairs, i)
        gated = in_tests or any(attr[:1] == ["cfg"] and test_only(attr) for _, _, attr in attrs)
        if attrs and attrs[0][1]:  # Inner #![cfg(test)] gates the entire module.
            in_tests = gated
            continue
        if words[i:i + 1] == ["pub"]:
            i += 1
            if words[i:i + 1] == ["("]:
                i = pairs.get(i, i) + 1
        if i + 2 >= len(words) or words[i] != "mod":
            i = pairs.get(i, i) + 1
            continue
        name, delimiter = words[i + 1:i + 3]
        if delimiter == ";":
            yield from module_paths(attrs, directory, path_base, name, gated)
        elif delimiter == "{":
            child = directory / name
            yield from module_declarations(words, pairs, child, child, i + 3, gated)
        i = pairs.get(i + 2, i + 2) + 1


def test_only_modules(src: Path, modules: dict[Path, list[tuple[Path, bool]]]) -> set[Path]:
    """Unresolved files and files reachable in any production build stay in scope."""
    production, tests = set(), set()
    pending = [(src / "lib.rs", False), (src / "main.rs", False)]
    while pending:
        path, gated = pending.pop()
        reached = tests if gated else production
        if path in reached or path not in modules:
            continue
        reached.add(path)
        pending.extend((child, gated or local_gate) for child, local_gate in modules[path])
    return tests - production


def scan_source(
    words: list[str], lines: list[int], pairs: dict[int, int], crate: str
) -> tuple[list[tuple[int, str]], list[int]]:
    _, forbidden = SOURCE_RULES[crate]
    references, exemptions = [], []
    imports = set()
    i = attr_end = 0
    while i < len(words):
        word = words[i]
        if crate == "emby-api" and word == "#" and i >= attr_end:
            attr_end, attrs = attributes(words, pairs, i)
            if any(test_only(attr) or attr[:3] == ["tokio", "::", "test"] for _, _, attr in attrs):
                i = skip_test_item(words, pairs, attr_end, attrs[0][1])
                continue
            for pos, _, attr in attrs:
                exemptions.extend([lines[pos]] * complexity_exemptions(attr))
        # Visit paths inside attributes, but skip a test-only cfg_attr without
        # skipping the production item it decorates.
        if word == "cfg_attr" and i < attr_end and i + 1 in pairs:
            end = pairs[i + 1] + 1
            if test_only(next(arguments(words[i:end]), [])):
                i = end
                continue
        if word == "use":
            imports.update(use_roots(words, pairs, i + 1))
        elif word == "extern" and words[i + 1:i + 2] == ["crate"]:
            imports.add(i + 2)
        elif word in forbidden and (i in imports or words[i + 1:i + 2] == ["::"]):
            references.append((lines[i], word))
        i += 1
    return references, exemptions


def source_violations(root: Path, ceiling: int):
    exemptions = []
    for crate, (rule, _) in SOURCE_RULES.items():
        src = root / "crates" / crate / "src"
        findings, modules = {}, {}
        for path in sorted(src.rglob("*.rs")):
            words, lines = lex(path.read_text(encoding="utf-8"))
            pairs = delimiter_pairs(words)
            findings[path] = scan_source(words, lines, pairs, crate)
            if crate == "emby-api":
                directory = path.parent
                if path.name != "mod.rs" and path not in (src / "lib.rs", src / "main.rs"):
                    directory = path.with_suffix("")
                modules[path] = list(module_declarations(words, pairs, directory, path.parent))

        excluded = test_only_modules(src, modules)
        for path, (references, lines) in findings.items():
            if path in excluded:
                continue
            for line, name in references:
                yield path, line, rule, f"{crate} must not reference {name}"
            if crate == "emby-api" and path.relative_to(src).parts[0] == "routes":
                exemptions.extend((path, line) for line in lines)

    if len(exemptions) > ceiling:
        path, line = exemptions[ceiling]
        message = f"found {len(exemptions)} cognitive_complexity exemptions, maximum {ceiling}"
        yield path, line, "emby-api-route-complexity-ceiling", message


def main(
    argv: list[str] | None = None,
    *,
    max_api_route_complexity_exemptions: int = MAX_API_ROUTE_COMPLEXITY_EXEMPTIONS,
) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=ROOT, help="workspace root")
    root = parser.parse_args(argv).root
    violations = [
        *manifest_violations(root),
        *source_violations(root, max_api_route_complexity_exemptions),
    ]
    for path, line, rule, message in violations:
        relative = path.relative_to(root).as_posix()
        print(f"{relative}:{line}: {rule}: {message}", file=sys.stderr)
    print(f"Architecture boundaries: {len(violations)} violations")
    return int(bool(violations))


if __name__ == "__main__":
    raise SystemExit(main())
