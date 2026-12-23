#!/usr/bin/env python3
"""Check production Rust for blocking I/O and disabled runtime lints."""

from __future__ import annotations

import argparse
import re
import sys
from collections.abc import Iterator
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SKIP_FILES = {"tests.rs", "test_mock.rs", "build.rs"}
MARKER = re.compile(r"//\s*runtime-guard:\s*allow-blocking\(\s*[^()\s][^()]*\)\s*")
PATH_METHODS = {
    "exists", "is_file", "is_dir", "metadata", "symlink_metadata", "canonicalize", "read_dir",
}
BLOCKING = re.compile(
    r"std::(?:fs|thread::sleep|process::Command|net::(?:Tcp\w*|Udp\w*))\b|reqwest::blocking\b"
)
FS_TYPES = {"std::fs::Metadata", "std::fs::FileType", "std::fs::Permissions"}
LINT = re.compile(r"\bclippy :: (unwrap_used|expect_used|cognitive_complexity)\b")
COMMENT_DELIMITER = re.compile(r"/\*|\*/")

# Keep literals as one opaque token. In particular, .canonicalize("route")
# must not become a zero-argument call, and 'a lifetimes aren't characters.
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


def lex(source: str) -> tuple[list[str], list[int], dict[int, int]]:
    words, lines, markers = [], [], {}
    pos, line = 0, 1
    while match := TOKEN.search(source, pos):
        line += source.count("\n", pos, match.start())
        word = match[0]
        pos = match.end()
        if word == "/*":
            pos = comment_end(source, pos)
        elif word.startswith("//"):
            if MARKER.fullmatch(word):
                # Record the token position to distinguish a marker on a
                # signature from one trailing the first statement.
                start = source.rfind("\n", 0, match.start()) + 1
                inline = source[start:match.start()].strip()
                markers[line if inline else line + 1] = len(words)
        else:
            words.append('""' if match["literal"] else word.removeprefix("r#"))
            lines.append(line)
        line += source.count("\n", match.start(), pos)
    return words, lines, markers


def delimiter_pairs(words: list[str]) -> dict[int, int]:
    stack, pairs = [], {}
    for i, word in enumerate(words):
        if word in ("(", "[", "{"):
            stack.append(i)
        elif word in (")", "]", "}") and stack:
            pairs[stack.pop()] = i
    return pairs


def item_boundary(words: list[str], pairs: dict[int, int], i: int) -> int:
    """Find the item's opening brace or semicolon, skipping e.g. array types."""
    while i < len(words) and words[i] not in ("{", ";", "}"):
        i = pairs.get(i, i) + 1
    return i


def arguments(attr: list[str]) -> Iterator[list[str]]:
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
        bracket = i + 1 + inner
        if words[bracket:bracket + 1] != ["["] or bracket not in pairs:
            break
        end = pairs[bracket]
        attr = words[bracket + 1:end]
        attrs.append((i, inner, attr))
        i = end + 1
        if inner:
            break  # An inner attribute belongs to the enclosing module.
    return i, attrs


def skip_test_item(words: list[str], pairs: dict[int, int], start: int, inner: bool) -> int:
    if inner:  # #![cfg(test)] covers the rest of the enclosing scope.
        while start < len(words) and words[start] != "}":
            start = pairs.get(start, start) + 1
        return start
    body = item_boundary(words, pairs, start)
    return pairs.get(body, body) + 1


def forbidden_lints(attr: list[str], module: bool) -> Iterator[str]:
    if attr[:2] == ["cfg_attr", "("]:
        args = arguments(attr)
        if not test_only(next(args, [])):
            for nested in args:
                yield from forbidden_lints(nested, module)
    elif attr[:2] == ["allow", "("]:
        for lint in LINT.findall(" ".join(attr)):
            if module or lint == "unwrap_used":
                yield lint


def paths(words: list[str], pairs: dict[int, int], i: int, prefix: str = "") -> Iterator[str]:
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
        yield prefix + words[i]


def is_path_method(words: list[str], i: int, scope: int) -> bool:
    method = words[i]
    if words[i + 1:i + 3] != ["(", ")"]:
        return False
    after = words[i + 3:i + 5]
    if after == [".", "await"]:
        return False
    if method == "metadata" and after == [".", "get"]:
        return False  # FFmpeg stream tags
    if method not in ("is_file", "is_dir"):
        return True

    # These predicates also exist on in-memory Metadata, FileType and tar
    # EntryType. Account for common bindings and chained file_type() calls.
    receiver = words[i - 2]
    context = " ".join(words[scope:i - 1])
    if receiver in (")", "?", "await"):
        return not re.search(r"\b(file_type|metadata|symlink_metadata) \( [^;{}]*$", context)
    name = re.escape(receiver)
    typed = rf"\b{name} : (?:& (?:' \w+ )?(?:mut )?)?(?:std :: (?:fs|path) :: )?"
    if re.search(typed + r"Path(?:Buf)?\b", context):
        return True
    return not (
        re.search(typed + r"(?:Metadata|FileType)\b", context)
        or re.search(r"(?:^|_)(?:meta|metadata|file_type|entry_type|ft|kind|m)$", receiver)
        or re.search(rf"\blet {name} = [^;{{}}]*\b(?:file_type|(?:symlink_)?metadata) \(", context)
        or re.search(rf"\bmetadata \( [^;]*\bOk \( {name} \) if (?:! )?{name}$", context)
    )


def blocking_calls(
    words: list[str], pairs: dict[int, int], i: int, scope: int
) -> Iterator[str]:
    word = words[i]
    if word in ("std", "reqwest") and words[i + 1:i + 2] == ["::"]:
        for path in paths(words, pairs, i):
            if path not in FS_TYPES and BLOCKING.match(path):
                yield path
    elif word in ("Path", "PathBuf") and words[i + 1:i + 2] == ["::"]:
        if i + 2 < len(words) and words[i + 2] in PATH_METHODS:
            yield f"{word}::{words[i + 2]}"
    elif word in PATH_METHODS and i >= 2 and words[i - 1] == ".":
        if is_path_method(words, i, scope):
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
    i = 0
    while i < len(words):
        while i >= scopes[-1][1]:
            scopes.pop()
        if words[i] == "#":
            start, attrs = attributes(words, pairs, i)
            if attrs:
                if any(test_only(attr) for _, _, attr in attrs):
                    i = skip_test_item(words, pairs, start, attrs[0][1])
                    continue
                for pos, inner, attr in attrs:
                    module = inner or "mod" in words[start:start + 5]
                    for lint in forbidden_lints(attr, module):
                        yield lines[pos], "clippy-allow", f"forbidden allow(clippy::{lint})"
                i = start
                continue

        if words[i] in ("fn", "async"):
            if new_scope := function_scope(words, lines, pairs, markers, i):
                scopes.append(new_scope)

        scope, _, allowed = scopes[-1]
        if not allowed and lines[i] not in markers:
            for call in blocking_calls(words, pairs, i, scope):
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
