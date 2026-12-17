"""Shared token-based Rust structural item, control-flow, and function span extractor.

Built on `scripts/rust_lexer.py` and consumed by both `scripts/check-anti-cheat.py` and
`scripts/check-anti-bloat.py`. Keeps type-level `<...>` parsing strictly isolated to `fn` and
type-item headers (`mod`/`struct`/`enum`/`union`/`trait`/`impl`) so expression `<` operators
in `if`, `match` guards, `const { ... }` patterns, and call arguments never corrupt boundaries.
"""

from __future__ import annotations

import sys

sys.dont_write_bytecode = True

from rust_lexer import (  # noqa: E402
    PAIRS,
    Tok,
    classify_attr,
    scan_attr_chain,
    skip_angles,
    skip_pair,
    strip_rust_comments,
    tokenize_rust,
)

_FN_MODS = frozenset(("async", "const", "unsafe", "extern"))
_STRICT_BLOCK_ITEMS = frozenset(("mod", "struct", "enum", "trait", "impl"))
_SEMI_ITEMS = frozenset(("use", "type", "static", "let"))
_CTRL_KWS = frozenset(("{", "if", "while", "for", "loop", "match", "unsafe"))
_POSTFIX_OPS = frozenset((".", "?"))
_RUST_STRICT_KWS = frozenset(
    (
        "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
        "extern", "false", "fn", "for", "gen", "if", "impl", "in", "let", "loop", "match", "mod",
        "move", "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait",
        "true", "type", "unsafe", "use", "where", "while",
    )
)


def _is_ident_name(tok: Tok) -> bool:
    return tok[0] == "ID" and tok[1] not in _RUST_STRICT_KWS


def _scan_fn_end(toks: list[Tok], fn_idx: int) -> int:
    """Return exclusive end token index of `fn <id>[<...>](...) [-> ...] [where ...] ({ ... } | ;)`."""
    n, k = len(toks), fn_idx + 2
    if k < n and toks[k][1] == "<":
        k = skip_angles(toks, k)
    if k < n and toks[k][1] == "(":
        k = skip_pair(toks, k)
    while k < n:
        t = toks[k][1]
        if t == "{":
            return skip_pair(toks, k)
        if t == ";":
            return k + 1
        if t in ("(", "["):
            k = skip_pair(toks, k)
        elif t == "<":
            k = skip_angles(toks, k)
        elif t in ("}", ")", "]"):
            return k
        else:
            k += 1
    return n


def _skip_to_tok(toks: list[Tok], k: int, targets: set[str]) -> int:
    n = len(toks)
    while k < n:
        t = toks[k][1]
        if t in targets:
            return k
        if t in PAIRS:
            k = skip_pair(toks, k)
        elif t in (";", "}", ")", "]"):
            return k
        else:
            k += 1
    return n


def _skip_cond_to_brace(toks: list[Tok], k: int) -> int:
    n = len(toks)
    while k < n:
        t = toks[k][1]
        if t == "{":
            return k
        if t in ("(", "["):
            k = skip_pair(toks, k)
        elif t == "let":
            k = _skip_to_tok(toks, k + 1, {"="})
            k += int(k < n and toks[k][1] == "=")
        elif t in (";", "}", ")", "]"):
            return k
        else:
            k += 1
    return n


def _is_ctrl_start(toks: list[Tok], k: int) -> bool:
    n = len(toks)
    if k >= n:
        return False
    t = toks[k][1]
    if t in _CTRL_KWS:
        return True
    if t == "const" and k + 1 < n and toks[k + 1][1] == "{":
        return True
    if t == "async" and k + 1 < n and (toks[k + 1][1] == "{" or (toks[k + 1][1] == "move" and k + 2 < n and toks[k + 2][1] == "{")):
        return True
    return k + 2 < n and t == "'" and _is_ident_name(toks[k + 1]) and toks[k + 2][1] == ":"


