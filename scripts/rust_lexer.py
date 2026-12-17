"""Shared single-pass Rust lexical & structural scanner for omni-cua harness scripts.

Reused by both `scripts/check-anti-cheat.py` and `scripts/check-anti-bloat.py` as the
single character-offset source of truth for Rust comment/literal stripping, 3-valued
`#[cfg(...)]` evaluation, multi-attribute chains, and balanced item/block boundaries.
"""

from __future__ import annotations

import re
import sys

sys.dont_write_bytecode = True

_CFG_F, _CFG_U, _CFG_T = 0, 1, 2
_CFG_OUTER_RE = re.compile(r"^cfg\s*\(([\s\S]*)\)$")
TEST_ATTR_BODY_RE = re.compile(r"^(?:[a-zA-Z0-9_:]+::)?test(?:\s*\([\s\S]*\))?$")
PUB_USE_BLOCK_RE = re.compile(r"\bpub(?:\([^)]*\))?\s+use\b[^;]*;", re.DOTALL)
FN_DECL_START_RE = re.compile(
    r"(?:pub(?:\s*\([^)]*\))?\s+)?(?:(?:async|const|unsafe|extern)\s+)*fn\s+([a-zA-Z_][a-zA-Z0-9_]*)\b"
)
PROD_FN_DECL_RE = re.compile(
    r"(?<![.#:\w])(?:pub(?:\s*\([^)]*\))?\s+)?(?:(?:async|const|unsafe|extern)\s+)*fn\s+([a-zA-Z_][a-zA-Z0-9_]*)\b"
)
PROD_PUB_FN_RE = re.compile(
    r"(?<![.#:\w])pub\s+(?:(?:async|const|unsafe|extern)\s+)*fn\s+([a-zA-Z_][a-zA-Z0-9_]*)\b"
)


def _is_ident_char(ch: str) -> bool:
    return ch.isalnum() or ch == "_"


def try_scan_raw_string(code: str, i: int) -> int | None:
    """Return end index if a Rust raw string (`r#*"..."#*`, `br#*"..."#*`, `cr#*"..."#*`) starts at `i`."""
    n = len(code)
    if i > 0 and _is_ident_char(code[i - 1]):
        return None
    if code[i] in ("b", "c") and i + 1 < n and code[i + 1] == "r":
        j = i + 2
    elif code[i] == "r":
        j = i + 1
    else:
        return None
    hash_start = j
    while j < n and code[j] == "#":
        j += 1
    if j < n and code[j] == '"':
        closing = '"' + "#" * (j - hash_start)
        end = code.find(closing, j + 1)
        return n if end == -1 else end + len(closing)
    return None


def try_scan_string(code: str, i: int) -> int | None:
    """Return end index if a Rust quoted string (`"..."`, `b"..."`, `c"..."`) starts at `i`."""
    n, j = len(code), i
    if code[j] in ("b", "c"):
        if (i > 0 and _is_ident_char(code[i - 1])) or j + 1 >= n or code[j + 1] != '"':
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
    n, j = len(code), i
    if code[j] == "b":
        if (i > 0 and _is_ident_char(code[i - 1])) or j + 1 >= n or code[j + 1] != "'":
            return None
        j += 1
    elif code[j] != "'":
        return None
    if j + 1 >= n:
        return None
    if code[j + 1] == "\\":
        k = j + 3 if j + 2 < n else n
        while k < n and code[k] not in ("\n", "\r"):
            if code[k] == "'":
                return k + 1
            k += 1
        return None
    if j + 2 < n and code[j + 1] not in ("'", "\n", "\r") and code[j + 2] == "'":
        return j + 3
    return None


def try_scan_literal(code: str, i: int) -> int | None:
    for scanner in (try_scan_raw_string, try_scan_string, try_scan_char_literal):
        end = scanner(code, i)
        if end is not None:
            return end
    return None


