"""Top-down item-only Rust structural scanner and function/test span extractor.

Built on `scripts/rust_lexer.py` and consumed by both `scripts/check-anti-cheat.py` and
`scripts/check-anti-bloat.py`.

Architectural Fail-Closed Invariant:
  - Test-only masking (`strict_spans`) walks ONLY Rust item grammar top-down across file scope
    and production container bodies (`mod { ... }`, `impl { ... }`, `trait { ... }`, `extern { ... }`).
  - Generic `<...>` parameter lists, function parameter lists `(...)`, struct/enum/union fields,
    and production function/const bodies are skipped atomically—so `#[cfg(test)]` inside generics,
    params, expressions, statements, or match arms can NEVER mask or swallow production code.
  - Auditing (`audit_spans` for soft-skips, `extract_oversized_tests`, `_iter_prod_fns`) still
    covers all nesting depths so hidden nested `#[test]` or `pub fn` items cannot evade gates.
"""

from __future__ import annotations

import sys

sys.dont_write_bytecode = True

from rust_attrs import (  # noqa: E402
    collect_test_attr_aliases,
    collect_test_macro_names,
    has_hash_test_bracket,
    has_test_attr_in_args,
    is_alias_test_attr,
    is_dynamic_attr,
    is_forwarded_meta_at,
    macro_lhs_and_forwarded_spans,
)
from rust_lexer import (  # noqa: E402
    PAIRS,
    RUST_STRICT_KWS,
    Tok,
    classify_attr,
    is_test_audit_cfg,
    norm_ident,
    scan_attr_chain,
    skip_angles,
    skip_pair,
    strip_rust_comments,
    tokenize_rust,
)

_FN_MODS = frozenset(("async", "const", "unsafe", "extern", "safe"))
_CONTAINERS = frozenset(("mod", "trait", "impl"))
_DATA_ITEMS = frozenset(("struct", "enum"))
_SEMI_ITEMS = frozenset(("use", "type", "static"))


def _is_ident_name(tok: Tok) -> bool:
    return tok[0] == "ID" and tok[1] not in RUST_STRICT_KWS


def _match_fn_name(toks: list[Tok], idx: int, limit: int) -> tuple[str, int] | None:
    """Match a function name identifier or `macro_rules!` `$name` metavariable after `fn`."""
    if idx < limit and _is_ident_name(toks[idx]):
        return norm_ident(toks[idx][1]), idx + 1
    if idx + 1 < limit and toks[idx][1] == "$" and _is_ident_name(toks[idx + 1]):
        return f"${toks[idx + 1][1]}", idx + 2
    return None


def _scan_fn_end(toks: list[Tok], fn_idx: int, limit: int) -> int:
    """Return exclusive end token index of `fn <id|$id>[<...>](...) [-> ...] [where ...] ({ ... } | ;)`."""
    matched = _match_fn_name(toks, fn_idx + 1, limit)
    k = matched[1] if matched is not None else fn_idx + 2
    if k < limit and toks[k][1] == "<":
        k = min(limit, skip_angles(toks, k))
    if k < limit and toks[k][1] == "(":
        k = min(limit, skip_pair(toks, k))
    while k < limit:
        t = toks[k][1]
        if t == "{":
            if k >= 2 and toks[k - 1][1] == "!" and toks[k - 2][0] == "ID":
                k = min(limit, skip_pair(toks, k))
                continue
            return min(limit, skip_pair(toks, k))
        if t == ";":
            return k + 1
        if t in ("(", "["):
            k = min(limit, skip_pair(toks, k))
        elif t == "<":
            k = min(limit, skip_angles(toks, k))
        elif t in ("}", ")", "]"):
            return k
        else:
            k += 1
    return limit


