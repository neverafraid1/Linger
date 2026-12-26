#!/usr/bin/env python3
"""Check production Rust for blocking I/O and disabled runtime lints."""

from __future__ import annotations

import argparse
import re
import sys
from collections.abc import Iterator
from pathlib import Path

try:
    from rust_lex import arguments, attributes, delimiter_pairs, item_boundary, skip_test_item, test_only, tokens
except ModuleNotFoundError:  # Loaded from the repository root by unittest.
    from scripts.rust_lex import arguments, attributes, delimiter_pairs, item_boundary, skip_test_item, test_only, tokens

ROOT = Path(__file__).resolve().parents[1]
SKIP_FILES = {"tests.rs", "test_mock.rs", "build.rs"}
MARKER = re.compile(r"//\s*runtime-guard:\s*allow-blocking\(\s*[^()\s][^()]*\)\s*")
PATH_METHODS = {
    "exists", "try_exists", "is_file", "is_dir", "metadata", "symlink_metadata",
    "canonicalize", "read_dir",
}
BLOCKING = re.compile(
    r"tempfile::(?:tempfile|NamedTempFile::new)\b|"
    r"std::(?:fs|thread::sleep|process::Command|net::(?:Tcp\w*|Udp\w*))\b|reqwest::blocking\b"
)
FS_TYPES = {"std::fs::Metadata", "std::fs::FileType", "std::fs::Permissions"}
LINT = re.compile(r"\bclippy :: (unwrap_used|expect_used|cognitive_complexity)\b")


def lex(source: str) -> tuple[list[str], list[int], dict[int, int]]:
    words, lines, markers = [], [], {}
    for word, line, offset, literal in tokens(source):
        if word.startswith("//"):
            if MARKER.fullmatch(word):
                # Record the token position to distinguish a marker on a
                # signature from one trailing the first statement.
                start = source.rfind("\n", 0, offset) + 1
                inline = source[start:offset].strip()
                markers[line if inline else line + 1] = len(words)
        else:
            if literal:
                # A lint reason needs an actual, nonempty string literal.
                value = word.partition('"')[2].rpartition('"')[0]
                word = '""' if word.startswith(('"', 'r')) and value.strip() else "<literal>"
            words.append(word)
            lines.append(line)
    return words, lines, markers


def forbidden_lints(attr: list[str], module: bool) -> Iterator[str]:
    if attr[:2] == ["cfg_attr", "("]:
        args = arguments(attr)
        if not test_only(next(args, [])):
            for nested in args:
                yield from forbidden_lints(nested, module)
    elif attr[:2] in (["allow", "("], ["expect", "("]):
        reason = ["reason", "=", '""'] in arguments(attr)
        for lint in LINT.findall(" ".join(attr)):
            if module or lint == "unwrap_used" or not reason:
                yield lint


def is_module(words: list[str], pairs: dict[int, int], i: int) -> bool:
    if words[i:i + 1] == ["pub"]:
        i += 1
        if words[i:i + 1] == ["("] and i in pairs:
            i = pairs[i] + 1
    return words[i:i + 1] == ["mod"]


def paths(
    words: list[str], pairs: dict[int, int], i: int, prefix: str = ""
) -> Iterator[tuple[str, str]]:
    """Expand nested use trees, including use std::{fs, net::{TcpStream, ...}}."""
    while i + 1 < len(words) and words[i + 1] == "::":
        prefix += words[i] + "::"
        i += 2
    if i in pairs and words[i] == "{":
        j = i + 1
        while j < pairs[i]:
            yield from paths(words, pairs, j, prefix)
            while j < pairs[i] and words[j] != ",":
                j = pairs.get(j, j) + 1
            j += 1
    elif i < len(words):
        path = prefix.rstrip(":") if words[i] == "self" else prefix + words[i]
        alias = path.split("::")[-1]
        if i + 2 < len(words) and words[i + 1] == "as":
            alias = words[i + 2]
        yield path, alias


def module_imports(
    words: list[str], pairs: dict[int, int], start: int, end: int
) -> dict[str, str]:
    """Resolve imports across the whole block, including uses before declarations."""
    aliases = {}
    i = start
    while i < end:
        if words[i] == "#":
            item, attrs = attributes(words, pairs, i, group_inner=False)
            if any(test_only(attr) for _, _, attr in attrs):
                i = skip_test_item(words, pairs, item, attrs[0][1])
                continue
        if words[i] == "use":
            root = i + 1
            if words[root:root + 1] == ["::"]:
                root += 1
            for path, alias in paths(words, pairs, root):
                if alias != "_":
                    aliases[alias] = path
        i = pairs.get(i, i) + 1
    return aliases


