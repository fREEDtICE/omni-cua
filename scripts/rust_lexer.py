"""Shared single-pass Rust lexical & structural scanner for omni-cua harness scripts.

Reused by both `scripts/check-anti-cheat.py` and `scripts/check-anti-bloat.py` so the
harness itself maintains a single source of truth for Rust comment/literal stripping,
`#[cfg(...test...)]` masking (excluding `not(...)`), balanced `{ ... }` / `[T; N]` block
detection, and single-function span extraction.
"""

from __future__ import annotations

import re
import sys

sys.dont_write_bytecode = True

PUB_FN_RE = re.compile(
    r"^\s*pub\s+(?:async\s+|const\s+|unsafe\s+|extern\s+)*fn\s+([a-zA-Z_][a-zA-Z0-9_]*)\b"
)
FN_DECL_RE = re.compile(
    r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+|const\s+|unsafe\s+|extern\s+)*fn\s+([a-zA-Z_][a-zA-Z0-9_]*)\b"
)
TEST_ATTR_BODY_RE = re.compile(r"^(?:[a-zA-Z0-9_:]+::)?test(?:\s*\([\s\S]*\))?$")
PUB_USE_BLOCK_RE = re.compile(r"\bpub(?:\([^)]*\))?\s+use\b[^;]*;", re.DOTALL)


def _is_ident_char(ch: str) -> bool:
    return ch.isalnum() or ch == "_"


def try_scan_raw_string(code: str, i: int) -> int | None:
    """Return end index if a Rust raw string (`r#*"..."#*`, `br#*"..."#*`, `cr#*"..."#*`) starts at `i`."""
    n = len(code)
    if i > 0 and _is_ident_char(code[i - 1]):
        return None
    j = i
    if code[j] in ("b", "c") and j + 1 < n and code[j + 1] == "r":
        j += 2
    elif code[j] == "r":
        j += 1
    else:
        return None
    hash_start = j
    while j < n and code[j] == "#":
        j += 1
    if j < n and code[j] == '"':
        hashes = "#" * (j - hash_start)
        closing = '"' + hashes
        end = code.find(closing, j + 1)
        return n if end == -1 else end + len(closing)
    return None


def try_scan_string(code: str, i: int) -> int | None:
    """Return end index if a Rust quoted string (`"..."`, `b"..."`, `c"..."`) starts at `i`."""
    n = len(code)
    j = i
    if code[j] in ("b", "c"):
        if i > 0 and _is_ident_char(code[i - 1]):
            return None
        if j + 1 >= n or code[j + 1] != '"':
            return None
        j += 1
    elif code[j] != '"':
        return None
    j += 1
    while j < n:
        if code[j] == "\\":
            j += 2
            continue
        if code[j] == '"':
            return j + 1
        j += 1
    return n


def try_scan_char_literal(code: str, i: int) -> int | None:
    """Return end index if a Rust char/byte-char literal starts at `i` (never matches lifetimes `'a`)."""
    n = len(code)
    j = i
    if code[j] == "b":
        if i > 0 and _is_ident_char(code[i - 1]):
            return None
        if j + 1 >= n or code[j + 1] != "'":
            return None
        j += 1
    elif code[j] != "'":
        return None
    if j + 1 >= n:
        return None
    if code[j + 1] == "\\":
        k = j + 2
        if k < n:
            k += 1
        while k < n and code[k] not in ("\n", "\r"):
            if code[k] == "'":
                return k + 1
            k += 1
        return None
    if j + 2 < n and code[j + 1] not in ("'", "\n", "\r") and code[j + 2] == "'":
        return j + 3
    return None


def try_scan_literal(code: str, i: int) -> int | None:
    end = try_scan_raw_string(code, i)
    if end is not None:
        return end
    end = try_scan_string(code, i)
    if end is not None:
        return end
    return try_scan_char_literal(code, i)