def _scan_header_to_body_or_semi(toks: list[Tok], k: int, limit: int) -> tuple[int, int]:
    """Scan item header skipping `()`, `[]`, `<...>` up to `{ ... }` or `;`.

    Returns `(body_brace_idx_or_neg1, exclusive_end_idx)`.
    """
    while k < limit:
        t = toks[k][1]
        if t == "{":
            if k >= 2 and toks[k - 1][1] == "!" and toks[k - 2][0] == "ID":
                k = min(limit, skip_pair(toks, k))
                continue
            return k, min(limit, skip_pair(toks, k))
        if t == ";":
            return -1, k + 1
        if t in ("(", "["):
            k = min(limit, skip_pair(toks, k))
        elif t == "<":
            k = min(limit, skip_angles(toks, k))
        elif t in ("}", ")", "]"):
            return -1, k
        else:
            k += 1
    return -1, limit


def _scan_to_semi(toks: list[Tok], k: int, limit: int) -> int:
    while k < limit:
        t = toks[k][1]
        if t == ";":
            return k + 1
        if t in PAIRS:
            k = min(limit, skip_pair(toks, k))
        elif t in ("}", ")", "]"):
            return k
        else:
            k += 1
    return limit


def _try_scan_macro_item(toks: list[Tok], k: int, limit: int) -> int | None:
    """Match `macro_rules! <id> <delim>[;]` or `[::]path::mac! <delim>[;]` at item level."""
    j = k + 1 if (k < limit and toks[k][1] == "::") else k
    if j >= limit or toks[j][0] != "ID":
        return None
    while j < limit and toks[j][0] == "ID":
        j += 1
        if j < limit and toks[j][1] == "::":
            j += 1
        else:
            break
    if j >= limit or toks[j][1] != "!":
        return None
    j += 1
    if toks[k][1] == "macro_rules" and j < limit and _is_ident_name(toks[j]):
        j += 1
    if j >= limit or toks[j][1] not in PAIRS:
        return None
    delim = toks[j][1]
    end = min(limit, skip_pair(toks, j))
    if delim != "{" and end < limit and toks[end][1] == ";":
        end += 1
    return end


def _parse_item_after_attrs(toks: list[Tok], k: int, limit: int) -> tuple[str, int, int]:
    """Parse one Rust item starting after outer attributes.

    Returns `(kind: 'fn'|'container'|'item'|'unknown', brace_idx_or_neg1, exclusive_end_idx)`.
    """
    while k < limit:
        t = toks[k][1]
        if t == "pub":
            k += 1
            if k < limit and toks[k][1] == "(":
                k = min(limit, skip_pair(toks, k))
        elif t == "default" and k + 1 < limit and toks[k + 1][1] in ("fn", "const", "type", "unsafe", "async", "extern", "impl"):
            k += 1
        elif t == "const" and k + 1 < limit and toks[k + 1][1] in ("fn", "unsafe", "extern"):
            k += 1
        elif t == "async" and k + 1 < limit and toks[k + 1][1] in ("fn", "unsafe", "extern"):
            k += 1
        elif t == "unsafe" and k + 1 < limit and toks[k + 1][1] in ("fn", "unsafe", "extern", "trait", "impl", "static"):
            k += 1
        elif t == "safe" and k + 1 < limit and toks[k + 1][1] in ("fn", "static"):
            k += 1
        elif t == "extern":
            nxt = k + 2 if (k + 1 < limit and toks[k + 1][0] == "STR") else k + 1
            if nxt < limit and toks[nxt][1] == "fn":
                k = nxt
            else:
                break
        else:
            break
    if k >= limit:
        return "unknown", -1, limit

    kw = toks[k][1]
    if kw == "fn" and _match_fn_name(toks, k + 1, limit) is not None:
        return "fn", -1, _scan_fn_end(toks, k, limit)

    is_extern_block = kw == "extern" and (
        (k + 1 < limit and toks[k + 1][1] == "{")
        or (k + 2 < limit and toks[k + 1][0] == "STR" and toks[k + 2][1] == "{")
    )
    if kw in _CONTAINERS or is_extern_block:
        brace, end = _scan_header_to_body_or_semi(toks, k + 1, limit)
        return ("container" if brace != -1 else "item"), brace, end

    is_union = kw == "union" and k + 2 < limit and _is_ident_name(toks[k + 1]) and toks[k + 2][1] in ("<", "{", "where")
    if kw in _DATA_ITEMS or is_union:
        _, end = _scan_header_to_body_or_semi(toks, k + 1, limit)
        return "item", -1, end

    is_const_item = kw == "const" and k + 1 < limit and _is_ident_name(toks[k + 1])
    if kw in _SEMI_ITEMS or is_const_item or (kw == "extern" and k + 1 < limit and toks[k + 1][1] == "crate"):
        return "item", -1, _scan_to_semi(toks, k + 1, limit)

    mac_end = _try_scan_macro_item(toks, k, limit)
    if mac_end is not None:
        return "item", -1, mac_end

    if toks[k][1] in PAIRS:
        return "unknown", -1, min(limit, skip_pair(toks, k))
    return "unknown", -1, k + 1