def metadata_predicate(words: list[str], pairs: dict[int, int], scope: int, i: int) -> bool:
    """Only exempt the binding inside the metadata combinator's own closure."""
    for start in range(i - 2, scope, -1):
        if words[start] != "(" or pairs.get(start, -1) <= i:
            continue
        if words[start - 1] not in {"is_ok_and", "is_some_and", "map", "filter", "and_then"}:
            continue
        arg = start + 1
        if words[arg] == "move":
            arg += 1
        if words[arg:arg + 3] != ["|", words[i - 2], "|"]:
            continue
        # Walk back over result adapters without skipping a type-changing map.
        dot = start - 2
        while words[dot - 4:dot] in ([".", "ok", "(", ")"], [".", "as_ref", "(", ")"]):
            dot -= 4
        if words[dot - 2:dot] == [".", "await"]:
            dot -= 2
        if words[dot - 1:dot + 1] != [")", "."]:
            return False
        return any(
            pairs.get(opener) == dot - 1
            and words[opener - 1] in {"file_type", "metadata", "symlink_metadata"}
            for opener in range(dot - 2, scope, -1)
        )
    return False


def timed_metadata(words: list[str], pairs: dict[int, int], scope: int, i: int) -> bool:
    """Recognize an async file operation passed directly to a timeout."""
    end = i + 3
    if words[end:end + 1] == [","]:
        end += 1
    if words[end:end + 3] != [")", ".", "await"]:
        return False
    for start in range(i - 2, scope, -1):
        if pairs.get(start) == end:
            return words[start - 1] in {"timeout", "traversal_io"} and words[i - 3] == ","
    return False


def is_path_method(words: list[str], pairs: dict[int, int], i: int, scope: int) -> bool:
    method = words[i]
    if words[i + 1:i + 3] != ["(", ")"]:
        return False
    after = words[i + 3:i + 5]
    # Metadata and FileType predicates inspect already-loaded values.
    receiver = words[i - 2]
    context = " ".join(words[scope:i - 1])
    name = re.escape(receiver)
    typed = rf"\b{name} : (?:& (?:' \w+ )?(?:mut )?)?(?:std :: (?:fs|path) :: )?"
    if method in ("is_file", "is_dir") and metadata_predicate(words, pairs, scope, i):
        return False
    if re.search(typed + r"Path(?:Buf)?\b", context):
        return True
    if after == [".", "await"]:
        return False
    if method == "metadata":
        if after == [".", "get"]:
            return False  # FFmpeg stream tags
        if timed_metadata(words, pairs, scope, i):
            async_file = (
                typed + r"tokio :: fs :: (File|DirEntry)\b"
                + rf"|\blet (?:mut )?{name} = tokio :: fs :: File ::"
            )
            return not re.search(async_file, context)
    if method not in ("is_file", "is_dir"):
        return True
    source = r"\b(?:file_type|(?:probe_)?(?:symlink_)?metadata) \( "
    if receiver in (")", "?", "await"):
        return not re.search(source + r"[^;{}]*$", context)

    # Only the most recent binding can establish the receiver's type. Check
    # let (including let-else), and Ok bindings in metadata match arms.
    bindings = list(re.finditer(
        rf"\blet (?:mut )?(?:Ok \( )?{name}\b(?: \))? (?:=|:)", context
    ))
    last = bindings[-1].start() if bindings else 0
    if re.search(
        r"\bmatch [^;{}]*" + source + r"[^;{}]*\{ "
        + rf"(?:Ok \( )+{name} (?:\) )+(?:if\b|= >)[^;]*$",
        context[last:],
    ):
        return False
    if bindings:
        binding = context[last:].split(";", 1)[0]
        return not (
            re.search(typed + r"(?:Metadata|FileType)\b", binding)
            or (
                re.search(r"= [^;{}]*?" + source, binding)
                and not re.search(r"\. (?:map|and_then) \(", binding)
            )
        )
    return not re.search(typed + r"(?:Metadata|FileType)\b", context)