def strip_rust_comments(code: str, mask_literals: bool = False) -> str:
    """Strip Rust `//` and nested `/* */` comments preserving exact offsets, line numbers, and token separation.

    INVARIANT: `mask_literals=False` and `mask_literals=True` return identical length and newline offsets.
    """
    out: list[str] = []
    i, n = 0, len(code)
    while i < n:
        lit_end = try_scan_literal(code, i)
        if lit_end is not None:
            seg = code[i:lit_end]
            out.append("".join("\n" if c == "\n" else " " for c in seg) if mask_literals else seg)
            i = lit_end
            continue
        if code[i : i + 2] == "//":
            j = code.find("\n", i)
            if j == -1:
                break
            out.append("\n")
            i = j + 1
            continue
        if code[i : i + 2] == "/*":
            depth, j, saw_nl = 1, i + 2, False
            while j < n and depth > 0:
                if code[j : j + 2] == "/*":
                    depth, j = depth + 1, j + 2
                elif code[j : j + 2] == "*/":
                    depth, j = depth - 1, j + 2
                else:
                    if code[j] == "\n":
                        out.append("\n")
                        saw_nl = True
                    j += 1
            if not saw_nl:
                out.append(" ")
            i = j
            continue
        out.append(code[i])
        i += 1
    return "".join(out)


def _tokenize_cfg(expr: str) -> list[tuple[str, str]] | None:
    tokens: list[tuple[str, str]] = []
    i, n = 0, len(expr)
    while i < n:
        ch = expr[i]
        if ch.isspace():
            i += 1
            continue
        lit_end = try_scan_raw_string(expr, i)
        if lit_end is None:
            lit_end = try_scan_string(expr, i)
        if lit_end is not None:
            tokens.append(("STR", expr[i:lit_end]))
            i = lit_end
        elif expr[i : i + 2] == "::":
            tokens.append(("::", "::"))
            i += 2
        elif ch in "(),=":
            tokens.append((ch, ch))
            i += 1
        elif ch.isalpha() or ch == "_":
            j = i + 1
            while j < n and _is_ident_char(expr[j]):
                j += 1
            tokens.append(("ID", expr[i:j]))
            i = j
        else:
            return None
    return tokens


def _eval_cfg_tokens(tokens: list[tuple[str, str]], test_val: int) -> int | None:
    pos, n = 0, len(tokens)

    def parse_pred() -> int | None:
        nonlocal pos
        if pos >= n or tokens[pos][0] != "ID":
            return None
        name, has_path = tokens[pos][1], False
        pos += 1
        while pos < n and tokens[pos][0] == "::":
            pos += 1
            if pos >= n or tokens[pos][0] != "ID":
                return None
            pos, has_path = pos + 1, True
        if pos < n and tokens[pos][0] == "=":
            pos += 1
            if pos < n and tokens[pos][0] == "STR":
                pos += 1
            elif pos < n and tokens[pos][0] not in (",", ")"):
                return None
            return _CFG_U
        if pos < n and tokens[pos][0] == "(":
            if has_path or name not in ("not", "all", "any"):
                return None
            pos, args = pos + 1, []
            while pos < n and tokens[pos][0] != ")":
                v = parse_pred()
                if v is None:
                    return None
                args.append(v)
                if pos < n and tokens[pos][0] == ",":
                    pos += 1
                elif pos < n and tokens[pos][0] != ")":
                    return None
            if pos >= n or tokens[pos][0] != ")":
                return None
            pos += 1
            if name == "not":
                if len(args) != 1:
                    return None
                return _CFG_T if args[0] == _CFG_F else _CFG_F if args[0] == _CFG_T else _CFG_U
            if name == "all":
                return _CFG_F if _CFG_F in args else (_CFG_T if all(a == _CFG_T for a in args) else _CFG_U)
            return _CFG_T if _CFG_T in args else (_CFG_F if all(a == _CFG_F for a in args) else _CFG_U)
        if not has_path:
            return test_val if name == "test" else (_CFG_T if name == "true" else (_CFG_F if name == "false" else _CFG_U))
        return _CFG_U

    val = parse_pred()
    return val if (val is not None and pos == n) else None


def is_cfg_test_attr(attr_text: str) -> bool:
    """Return True iff `#[cfg(...)]` is strictly test-only (FALSE when `test=FALSE`, non-FALSE when `test=TRUE`)."""
    m = _CFG_OUTER_RE.match(attr_text.strip())
    if not m:
        return False
    tokens = _tokenize_cfg(m.group(1))
    if not tokens:
        return False
    return _eval_cfg_tokens(tokens, _CFG_F) == _CFG_F and _eval_cfg_tokens(tokens, _CFG_T) in (_CFG_T, _CFG_U)