def _walk_items(
    toks: list[Tok],
    start: int,
    limit: int,
    strict_spans: list[tuple[int, int]],
    audit_spans: list[tuple[int, int]],
    container_span: tuple[int, int] | None = None,
) -> None:
    """Recursively walk top-level / `mod` / `impl` / `trait` / `extern` items to collect test spans."""
    i = start
    inner_strict_cfg, inner_audit_cfg = False, False
    while i + 2 < limit and toks[i][1] == "#" and toks[i + 1][1] == "!" and toks[i + 2][1] == "[":
        end_attr = min(limit, skip_pair(toks, i + 2))
        inner_toks = toks[i + 3 : end_attr - 1]
        if classify_attr(inner_toks)[0]:
            inner_strict_cfg = True
        elif is_test_audit_cfg(inner_toks):
            inner_audit_cfg = True
        i = end_attr
    if inner_strict_cfg and container_span is not None:
        strict_spans.append(container_span)
        audit_spans.append(container_span)
        return
    if inner_audit_cfg and container_span is not None:
        audit_spans.append(container_span)
    while i < limit:
        if toks[i][1] == ";":
            i += 1
            continue
        if i + 2 < limit and toks[i][1] == "#" and toks[i + 1][1] == "!" and toks[i + 2][1] == "[":
            i = min(limit, skip_pair(toks, i + 2))
            continue

        item_start = i
        chain = scan_attr_chain(toks, i)
        if chain is not None:
            attrs, cur = chain
            cls = [classify_attr(a) for a in attrs]
            is_cfg = any(c for c, _, _ in cls)
            is_audit_cfg = any(is_test_audit_cfg(a) for a in attrs)
            is_uncond_test = any(u for _, u, _ in cls)
            is_poss_test = any(p for _, _, p in cls)
        else:
            cur, is_cfg, is_audit_cfg, is_uncond_test, is_poss_test = i, False, False, False, False

        if cur >= limit:
            break
        kind, brace, end = _parse_item_after_attrs(toks, cur, limit)
        if end <= i:
            i += 1
            continue

        is_strict = kind != "unknown" and (is_cfg or (kind == "fn" and is_uncond_test))
        if is_strict:
            span = (toks[item_start][2], toks[end - 1][3])
            strict_spans.append(span)
            audit_spans.append(span)
        else:
            if (kind != "unknown" and is_audit_cfg) or (kind == "fn" and is_poss_test):
                audit_spans.append((toks[item_start][2], toks[end - 1][3]))
            if kind == "container" and brace != -1 and end - 1 > brace + 1:
                _walk_items(
                    toks,
                    brace + 1,
                    end - 1,
                    strict_spans,
                    audit_spans,
                    (toks[item_start][2], toks[end - 1][3]),
                )
        i = end