def _scan_control_expr(toks: list[Tok], k: int) -> int:
    n = len(toks)
    if k + 2 < n and toks[k][1] == "'" and _is_ident_name(toks[k + 1]) and toks[k + 2][1] == ":":
        k += 3
    if k >= n:
        return n
    kw = toks[k][1]
    if kw in ("unsafe", "async", "const"):
        k += 1
        if kw == "async" and k < n and toks[k][1] == "move":
            k += 1
        return skip_pair(toks, k) if (k < n and toks[k][1] == "{") else k
    if kw == "{":
        return skip_pair(toks, k)
    if kw == "if":
        while k < n:
            k = _skip_cond_to_brace(toks, k + 1)
            if k < n and toks[k][1] == "{":
                k = skip_pair(toks, k)
            if k < n and toks[k][1] == "else":
                k += 1
                if k < n and toks[k][1] == "if":
                    continue
                if k < n and toks[k][1] == "{":
                    k = skip_pair(toks, k)
            break
        return k
    if kw in ("while", "for", "loop", "match"):
        k += 1
        if kw == "for":
            k = _skip_to_tok(toks, k, {"in"})
            k += int(k < n and toks[k][1] == "in")
        k = _skip_cond_to_brace(toks, k)
        return skip_pair(toks, k) if (k < n and toks[k][1] == "{") else k
    return k


def _scan_expr_or_arm(toks: list[Tok], j: int) -> int:
    n, start = len(toks), j
    while j < n:
        t = toks[j][1]
        if t in PAIRS:
            is_bang_brace = t == "{" and j > start and toks[j - 1][1] == "!"
            j = skip_pair(toks, j)
            if is_bang_brace:
                return j + 1 if (j < n and toks[j][1] == ";") else j
        elif t == "=>":
            j += 1
            rhs_attr = scan_attr_chain(toks, j) if j < n else None
            if rhs_attr is not None:
                j = rhs_attr[1]
            if _is_ctrl_start(toks, j):
                j = _scan_control_expr(toks, j)
                if j >= n or toks[j][1] not in _POSTFIX_OPS:
                    return j + 1 if (j < n and toks[j][1] == ",") else j
            while j < n:
                u = toks[j][1]
                if u in PAIRS:
                    j = skip_pair(toks, j)
                elif u == ",":
                    return j + 1
                elif u in ("}", ")", "]", ";"):
                    return j
                else:
                    j += 1
            return j
        elif t in (",", ";"):
            return j + 1
        elif t in ("}", ")", "]"):
            return j
        else:
            j += 1
    return n


def _scan_item_end(toks: list[Tok], start: int) -> int:
    """Return exclusive end token index of the Rust item, statement, control expr, or match arm at `start`."""
    n, k = len(toks), start
    while k < n:
        t = toks[k][1]
        if t == "pub":
            k += 1
            if k < n and toks[k][1] == "(":
                k = skip_pair(toks, k)
        elif t == "default" and k + 1 < n and toks[k + 1][1] in ("fn", "const", "type", "unsafe", "async", "extern", "impl"):
            k += 1
        elif t == "const" and k + 1 < n and toks[k + 1][1] in ("fn", "unsafe", "extern"):
            k += 1
        elif t in ("async", "unsafe") and k + 1 < n and toks[k + 1][1] in ("fn", "unsafe", "extern", "trait", "impl"):
            k += 1
        elif t == "extern" and k + 1 < n and toks[k + 1][1] == "fn":
            k += 1
        else:
            break
    if k >= n:
        return n
    kw = toks[k][1]
    if kw == "fn" and k + 1 < n and _is_ident_name(toks[k + 1]):
        return _scan_fn_end(toks, k)
    is_union_item = kw == "union" and k + 2 < n and _is_ident_name(toks[k + 1]) and toks[k + 2][1] in ("<", "{", "where")
    is_macro_item = (
        kw == "macro_rules"
        and k + 3 < n
        and toks[k + 1][1] == "!"
        and _is_ident_name(toks[k + 2])
        and toks[k + 3][1] in PAIRS
    )
    if kw in _STRICT_BLOCK_ITEMS or is_union_item or is_macro_item or (kw == "extern" and k + 1 < n and toks[k + 1][1] == "{"):
        while k < n:
            t = toks[k][1]
            if t == "{":
                return skip_pair(toks, k)
            if t == ";":
                return k + 1
            if t in ("(", "["):
                k = skip_pair(toks, k)
            elif t == "<":
                k = skip_angles(toks, k)
            elif t in ("}", ")", "]"):
                return k
            else:
                k += 1
        return n
    is_const_item = kw == "const" and k + 1 < n and _is_ident_name(toks[k + 1])
    if kw in _SEMI_ITEMS or is_const_item or (kw == "extern" and k + 1 < n and toks[k + 1][1] == "crate"):
        k = _skip_to_tok(toks, k, {";"})
        return k + 1 if (k < n and toks[k][1] == ";") else k
    if _is_ctrl_start(toks, k):
        end = _scan_control_expr(toks, k)
        if end < n and toks[end][1] in _POSTFIX_OPS:
            return _scan_expr_or_arm(toks, end)
        return end + 1 if (end < n and toks[end][1] == ";") else end
    return _scan_expr_or_arm(toks, k)


