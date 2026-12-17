"""Kleene 3-valued Rust `cfg`/`cfg_attr`/`test` classifier and forbidden-attribute auditor.

Built on `scripts/rust_lexer.py` and re-exported by it for existing callers.
"""

from __future__ import annotations

import sys

sys.dont_write_bytecode = True

from rust_lexer import PAIRS, RUST_STRICT_KWS, Tok, norm_ident, scan_attr_chain, skip_pair, tokenize_rust  # noqa: E402

_CFG_F, _CFG_U, _CFG_T = 0, 1, 2
_STRICT_TEST_PATHS = frozenset(
    f"{root}::prelude::{ed}::test"
    for root in ("core", "std")
    for ed in ("v1", "rust_2015", "rust_2018", "rust_2021", "rust_2024")
)
_CFG_PATHS = frozenset(("cfg", "core::prelude::v1::cfg", "std::prelude::v1::cfg"))
_CFG_ATTR_PATHS = frozenset(("cfg_attr", "core::prelude::v1::cfg_attr", "std::prelude::v1::cfg_attr"))


def _split_top_commas(toks: list[Tok], seps: tuple[str, ...] = (",",)) -> list[list[Tok]]:
    parts, cur, i, n = [], [], 0, len(toks)
    while i < n:
        if toks[i][1] in PAIRS:
            end = skip_pair(toks, i)
            cur.extend(toks[i:end])
            i = end
        elif toks[i][1] in seps:
            parts.append(cur)
            cur, i = [], i + 1
        else:
            cur.append(toks[i])
            i += 1
    if cur:
        parts.append(cur)
    return parts


def _eval_cfg_toks(toks: list[Tok], test_val: int) -> int | None:
    pos, n = 0, len(toks)

    def pred() -> int | None:
        nonlocal pos
        if pos >= n or toks[pos][0] != "ID":
            return None
        raw = toks[pos][1]
        name, has_path = norm_ident(raw), False
        pos += 1
        while pos < n and toks[pos][1] == "::":
            pos += 1
            if pos >= n or toks[pos][0] != "ID":
                return None
            pos, has_path = pos + 1, True
        if pos < n and toks[pos][1] == "=":
            pos += 1
            if pos < n and toks[pos][0] == "STR":
                pos += 1
            elif pos < n and toks[pos][1] not in (",", ")"):
                return None
            return _CFG_U
        if pos < n and toks[pos][1] == "(":
            if has_path or name not in ("not", "all", "any"):
                return None
            pos, args = pos + 1, []
            while pos < n and toks[pos][1] != ")":
                v = pred()
                if v is None:
                    return None
                args.append(v)
                if pos < n and toks[pos][1] == ",":
                    pos += 1
                elif pos < n and toks[pos][1] != ")":
                    return None
            if pos >= n or toks[pos][1] != ")":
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
            if raw == "true":
                return _CFG_T
            if raw == "false":
                return _CFG_F
            return test_val if name == "test" else _CFG_U
        return _CFG_U

    val = pred()
    return val if (val is not None and pos == n) else None


def parse_attr_path(inner: list[Tok]) -> tuple[list[str], int]:
    j, n, segs = (1 if inner and inner[0][1] == "::" else 0), len(inner), []
    while j < n and inner[j][0] == "ID":
        segs.append(norm_ident(inner[j][1]))
        j += 1
        if j < n and inner[j][1] == "::":
            j += 1
        else:
            break
    return segs, j


def _cfg_and(a: int, b: int) -> int:
    return _CFG_F if (a == _CFG_F or b == _CFG_F) else (_CFG_T if (a == _CFG_T and b == _CFG_T) else _CFG_U)


def _gate_effect(pred_val: int, sub_val: int) -> int:
    if pred_val == _CFG_F:
        return _CFG_T
    if pred_val == _CFG_T:
        return sub_val
    return _CFG_T if sub_val == _CFG_T else _CFG_U