def _skip_fn_mods_forward(toks: list[Tok], k: int, limit: int) -> int:
    if k < limit and toks[k][1] == "pub":
        k = min(limit, skip_pair(toks, k + 1)) if (k + 1 < limit and toks[k + 1][1] == "(") else k + 1
    while k < limit:
        t = toks[k][1]
        if t == "extern":
            k += 2 if (k + 1 < limit and toks[k + 1][0] == "STR") else 1
        elif t in _FN_MODS or t == "default":
            k += 1
        else:
            break
    return k


def _iter_test_macro_calls(
    toks: list[Tok], test_macros: set[str], aliases: set[str] | None = None
) -> list[tuple[str, int, int]]:
    calls, i, n = [], 0, len(toks)
    while i + 2 < n:
        if toks[i][0] == "ID" and toks[i][1] != "macro_rules" and toks[i + 1][1] == "!" and toks[i + 2][1] in PAIRS:
            if not (i >= 2 and toks[i - 2][1] == "macro_rules" and toks[i - 1][1] == "!"):
                end = skip_pair(toks, i + 2)
                mac, args = norm_ident(toks[i][1]), toks[i + 3 : end - 1]
                if (
                    mac in test_macros
                    or any(t[0] == "ID" and norm_ident(t[1]) in test_macros for t in args)
                    or has_hash_test_bracket(args, aliases)
                    or has_test_attr_in_args(args, aliases)
                ):
                    calls.append((mac, toks[i][2], toks[end - 1][3]))
                    i = end
                    continue
        i += 1
    return calls


def _iter_possible_test_fns(toks: list[Tok], aliases: set[str] | None = None) -> list[tuple[str, int, int, int]]:
    """Return `(fn_name, attr_start_off, sig_start_off, end_off)` for all `#[test]` / aliased / `cfg_attr` test fns."""
    al = aliases or set()
    lhs_ranges, arm_fwd = macro_lhs_and_forwarded_spans(toks)
    found: list[tuple[str, int, int, int]] = []
    i, n = 0, len(toks)
    while i < n:
        if toks[i][1] == "#":
            chain = scan_attr_chain(toks, i)
            if chain is not None:
                attrs, cur = chain
                in_lhs = any(s <= i < e for s, e in lhs_ranges)
                if not in_lhs and any(
                    not is_forwarded_meta_at(a, toks[i][2], arm_fwd)
                    and (classify_attr(a)[2] or is_alias_test_attr(a, al) or is_dynamic_attr(a))
                    for a in attrs
                ):
                    k = _skip_fn_mods_forward(toks, cur, n)
                    matched = _match_fn_name(toks, k + 1, n) if (k < n and toks[k][1] == "fn") else None
                    if matched is not None:
                        end_idx = _scan_fn_end(toks, k, n)
                        found.append((matched[0], toks[i][2], toks[cur][2], toks[end_idx - 1][3]))
                        i = end_idx
                        continue
                i = cur
                continue
        i += 1
    return found


def _collect_test_spans(masked: str) -> tuple[list[tuple[int, int]], list[tuple[int, int]]]:
    """Return `(strict_item_test_spans, all_test_audit_spans)` as exact char `(start, end)` ranges."""
    toks = tokenize_rust(masked)
    strict_spans: list[tuple[int, int]] = []
    audit_spans: list[tuple[int, int]] = []
    file_span = (toks[0][2], toks[-1][3]) if toks else None
    _walk_items(toks, 0, len(toks), strict_spans, audit_spans, file_span)
    aliases = collect_test_attr_aliases(toks)
    for _, attr_s, _, end_o in _iter_possible_test_fns(toks, aliases):
        if not any(es <= attr_s and end_o <= ee for es, ee in audit_spans):
            audit_spans.append((attr_s, end_o))
    for _, cs, ce in _iter_test_macro_calls(toks, collect_test_macro_names(toks, aliases), aliases):
        if not any(es <= cs and ce <= ee for es, ee in audit_spans):
            audit_spans.append((cs, ce))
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