def strip_rust_comments(code: str, mask_literals: bool = False) -> str:
    """Strip Rust `//` and nested `/* */` comments preserving exact line numbers and token separation.

    Single-line `/* ... */` emits `" "` so `match/*c*/r#"a"b"#` never glues tokens.
    When `mask_literals=True`, string and char literal contents are also replaced with spaces.
    """
    out: list[str] = []
    i = 0
    n = len(code)
    while i < n:
        lit_end = try_scan_literal(code, i)
        if lit_end is not None:
            segment = code[i:lit_end]
            if mask_literals:
                out.append("".join("\n" if c == "\n" else " " for c in segment))
            else:
                out.append(segment)
            i = lit_end
            continue
        ch = code[i]
        if ch == "/" and i + 1 < n and code[i + 1] == "/":
            j = code.find("\n", i)
            if j == -1:
                break
            out.append("\n")
            i = j + 1
            continue
        if ch == "/" and i + 1 < n and code[i + 1] == "*":
            depth = 1
            j = i + 2
            saw_newline = False
            while j < n and depth > 0:
                if code[j : j + 2] == "/*":
                    depth += 1
                    j += 2
                elif code[j : j + 2] == "*/":
                    depth -= 1
                    j += 2
                else:
                    if code[j] == "\n":
                        out.append("\n")
                        saw_newline = True
                    j += 1
            if not saw_newline:
                out.append(" ")
            i = j
            continue
        out.append(ch)
        i += 1
    return "".join(out)


def find_block_end(clean_lines: list[str], start_idx: int) -> int:
    """Return 0-based closing line of `{ ... }` (or top-level `;` prototype) starting at `start_idx`."""
    depth = br_depth = pa_depth = 0
    started = False
    for k in range(start_idx, len(clean_lines)):
        for ch in clean_lines[k]:
            if ch == "{":
                depth += 1
                started = True
            elif ch == "}":
                depth -= 1
                if started and depth == 0:
                    return k
            elif not started:
                if ch == "[":
                    br_depth += 1
                elif ch == "]" and br_depth > 0:
                    br_depth -= 1
                elif ch == "(":
                    pa_depth += 1
                elif ch == ")" and pa_depth > 0:
                    pa_depth -= 1
                elif ch == ";" and br_depth == 0 and pa_depth == 0:
                    return k
    return len(clean_lines) - 1


def read_outer_attr(clean_lines: list[str], start_idx: int) -> tuple[str, int, str] | None:
    """Parse a balanced single- or multi-line `#[...]` outer attribute starting at `start_idx`."""
    line = clean_lines[start_idx]
    col = len(line) - len(line.lstrip())
    if not line[col:].startswith("#["):
        return None
    depth, parts = 1, []
    for k in range(start_idx, len(clean_lines)):
        seg = clean_lines[k][col + 2 :] if k == start_idx else clean_lines[k]
        for pos, ch in enumerate(seg):
            if ch == "[":
                depth += 1
            elif ch == "]":
                depth -= 1
                if depth == 0:
                    parts.append(seg[:pos])
                    return ("\n".join(parts), k, seg[pos + 1 :])
        parts.append(seg)
    return None


def _strip_same_line_attrs(text: str) -> str:
    s = text.lstrip()
    while s.startswith("#["):
        depth, pos = 1, 2
        while pos < len(s) and depth > 0:
            depth += (s[pos] == "[") - (s[pos] == "]")
            pos += 1
        if depth != 0:
            break
        s = s[pos:].lstrip()
    return s


def is_cfg_test_attr(attr_text: str) -> bool:
    """Return True if `#[cfg(...)]` enables test compilation (handling `all`/`any`, excluding `not(...)`)."""
    m = re.match(r"^cfg\s*\(([\s\S]*)\)$", attr_text.strip())
    if not m:
        return False
    expr = m.group(1)
    out: list[str] = []
    i, n = 0, len(expr)
    while i < n:
        nm = re.match(r"not\s*\(", expr[i:])
        if nm and (i == 0 or not _is_ident_char(expr[i - 1])):
            j, depth = i + nm.end(), 1
            while j < n and depth > 0:
                depth += (expr[j] == "(") - (expr[j] == ")")
                j += 1
            out.append(" ")
            i = j
        else:
            out.append(expr[i])
            i += 1
    return re.search(r"\btest\b", "".join(out)) is not None


def cfg_test_line_mask(clean_lines: list[str]) -> set[int]:
    """Return 0-based line indices covered by any `#[cfg(...test...)]` item/module."""
    masked: set[int] = set()
    i, n = 0, len(clean_lines)
    while i < n:
        attr = read_outer_attr(clean_lines, i)
        if attr and is_cfg_test_attr(attr[0]):
            end = find_block_end(clean_lines, i)
            masked.update(range(i, end + 1))
            i = end + 1
            continue
        i += 1
    return masked