def _eval_cfg_effect(inner: list[Tok]) -> tuple[int, int]:
    """Return `(prod_enabled, test_enabled)` Kleene values for `cfg(...)` or nested `cfg_attr(...)`."""
    segs_id, j = parse_attr_path(inner)
    if not segs_id:
        return _CFG_T, _CFG_T
    n, path_str = len(inner), "::".join(segs_id)
    if path_str in _CFG_PATHS and j + 2 <= n and inner[j][1] == "(" and skip_pair(inner, j) == n:
        p = inner[j + 1 : n - 1]
        pv, tv = _eval_cfg_toks(p, _CFG_F), _eval_cfg_toks(p, _CFG_T)
        return (_CFG_U, _CFG_U) if (pv is None or tv is None) else (pv, tv)
    if path_str in _CFG_ATTR_PATHS and j + 2 <= n and inner[j][1] == "(" and skip_pair(inner, j) == n:
        segs = _split_top_commas(inner[j + 1 : n - 1])
        if len(segs) < 2 or not segs[0]:
            return _CFG_U, _CFG_U
        pv, tv = _eval_cfg_toks(segs[0], _CFG_F), _eval_cfg_toks(segs[0], _CFG_T)
        if pv is None or tv is None:
            return _CFG_U, _CFG_U
        eff_p, eff_t = _CFG_T, _CFG_T
        for sub in segs[1:]:
            if not sub:
                continue
            sp, st = _eval_cfg_effect(sub)
            eff_p = _cfg_and(eff_p, _gate_effect(pv, sp))
            eff_t = _cfg_and(eff_t, _gate_effect(tv, st))
        return eff_p, eff_t
    return _CFG_T, _CFG_T


def _has_bare_test_pred(toks: list[Tok]) -> bool:
    return any(
        tok[0] == "ID"
        and norm_ident(tok[1]) == "test"
        and (k == 0 or toks[k - 1][1] != "::")
        and (k + 1 >= len(toks) or toks[k + 1][1] not in ("=", "::"))
        for k, tok in enumerate(toks)
    )


def _attr_has_cfg_effect(inner: list[Tok]) -> bool:
    segs_id, j = parse_attr_path(inner)
    if not segs_id or j + 2 > len(inner) or inner[j][1] != "(" or skip_pair(inner, j) != len(inner):
        return False
    path_str = "::".join(segs_id)
    if path_str in _CFG_PATHS:
        return True
    if path_str in _CFG_ATTR_PATHS:
        return any(_attr_has_cfg_effect(s) for s in _split_top_commas(inner[j + 1 : len(inner) - 1])[1:] if s)
    return False


def _cfg_mentions_test(inner: list[Tok]) -> bool:
    segs_id, j = parse_attr_path(inner)
    if not segs_id or j + 2 > len(inner) or inner[j][1] != "(" or skip_pair(inner, j) != len(inner):
        return False
    path_str = "::".join(segs_id)
    if path_str in _CFG_PATHS:
        return _has_bare_test_pred(inner[j + 1 : len(inner) - 1])
    if path_str in _CFG_ATTR_PATHS:
        segs = _split_top_commas(inner[j + 1 : len(inner) - 1])
        subs = [s for s in segs[1:] if s]
        return bool(segs) and (
            (_has_bare_test_pred(segs[0]) and any(_attr_has_cfg_effect(s) for s in subs))
            or any(_cfg_mentions_test(s) for s in subs)
        )
    return False


def is_test_audit_cfg(inner: list[Tok]) -> bool:
    """Return True when `cfg`/`cfg_attr` can be enabled under `test` and depends on `test` (audit-only)."""
    eff_p, eff_t = _eval_cfg_effect(inner)
    return eff_t != _CFG_F and (eff_p != eff_t or _cfg_mentions_test(inner))