def find_block_end(clean_lines: list[str], start_idx: int) -> int:
    """Return 0-based closing line of the Rust item starting at `start_idx`."""
    if start_idx >= len(clean_lines):
        return max(0, len(clean_lines) - 1)
    tail = "\n".join(clean_lines[start_idx:])
    toks = tokenize_rust(tail)
    if not toks:
        return start_idx
    chain = scan_attr_chain(toks, 0)
    _, _, end_idx = _parse_item_after_attrs(toks, chain[1] if chain else 0, len(toks))
    end_off = toks[end_idx - 1][3] if end_idx > 0 else 0
    return start_idx + tail.count("\n", 0, max(0, end_off - 1))


def split_prod_and_cfg_test(code: str) -> tuple[str, list[tuple[int, str]]]:
    """Split Rust source into `(prod_only_code, [(start_line, test_block), ...])`."""
    keep = strip_rust_comments(code, mask_literals=False)
    masked = strip_rust_comments(code, mask_literals=True)
    strict_spans, audit_spans = _collect_test_spans(masked)
    return _mask_spans(keep, strict_spans), [(keep.count("\n", 0, s) + 1, keep[s:e]) for s, e in audit_spans]


def extract_oversized_tests(rel: str, clean_lines: list[str], line_cap: int) -> list[tuple[str, int]]:
    """Return `(rel::fn_name, span_lines)` for every `#[test]` / aliased / macro-generated test > `line_cap`."""
    masked = "\n".join(clean_lines)
    toks = tokenize_rust(masked)
    results: list[tuple[str, int]] = []
    aliases = collect_test_attr_aliases(toks)
    for name, _, s_off, e_off in _iter_possible_test_fns(toks, aliases):
        span = masked.count("\n", 0, max(s_off, e_off - 1)) - masked.count("\n", 0, s_off) + 1
        if span > line_cap:
            results.append((f"{rel}::{name}", span))
    for mac, s_off, e_off in _iter_test_macro_calls(toks, collect_test_macro_names(toks, aliases), aliases):
        span = masked.count("\n", 0, max(s_off, e_off - 1)) - masked.count("\n", 0, s_off) + 1
        if span > line_cap:
            line = masked.count("\n", 0, s_off) + 1
            results.append((f"{rel}::{mac}!@L{line}", span))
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
        matched = _match_fn_name(toks, i + 1, n) if toks[i][1] == "fn" else None
        if matched is not None:
            j = i - 1
            while j >= 0:
                if toks[j][0] == "STR" and j > 0 and toks[j - 1][1] == "extern":
                    j -= 2
                elif toks[j][1] in _FN_MODS or toks[j][1] == "default":
                    j -= 1
                else:
                    break
            is_pub = j >= 0 and toks[j][1] == "pub"
            start_tok = j if is_pub else j + 1
            end_idx = _scan_fn_end(toks, i, n)
            s_off, e_off = toks[start_tok][2], toks[end_idx - 1][3]
            sl = prod.count("\n", 0, s_off)
            el = prod.count("\n", 0, max(s_off, e_off - 1))
            found.append((matched[0], is_pub, sl, el, s_off, e_off))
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
    """Return True if `masked_body` invokes `callee(...)` or `callee::<...>(...)` (including `[T; N]` & `r#` raw idents)."""
    target = norm_ident(callee)
    toks = tokenize_rust(masked_body)
    n = len(toks)
    for i, (kind, text, _, _) in enumerate(toks):
        if kind != "ID" or norm_ident(text) != target:
            continue
        k = i + 1
        if k + 1 < n and toks[k][1] == "::" and toks[k + 1][1] == "<":
            k = skip_angles(toks, k + 1)
        if k < n and toks[k][1] == "(":
            return True
    return False