def split_prod_and_cfg_test(code: str) -> tuple[str, list[tuple[int, str]]]:
    """Split Rust source into `(prod_code_with_preserved_newlines, [(start_line, cfg_test_block), ...])`."""
    cleaned_keep_lit = strip_rust_comments(code, mask_literals=False)
    masked_lines = strip_rust_comments(code, mask_literals=True).splitlines()
    keep_lines = cleaned_keep_lit.splitlines()
    # Align length in case trailing newline differs
    while len(keep_lines) < len(masked_lines):
        keep_lines.append("")

    test_ranges: list[tuple[int, int]] = []
    i, n = 0, len(masked_lines)
    while i < n:
        attr = read_outer_attr(masked_lines, i)
        if attr and is_cfg_test_attr(attr[0]):
            end = find_block_end(masked_lines, i)
            test_ranges.append((i, end))
            i = end + 1
            continue
        i += 1

    if not test_ranges:
        return cleaned_keep_lit, []

    in_test = set()
    test_blocks: list[tuple[int, str]] = []
    for start, end in test_ranges:
        in_test.update(range(start, end + 1))
        test_blocks.append((start + 1, "\n".join(keep_lines[start : end + 1])))

    prod_lines = ["" if idx in in_test else line for idx, line in enumerate(keep_lines)]
    return "\n".join(prod_lines), test_blocks


def extract_oversized_tests(rel: str, clean_lines: list[str], line_cap: int) -> list[tuple[str, int]]:
    """Return `(rel::fn_name, span_lines)` for every `#[test]`/`#[tokio::test]` exceeding `line_cap`."""
    results: list[tuple[str, int]] = []
    i, n = 0, len(clean_lines)
    while i < n:
        attr = read_outer_attr(clean_lines, i)
        if attr and TEST_ATTR_BODY_RE.match(attr[0].strip()):
            _, attr_end, rest = attr
            fn_idx, fn_name = None, ""
            m = FN_DECL_RE.match(_strip_same_line_attrs(rest))
            if m:
                fn_idx, fn_name = attr_end, m.group(1)
            else:
                j, limit = attr_end + 1, min(n, attr_end + 60)
                while j < limit:
                    if not clean_lines[j].strip():
                        j += 1
                        continue
                    sub = read_outer_attr(clean_lines, j)
                    if sub:
                        sm = FN_DECL_RE.match(_strip_same_line_attrs(sub[2]))
                        if sm:
                            fn_idx, fn_name = sub[1], sm.group(1)
                            break
                        j = sub[1] + 1
                        continue
                    fm = FN_DECL_RE.match(clean_lines[j])
                    if fm:
                        fn_idx, fn_name = j, fm.group(1)
                    break
            if fn_idx is not None:
                end_idx = find_block_end(clean_lines, fn_idx)
                span = end_idx - fn_idx + 1
                if span > line_cap:
                    results.append((f"{rel}::{fn_name}", span))
                i = end_idx + 1
                continue
        i += 1
    return results


def extract_oversized_prod_fns(rel: str, clean_lines: list[str], line_cap: int) -> list[tuple[str, int]]:
    """Return `(rel::fn_name, span_lines)` for every production `fn` outside `#[cfg(...test...)]` exceeding `line_cap`."""
    masked = cfg_test_line_mask(clean_lines)
    results: list[tuple[str, int]] = []
    for idx, line in enumerate(clean_lines):
        if idx in masked:
            continue
        m = FN_DECL_RE.match(line)
        if not m:
            continue
        end_idx = find_block_end(clean_lines, idx)
        span = end_idx - idx + 1
        if span > line_cap:
            results.append((f"{rel}::{m.group(1)}", span))
    return results


def extract_prod_pub_fns(clean_lines: list[str]) -> list[tuple[str, int, int]]:
    """Return `(fn_name, start_idx, end_idx)` for `pub fn` items outside `#[cfg(...test...)]`."""
    masked = cfg_test_line_mask(clean_lines)
    found: list[tuple[str, int, int]] = []
    for idx, line in enumerate(clean_lines):
        if idx in masked:
            continue
        m = PUB_FN_RE.match(line)
        if m:
            found.append((m.group(1), idx, find_block_end(clean_lines, idx)))
    return found