def classify_attr(inner: list[Tok]) -> tuple[bool, bool, bool]:
    """Return `(is_strict_cfg_test, is_uncond_test_attr, is_possible_test_attr)` for tokens inside `#[...]`."""
    segs_id, j = parse_attr_path(inner)
    if not segs_id:
        return False, False, False
    n, path_str = len(inner), "::".join(segs_id)
    eff_p, eff_t = _eval_cfg_effect(inner)
    strict_cfg = eff_p == _CFG_F and eff_t in (_CFG_T, _CFG_U)
    if path_str in _CFG_PATHS and j + 2 <= n and inner[j][1] == "(" and skip_pair(inner, j) == n:
        return strict_cfg, False, False
    if path_str in _CFG_ATTR_PATHS and j + 2 <= n and inner[j][1] == "(" and skip_pair(inner, j) == n:
        segs = _split_top_commas(inner[j + 1 : n - 1])
        if len(segs) < 2 or not segs[0]:
            return False, False, False
        pv, tv = _eval_cfg_toks(segs[0], _CFG_F), _eval_cfg_toks(segs[0], _CFG_T)
        if pv is None or tv is None:
            return False, False, False
        subs = [classify_attr(s) for s in segs[1:] if s]
        uncond_tst = pv == _CFG_T and tv != _CFG_F and any(u for _, u, _ in subs)
        poss_tst = tv != _CFG_F and any(p for _, _, p in subs)
        return strict_cfg, uncond_tst, poss_tst
    if segs_id[-1] == "test" and (j == n or (inner[j][1] == "(" and skip_pair(inner, j) == n)):
        is_anchored = bool(inner) and inner[0][1] == "::"
        return False, (is_anchored and path_str in _STRICT_TEST_PATHS), True
    return False, False, False


def _args_have_forbidden_lint(args: list[Tok]) -> bool:
    for k, tok in enumerate(args):
        if tok[1] == "$" and k + 1 < len(args) and args[k + 1][0] == "ID":
            return True
        if tok[0] != "ID":
            continue
        name = norm_ident(tok[1])
        if name == "warnings" or (name == "clippy" and k + 1 < len(args) and args[k + 1][1] == "::"):
            return True
    return False


def is_dynamic_cfg_attr(inner: list[Tok]) -> bool:
    segs_id, j = parse_attr_path(inner)
    if not segs_id or "::".join(segs_id) not in _CFG_ATTR_PATHS or j + 2 > len(inner) or inner[j][1] != "(" or skip_pair(inner, j) != len(inner):
        return False
    arg_toks = inner[j + 1 : len(inner) - 1]
    segs = _split_top_commas(arg_toks)
    depth, has_top_rep = 0, False
    for k, tok in enumerate(arg_toks):
        if depth == 0 and tok[1] == "$" and k + 1 < len(arg_toks) and arg_toks[k + 1][1] == "(":
            has_top_rep = True
            break
        if tok[1] in PAIRS:
            depth += 1
        elif tok[1] in (")", "]", "}"):
            depth = max(0, depth - 1)
    return (
        (len(segs) < 2 and any(t[1] == "$" for t in arg_toks))
        or has_top_rep
        or any(sub and (sub[0][1] == "$" or is_dynamic_cfg_attr(sub)) for sub in segs[1:])
    )


def _audit_attr_inner(inner: list[Tok], check_lint: bool, check_ignore: bool) -> list[str]:
    for tok in inner:
        if tok[1] in ("(", "="):
            break
        if tok[1] == "$":
            return (["lint"] if check_lint else []) + (["ignore"] if check_ignore else [])
    if is_dynamic_cfg_attr(inner):
        return (["lint"] if check_lint else []) + (["ignore"] if check_ignore else [])
    segs_id, j = parse_attr_path(inner)
    if not segs_id:
        return []
    n, path_str = len(inner), "::".join(segs_id)
    if path_str in _CFG_ATTR_PATHS and j + 2 <= n and inner[j][1] == "(" and skip_pair(inner, j) == n:
        hits: list[str] = []
        for sub in _split_top_commas(inner[j + 1 : n - 1])[1:]:
            if sub:
                hits.extend(_audit_attr_inner(sub, check_lint, check_ignore))
        return hits
    if check_ignore and segs_id[-1] == "ignore":
        return ["ignore"]
    if check_lint and segs_id[-1] in ("allow", "expect") and j < n and inner[j][1] == "(":
        if _args_have_forbidden_lint(inner[j + 1 : skip_pair(inner, j) - 1]):
            return ["lint"]
    return []