def find_block_end(clean_lines: list[str], start_idx: int) -> int:
    """Return 0-based closing line of the Rust item/block starting at `start_idx`."""
    if start_idx >= len(clean_lines):
        return max(0, len(clean_lines) - 1)
    tail = "\n".join(clean_lines[start_idx:])
    toks = tokenize_rust(tail)
    if not toks:
        return start_idx
    chain = scan_attr_chain(toks, 0)
    end_idx = _scan_item_end(toks, chain[1] if chain else 0)
    end_off = toks[end_idx - 1][3] if end_idx > 0 else 0
    return start_idx + tail.count("\n", 0, max(0, end_off - 1))


def _collect_test_spans(masked: str) -> tuple[list[tuple[int, int]], list[tuple[int, int]]]:
    """Return `(strict_test_only_spans, all_test_audit_spans)` as exact char `(start, end)` ranges."""
    toks = tokenize_rust(masked)
    strict_spans: list[tuple[int, int]] = []
    audit_spans: list[tuple[int, int]] = []
    i, n = 0, len(toks)
    while i < n:
        if toks[i][1] == "#":
            chain = scan_attr_chain(toks, i)
            if chain is not None:
                attrs, cur = chain
                cls = [classify_attr(a) for a in attrs]
                is_strict = any(c or u for c, u, _ in cls)
                is_audit = is_strict or any(p for _, _, p in cls)
                if is_audit:
                    end_idx = max(cur, _scan_item_end(toks, cur))
                    span = (toks[i][2], toks[end_idx - 1][3])
                    if is_strict:
                        strict_spans.append(span)
                    audit_spans.append(span)
                    i = end_idx
                    continue
                i = cur
                continue
        i += 1
    return strict_spans, audit_spans


def _mask_spans(text: str, spans: list[tuple[int, int]]) -> str:
    if not spans:
        return text
    out, cur = [], 0
    for s, e in spans:
        out.append(text[cur:s])
        out.append("".join("\n" if c == "\n" else " " for c in text[s:e]))
        cur = e
    out.append(text[cur:])
    return "".join(out)


def split_prod_and_cfg_test(code: str) -> tuple[str, list[tuple[int, str]]]:
    """Split Rust source into `(prod_only_code, [(start_line, test_block), ...])`."""
    keep = strip_rust_comments(code, mask_literals=False)
    masked = strip_rust_comments(code, mask_literals=True)
    strict_spans, audit_spans = _collect_test_spans(masked)
    return _mask_spans(keep, strict_spans), [(keep.count("\n", 0, s) + 1, keep[s:e]) for s, e in audit_spans]