def blocking_calls(
    words: list[str], pairs: dict[int, int], i: int, scope: int, aliases: dict[str, str]
) -> Iterator[str]:
    word = words[i]
    if words[i + 1:i + 2] == ["::"] and word in ("std", "reqwest", "tempfile"):
        for path, _ in paths(words, pairs, i):
            if path not in FS_TYPES and BLOCKING.match(path):
                yield path
    elif (
        words[i + 1:i + 2] == ["::"]
        and aliases.get(word) in {
            "std", "std::thread", "std::process", "std::net",
            "tempfile", "tempfile::NamedTempFile",
        }
        and (not i or words[i - 1] != "::")
    ):
        for path, _ in paths(words, pairs, i + 2, aliases[word] + "::"):
            if path not in FS_TYPES and BLOCKING.match(path):
                yield path
    elif word in ("Path", "PathBuf") and words[i + 1:i + 2] == ["::"]:
        if i + 2 < len(words) and words[i + 2] in PATH_METHODS:
            yield f"{word}::{words[i + 2]}"
    elif word in PATH_METHODS and i >= 2 and words[i - 1] == ".":
        if is_path_method(words, pairs, i, scope):
            yield f".{word}()"


def function_scope(
    words: list[str], lines: list[int], pairs: dict[int, int], markers: dict[int, int], i: int
) -> tuple[int, int, bool] | None:
    """Start a fresh blocking policy for each function and nested async block."""
    if words[i] == "async":
        body = i + (2 if words[i + 1:i + 2] == ["move"] else 1)
        if body in pairs and words[body] == "{":
            return i, pairs[body], False
        return None
    if i + 1 == len(words) or not words[i + 1].isidentifier():
        return None  # fn pointer type
    body = item_boundary(words, pairs, i)
    if body not in pairs:
        return None  # trait declaration
    qualifier = i - 1
    while qualifier >= 0 and words[qualifier] in ("unsafe", "extern", '""'):
        qualifier -= 1
    is_async = qualifier >= 0 and words[qualifier] == "async"
    allowed = False
    for line in {lines[i], lines[body]}:
        if line in markers and (is_async or markers[line] <= body + 1):
            del markers[line]
            allowed = not is_async
    return i, pairs[body], allowed


def check_source(source: str) -> Iterator[tuple[int, str, str]]:
    words, lines, markers = lex(source)
    pairs = delimiter_pairs(words)
    # (start, end, allow blocking) for each enclosing fn or async block.
    scopes = [(0, len(words), False)]
    imports = [(len(words), module_imports(words, pairs, 0, len(words)))]
    i = 0
    while i < len(words):
        while i >= scopes[-1][1]:
            scopes.pop()
        while i >= imports[-1][0]:
            imports.pop()
        if words[i] == "{" and i in pairs:
            local = module_imports(words, pairs, i + 1, pairs[i])
            outer = imports[-1][1]
            imports.append((pairs[i], outer | local if local else outer))
        if words[i] == "#":
            start, attrs = attributes(words, pairs, i, group_inner=False)
            if attrs:
                if any(test_only(attr) for _, _, attr in attrs):
                    i = skip_test_item(words, pairs, start, attrs[0][1])
                    continue
                for pos, inner, attr in attrs:
                    module = inner or is_module(words, pairs, start)
                    for lint in forbidden_lints(attr, module):
                        yield lines[pos], "clippy-allow", f"forbidden lint suppression: clippy::{lint}"
                i = start
                continue

        if words[i] in ("fn", "async"):
            if new_scope := function_scope(words, lines, pairs, markers, i):
                scopes.append(new_scope)

        scope, _, allowed = scopes[-1]
        if not allowed and lines[i] not in markers:
            for call in blocking_calls(words, pairs, i, scope, imports[-1][1]):
                yield lines[i], "blocking-io", f"{call} may block a Tokio worker"
        i += 1


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=ROOT, help="workspace root")
    root = parser.parse_args(argv).root
    crates = root / "crates"
    if not crates.is_dir():
        parser.error(f"missing directory: {crates}")

    violations = 0
    for path in sorted(crates.rglob("*.rs")):
        relative = path.relative_to(root)
        if path.name in SKIP_FILES or "examples" in relative.parts:
            continue
        for line, rule, message in check_source(path.read_text(encoding="utf-8")):
            print(f"{relative.as_posix()}:{line}: {rule}: {message}", file=sys.stderr)
            violations += 1
    print(f"Runtime guards: {violations} violations")
    return int(violations != 0)


if __name__ == "__main__":
    raise SystemExit(main())