def find_forbidden_attrs(masked: str, check_lint: bool = True, check_ignore: bool = True) -> list[tuple[int, str, str]]:
    """Return `(1-based line, kind: 'lint'|'ignore', snippet)` for forbidden outer `#[]` / inner `#![]` attrs."""
    toks = tokenize_rust(masked)
    hits: list[tuple[int, str, str]] = []
    i, n = 0, len(toks)
    while i < n:
        if toks[i][1] == "#":
            b_idx = i + 2 if (i + 2 < n and toks[i + 1][1] == "!" and toks[i + 2][1] == "[") else (
                i + 1 if (i + 1 < n and toks[i + 1][1] == "[") else -1
            )
            if b_idx != -1:
                end = skip_pair(toks, b_idx)
                kinds = _audit_attr_inner(toks[b_idx + 1 : end - 1], check_lint, check_ignore)
                if kinds:
                    line = masked.count("\n", 0, toks[i][2]) + 1
                    snip = " ".join(masked[toks[i][2] : toks[end - 1][3]].split())
                    for kind in dict.fromkeys(kinds):
                        hits.append((line, kind, snip))
                i = end
                continue
            is_bare_hash_arg = (
                (i + 1 < n and toks[i + 1][1] in (",", ")", "]", "}", ";"))
                or (i + 2 < n and toks[i + 1][1] == "!" and toks[i + 2][1] in (",", ")", "]", "}", ";"))
            )
            is_hash_attr_head = (
                i + 1 < n
                and toks[i + 1][0] == "ID"
                and norm_ident(toks[i + 1][1]) in ("allow", "expect", "ignore", "cfg_attr", "cfg", "test")
            )
            if is_bare_hash_arg or is_hash_attr_head:
                line = masked.count("\n", 0, toks[i][2]) + 1
                for kind in (["lint"] if check_lint else []) + (["ignore"] if check_ignore else []):
                    hits.append((line, kind, "# (standalone macro attr token)"))
        i += 1
    return hits


def is_cfg_test_attr(attr_text: str) -> bool:
    """Return True iff `#[cfg(...)]` or unconditional `#[cfg_attr(..., cfg(...))]` is strictly test-only."""
    return classify_attr(tokenize_rust(attr_text))[0]


def _collect_use_alias_edges(toks: list[Tok]) -> list[tuple[str, str]]:
    edges: list[tuple[str, str]] = []
    i, n = 0, len(toks)
    while i < n:
        if toks[i][1] == "use":
            end = i + 1
            while end < n and toks[end][1] != ";":
                end = skip_pair(toks, end) if toks[end][1] in PAIRS else end + 1
            for k in range(i + 1, min(end, n) - 2):
                if (
                    toks[k][0] == "ID"
                    and toks[k + 1][1] == "as"
                    and toks[k + 2][0] == "ID"
                    and toks[k + 2][1] not in RUST_STRICT_KWS
                ):
                    edges.append((norm_ident(toks[k][1]), norm_ident(toks[k + 2][1])))
            i = end + 1
            continue
        i += 1
    return edges


def _expand_alias_closure(seed: set[str], edges: list[tuple[str, str]]) -> set[str]:
    known, changed = set(seed), True
    while changed:
        changed = False
        for src, dst in edges:
            if src in known and dst not in known:
                known.add(dst)
                changed = True
    return known


def collect_test_attr_aliases(toks: list[Tok]) -> set[str]:
    """Collect transitive local aliases created by `use ...::<test|alias> as <alias>;` for audit-only test detection."""
    return _expand_alias_closure({"test"}, _collect_use_alias_edges(toks)) - {"test"}