def extract_oversized_tests(rel: str, clean_lines: list[str], line_cap: int) -> list[tuple[str, int]]:
    """Return `(rel::fn_name, span_lines)` for every `#[test]` / `#[tokio::test]` / `#[cfg_attr(..., test)]` fn > `line_cap`."""
    masked = "\n".join(clean_lines)
    toks = tokenize_rust(masked)
    results: list[tuple[str, int]] = []
    i, n = 0, len(toks)
    while i < n:
        if toks[i][1] == "#":
            chain = scan_attr_chain(toks, i)
            if chain is not None:
                attrs, cur = chain
                if any(classify_attr(a)[2] for a in attrs):
                    k = cur
                    if k < n and toks[k][1] == "pub":
                        k = skip_pair(toks, k + 1) if (k + 1 < n and toks[k + 1][1] == "(") else k + 1
                    while k < n and toks[k][1] in _FN_MODS:
                        k += 1
                    if k + 1 < n and toks[k][1] == "fn" and _is_ident_name(toks[k + 1]):
                        end_idx = _scan_fn_end(toks, k)
                        s_off, e_off = toks[cur][2], toks[end_idx - 1][3]
                        span = masked.count("\n", 0, max(s_off, e_off - 1)) - masked.count("\n", 0, s_off) + 1
                        if span > line_cap:
                            results.append((f"{rel}::{toks[k + 1][1]}", span))
                        i = end_idx
                        continue
                i = cur
                continue
        i += 1
    return results


def _iter_prod_fns(masked: str) -> list[tuple[str, bool, int, int, int, int]]:
    strict_spans, _ = _collect_test_spans(masked)
    prod = _mask_spans(masked, strict_spans)
    toks = tokenize_rust(prod)
    found: list[tuple[str, bool, int, int, int, int]] = []
    i, n = 0, len(toks)
    while i < n:
        if toks[i][1] == "#":
            if i + 2 < n and toks[i + 1][1] == "!" and toks[i + 2][1] == "[":
                i = skip_pair(toks, i + 2)
                continue
            if i + 1 < n and toks[i + 1][1] == "[":
                i = skip_pair(toks, i + 1)
                continue
        if toks[i][1] == "fn" and i + 1 < n and _is_ident_name(toks[i + 1]):
            j = i - 1
            while j >= 0 and toks[j][1] in _FN_MODS:
                j -= 1
            is_pub = j >= 0 and toks[j][1] == "pub"
            start_tok = j if is_pub else j + 1
            end_idx = _scan_fn_end(toks, i)
            s_off, e_off = toks[start_tok][2], toks[end_idx - 1][3]
            sl = prod.count("\n", 0, s_off)
            el = prod.count("\n", 0, max(s_off, e_off - 1))
            found.append((toks[i + 1][1], is_pub, sl, el, s_off, e_off))
        i += 1
    return found


def extract_oversized_prod_fns(rel: str, clean_lines: list[str], line_cap: int) -> list[tuple[str, int]]:
    """Return `(rel::fn_name, span_lines)` for every production `fn` outside strictly test-only items."""
    return [(f"{rel}::{n}", el - sl + 1) for n, _, sl, el, _, _ in _iter_prod_fns("\n".join(clean_lines)) if el - sl + 1 > line_cap]


def extract_prod_pub_fn_spans(masked: str) -> list[tuple[str, int, int, int, int]]:
    """Return `(fn_name, start_line, end_line, start_off, end_off)` for unrestricted production `pub fn` items."""
    return [(n, sl, el, so, eo) for n, is_pub, sl, el, so, eo in _iter_prod_fns(masked) if is_pub]


def extract_prod_pub_fns(clean_lines: list[str]) -> list[tuple[str, int, int]]:
    """Return `(fn_name, start_line, end_line)` for unrestricted production `pub fn` items."""
    return [(n, sl, el) for n, sl, el, _, _ in extract_prod_pub_fn_spans("\n".join(clean_lines))]


def body_calls_fn(masked_body: str, callee: str) -> bool:
    """Return True if `masked_body` invokes `callee(...)` or `callee::<...>(...)` (including `[T; N]` turbofish)."""
    toks = tokenize_rust(masked_body)
    n = len(toks)
    for i, (kind, text, _, _) in enumerate(toks):
        if kind != "ID" or text != callee:
            continue
        k = i + 1
        if k + 1 < n and toks[k][1] == "::" and toks[k + 1][1] == "<":
            k = skip_angles(toks, k + 1)
        if k < n and toks[k][1] == "(":
            return True
    return False