def _scan_outer_attr(masked: str, pos: int) -> tuple[str, int] | None:
    """Parse one balanced outer `# [ ... ]` attribute starting at `#` offset `pos` (skips `#![...]`)."""
    n = len(masked)
    if pos >= n or masked[pos] != "#":
        return None
    j = pos + 1
    while j < n and masked[j].isspace():
        j += 1
    if j >= n or masked[j] != "[":
        return None
    body_start, j, depth = j + 1, j + 1, 1
    while j < n and depth > 0:
        depth += (masked[j] == "[") - (masked[j] == "]")
        if depth == 0:
            return masked[body_start:j], j + 1
        j += 1
    return None


def _scan_attr_chain(masked: str, pos: int) -> tuple[list[str], int] | None:
    """Parse consecutive whitespace-separated outer `# [ ... ]` attributes starting at `pos`."""
    first = _scan_outer_attr(masked, pos)
    if first is None:
        return None
    attrs, cur, n = [first[0]], first[1], len(masked)
    while True:
        ws = cur
        while ws < n and masked[ws].isspace():
            ws += 1
        nxt = _scan_outer_attr(masked, ws)
        if nxt is None:
            return attrs, cur
        attrs.append(nxt[0])
        cur = nxt[1]


def find_item_end_offset(masked: str, start_pos: int) -> int:
    """Return exclusive char offset of item/block end starting at `start_pos` in literal-masked Rust code."""
    n, pos = len(masked), start_pos
    body_depth = br_depth = pa_depth = an_depth = nested_brace = 0
    started = wait_for_semi = seen_item_token = in_where = False

    while pos < n:
        ch = masked[pos]
        if started:
            body_depth += (ch == "{") - (ch == "}")
            if body_depth == 0:
                return pos + 1
            pos += 1
            continue

        if masked[pos : pos + 2] in ("->", "=>", "==", "!=", "<=", ">="):
            pos += 2
            continue
        if nested_brace > 0:
            nested_brace += (ch == "{") - (ch == "}")
            pos += 1
            continue

        top = br_depth == 0 and pa_depth == 0 and an_depth == 0
        if ch == "[":
            br_depth += 1
        elif ch == "]":
            if br_depth == 0:
                return pos
            br_depth -= 1
        elif ch == "(":
            pa_depth += 1
        elif ch == ")":
            if pa_depth == 0:
                return pos
            pa_depth -= 1
        elif br_depth == 0 and pa_depth == 0 and not wait_for_semi and ch in "<>":
            an_depth = an_depth + 1 if ch == "<" else max(0, an_depth - 1)
        elif ch == "{":
            if top and not wait_for_semi:
                body_depth, started = 1, True
            else:
                nested_brace = 1
        elif ch == "}":
            return pos
        elif ch == ";" and top:
            return pos + 1
        elif ch == "," and top and not in_where:
            return pos + 1
        elif ch == "=" and top:
            wait_for_semi = True
        elif top and (ch.isalpha() or ch == "_"):
            j = pos + 1
            while j < n and _is_ident_char(masked[j]):
                j += 1
            word = masked[pos:j]
            raw_ident = pos > 0 and masked[pos - 1] == "#"
            if not raw_ident and word == "where":
                in_where = True
            elif not seen_item_token and not wait_for_semi and not raw_ident:
                if word in ("use", "let"):
                    wait_for_semi, seen_item_token = True, True
                elif word != "pub":
                    seen_item_token = True
            pos = j
            continue
        pos += 1
    return n


def find_block_end(clean_lines: list[str], start_idx: int) -> int:
    """Return 0-based closing line of `{ ... }` (or top-level `;` prototype) starting at `start_idx`."""
    if start_idx >= len(clean_lines):
        return max(0, len(clean_lines) - 1)
    tail = "\n".join(clean_lines[start_idx:])
    end_off = find_item_end_offset(tail, 0)
    return start_idx + tail.count("\n", 0, max(0, end_off - 1))


def _find_cfg_test_spans(masked: str) -> list[tuple[int, int]]:
    spans: list[tuple[int, int]] = []
    pos, n = 0, len(masked)
    while pos < n:
        idx = masked.find("#", pos)
        if idx == -1:
            break
        chain = _scan_attr_chain(masked, idx)
        if chain is None:
            pos = idx + 1
            continue
        attrs, chain_end = chain
        if any(is_cfg_test_attr(a) for a in attrs):
            item_end = max(chain_end, find_item_end_offset(masked, chain_end))
            spans.append((idx, item_end))
            pos = item_end
        else:
            pos = chain_end
    return spans