def is_alias_test_attr(attr_toks: list[Tok], aliases: set[str]) -> bool:
    if not aliases or not attr_toks:
        return False
    segs, j = parse_attr_path(attr_toks)
    if not segs:
        return False
    n, path_str = len(attr_toks), "::".join(segs)
    if path_str in _CFG_ATTR_PATHS and j + 2 <= n and attr_toks[j][1] == "(" and skip_pair(attr_toks, j) == n:
        parts = _split_top_commas(attr_toks[j + 1 : n - 1])
        if len(parts) < 2 or not parts[0] or _eval_cfg_toks(parts[0], _CFG_T) == _CFG_F:
            return False
        return any(is_alias_test_attr(sub, aliases) for sub in parts[1:] if sub)
    return segs[-1] in aliases and (j == n or (attr_toks[j][1] == "(" and skip_pair(attr_toks, j) == n))


def collect_test_macro_names(toks: list[Tok], aliases: set[str] | None = None) -> set[str]:
    """Collect transitive local `macro_rules!` names (incl. `use as` & `$m!` dispatchers) emitting tests."""
    al = aliases or set()
    edges = _collect_use_alias_edges(toks)
    defs: list[tuple[str, list[Tok]]] = []
    i, n = 0, len(toks)
    while i + 3 < n:
        if (
            toks[i][1] == "macro_rules"
            and toks[i + 1][1] == "!"
            and toks[i + 2][0] == "ID"
            and toks[i + 2][1] not in RUST_STRICT_KWS
            and toks[i + 3][1] in PAIRS
        ):
            end = skip_pair(toks, i + 3)
            defs.append((norm_ident(toks[i + 2][1]), toks[i + 4 : end - 1]))
            i = end
            continue
        i += 1
    names: set[str] = set()
    for mac, body in defs:
        k = 0
        while k < len(body):
            chain = scan_attr_chain(body, k) if body[k][1] == "#" else None
            if chain is not None:
                if any(
                    classify_attr(a)[2] or is_test_audit_cfg(a) or is_alias_test_attr(a, al) or is_dynamic_cfg_attr(a)
                    for a in chain[0]
                ):
                    names.add(mac)
                    break
                k = chain[1]
                continue
            k += 1
    meta_makers = {
        mac
        for mac, body in defs
        if any(
            body[k][1] == "macro_rules" and k + 2 < len(body) and body[k + 1][1] == "!" and body[k + 2][1] == "$"
            for k in range(len(body))
        )
    }
    changed = True
    while changed:
        changed = False
        expanded = _expand_alias_closure(names, edges)
        if len(expanded) > len(names):
            names, changed = expanded, True
        for k in range(max(0, n - 2)):
            if (
                toks[k][0] == "ID"
                and norm_ident(toks[k][1]) in (names & meta_makers)
                and toks[k + 1][1] == "!"
                and toks[k + 2][1] in PAIRS
            ):
                end = skip_pair(toks, k + 2)
                for arg in toks[k + 3 : end - 1]:
                    if arg[0] == "ID" and arg[1] not in RUST_STRICT_KWS:
                        cand = norm_ident(arg[1])
                        if cand not in names:
                            names.add(cand)
                            changed = True
        for mac, body in defs:
            if mac in names or not names:
                continue
            refs_known = any(t[0] == "ID" and norm_ident(t[1]) in names for t in body)
            calls_ho = any(
                body[k][1] == "$"
                and k + 2 < len(body)
                and body[k + 1][0] == "ID"
                and (
                    body[k + 2][1] == "!"
                    or (
                        k + 4 < len(body)
                        and body[k + 2][1] == "$"
                        and body[k + 3][0] == "ID"
                        and body[k + 4][1] in PAIRS
                    )
                )
                for k in range(len(body))
            )
            if refs_known or calls_ho:
                names.add(mac)
                changed = True
    return names
