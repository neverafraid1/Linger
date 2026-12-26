"""Rust tokens and cfg-aware item traversal for the source guards."""

from __future__ import annotations

import re
from collections.abc import Iterator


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


def tokens(source: str) -> Iterator[tuple[str, int, int, bool]]:
    """Yield spelling, line, offset and literal flag, retaining line comments."""
    pos, line = 0, 1
    while match := TOKEN.search(source, pos):
        line += source.count("\n", pos, match.start())
        pos = match.end()
        if match[0] == "/*":
            pos = comment_end(source, pos)
        else:
            literal = match["literal"] is not None
            word = match[0] if literal else match[0].removeprefix("r#")
            yield word, line, match.start(), literal
        line += source.count("\n", match.start(), pos)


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
    words: list[str], pairs: dict[int, int], i: int, *, group_inner: bool = True
) -> tuple[int, list[tuple[int, bool, list[str]]]]:
    """Read all attributes together so cfg(test) applies regardless of order."""
    attrs = []
    while words[i:i + 1] == ["#"]:
        inner = words[i + 1:i + 2] == ["!"]
        if group_inner and attrs and attrs[0][1] != inner:
            break  # Inner attributes and the next item's attributes have different scopes.
        bracket = i + 1 + inner
        if words[bracket:bracket + 1] != ["["] or bracket not in pairs:
            break
        end = pairs[bracket]
        attrs.append((i, inner, words[bracket + 1:end]))
        i = end + 1
        if inner and not group_inner:
            break
    return i, attrs


def skip_test_item(words: list[str], pairs: dict[int, int], start: int, inner: bool) -> int:
    if inner:  # #![cfg(test)] covers the rest of the enclosing scope.
        while start < len(words) and words[start] != "}":
            start = pairs.get(start, start) + 1
        return start
    body = item_boundary(words, pairs, start)
    return pairs.get(body, body) + 1