def mask_cfg_test_spans(masked: str) -> str:
    """Replace exact `#[cfg(...test...)]` character spans with spaces while preserving every newline."""
    spans = _find_cfg_test_spans(masked)
    if not spans:
        return masked
    out, cur = [], 0
    for s, e in spans:
        out.append(masked[cur:s])
        out.append("".join("\n" if c == "\n" else " " for c in masked[s:e]))
        cur = e
    out.append(masked[cur:])
    return "".join(out)


def split_prod_and_cfg_test(code: str) -> tuple[str, list[tuple[int, str]]]:
    """Split Rust source into `(prod_code_preserving_lines_and_cols, [(start_line, cfg_test_block), ...])`."""
    keep = strip_rust_comments(code, mask_literals=False)
    masked = strip_rust_comments(code, mask_literals=True)
    spans = _find_cfg_test_spans(masked)
    if not spans:
        return keep, []
    prod_parts, test_blocks, cur = [], [], 0
    for s, e in spans:
        prod_parts.append(keep[cur:s])
        seg = keep[s:e]
        test_blocks.append((keep.count("\n", 0, s) + 1, seg))
        prod_parts.append("".join("\n" if c == "\n" else " " for c in seg))
        cur = e
    prod_parts.append(keep[cur:])
    return "".join(prod_parts), test_blocks


def extract_oversized_tests(rel: str, clean_lines: list[str], line_cap: int) -> list[tuple[str, int]]:
    """Return `(rel::fn_name, span_lines)` for every `#[test]`/`#[tokio::test]` exceeding `line_cap`."""
    masked = "\n".join(clean_lines)
    results: list[tuple[str, int]] = []
    pos, n = 0, len(masked)
    while pos < n:
        idx = masked.find("#", pos)
        if idx == -1:
            break
        chain = _scan_attr_chain(masked, idx)
        if chain is None:
            pos = idx + 1
            continue
        attrs, chain_end = chain
        if any(TEST_ATTR_BODY_RE.match(a.strip()) for a in attrs):
            ws = chain_end
            while ws < n and masked[ws].isspace():
                ws += 1
            m = FN_DECL_START_RE.match(masked, ws)
            if m:
                fn_end = max(m.end(), find_item_end_offset(masked, m.start()))
                span = masked.count("\n", 0, max(m.start(), fn_end - 1)) - masked.count("\n", 0, m.start()) + 1
                if span > line_cap:
                    results.append((f"{rel}::{m.group(1)}", span))
                pos = fn_end
                continue
        pos = chain_end
    return results


def extract_oversized_prod_fns(rel: str, clean_lines: list[str], line_cap: int) -> list[tuple[str, int]]:
    """Return `(rel::fn_name, span_lines)` for every production `fn` outside strictly test-only `#[cfg(...)]`."""
    prod_masked = mask_cfg_test_spans("\n".join(clean_lines))
    results: list[tuple[str, int]] = []
    for m in PROD_FN_DECL_RE.finditer(prod_masked):
        end_off = max(m.end(), find_item_end_offset(prod_masked, m.start()))
        span = prod_masked.count("\n", 0, max(m.start(), end_off - 1)) - prod_masked.count("\n", 0, m.start()) + 1
        if span > line_cap:
            results.append((f"{rel}::{m.group(1)}", span))
    return results


def extract_prod_pub_fn_spans(masked: str) -> list[tuple[str, int, int, int, int]]:
    """Return `(fn_name, start_line, end_line, start_off, end_off)` for production `pub fn` items."""
    prod_masked = mask_cfg_test_spans(masked)
    found: list[tuple[str, int, int, int, int]] = []
    for m in PROD_PUB_FN_RE.finditer(prod_masked):
        end_off = max(m.end(), find_item_end_offset(prod_masked, m.start()))
        sl = prod_masked.count("\n", 0, m.start())
        el = prod_masked.count("\n", 0, max(m.start(), end_off - 1))
        found.append((m.group(1), sl, el, m.start(), end_off))
    return found


def extract_prod_pub_fns(clean_lines: list[str]) -> list[tuple[str, int, int]]:
    """Return `(fn_name, start_line, end_line)` for `pub fn` items outside strictly test-only `#[cfg(...)]`."""
    return [(n, sl, el) for n, sl, el, _, _ in extract_prod_pub_fn_spans("\n".join(clean_lines))]
