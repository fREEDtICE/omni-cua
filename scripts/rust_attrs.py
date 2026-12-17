"""Kleene 3-valued Rust `cfg`/`cfg_attr`/`test` classifier and forbidden-attribute auditor.

Built on `scripts/rust_lexer.py` and re-exported by it for existing callers.
"""

from __future__ import annotations

import sys

sys.dont_write_bytecode = True

from rust_lexer import PAIRS, Tok, norm_ident, skip_pair, tokenize_rust  # noqa: E402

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
    n, segs = len(inner), []
    if n >= 2 and inner[0][1] == "$" and inner[1][1] == "crate":
        segs.append("$crate")
        j = 3 if (n >= 3 and inner[2][1] == "::") else 2
    else:
        j = 1 if (inner and inner[0][1] == "::") else 0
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
        uncond_tst = pv == _CFG_T and tv != _CFG_F and any(classify_attr(s)[1] for s in segs[1:] if s)
        poss_tst = tv != _CFG_F and any(classify_attr(x)[2] for s in segs[1:] if s for x in expand_rep_subs(s))
        return strict_cfg, uncond_tst, poss_tst
    if segs_id[-1] == "test" and (j == n or (inner[j][1] in PAIRS and skip_pair(inner, j) == n)):
        is_anchored = bool(inner) and inner[0][1] == "::"
        return False, (is_anchored and path_str in _STRICT_TEST_PATHS), True
    return False, False, False


def is_metavar(toks: list[Tok], idx: int) -> bool:
    return toks[idx][1] == "$" and not (idx + 1 < len(toks) and toks[idx + 1][1] == "crate")


def _has_top_rep(toks: list[Tok]) -> bool:
    depth = 0
    for k, tok in enumerate(toks):
        if depth == 0 and tok[1] == "$" and k + 1 < len(toks) and toks[k + 1][1] == "(":
            return True
        if tok[1] in PAIRS:
            depth += 1
        elif tok[1] in (")", "]", "}"):
            depth = max(0, depth - 1)
    return False


def expand_rep_subs(sub: list[Tok]) -> list[list[Tok]]:
    out, cur, i, n = [], [], 0, len(sub)
    while i < n:
        if sub[i][1] == "$" and i + 1 < n and sub[i + 1][1] == "(":
            end = skip_pair(sub, i + 1)
            rep_in = sub[i + 2 : end - 1]
            if cur or not rep_in or rep_in[0][1] in ("(", "[", "{", "=", ","):
                cur.extend(sub[i:end])
                i = end
                continue
            for inner_seg in _split_top_commas(rep_in):
                if inner_seg:
                    out.extend(expand_rep_subs(inner_seg))
            i = end + (1 if end < n and sub[end][1] in ("*", "+", "?") else 0)
            continue
        if sub[i][1] in PAIRS:
            end = skip_pair(sub, i)
            cur.extend(sub[i:end])
            i = end
            continue
        cur.append(sub[i])
        i += 1
    if cur:
        out.append(cur)
    return out


def cfg_attr_args(inner: list[Tok]) -> tuple[bool, list[list[Tok]]] | None:
    segs_id, j = parse_attr_path(inner)
    if not segs_id or "::".join(segs_id) not in _CFG_ATTR_PATHS or j + 2 > len(inner) or inner[j][1] != "(" or skip_pair(inner, j) != len(inner):
        return None
    arg_toks = inner[j + 1 : len(inner) - 1]
    segs = _split_top_commas(arg_toks)
    is_unsplit = (len(segs) < 2 and any(is_metavar(arg_toks, k) for k in range(len(arg_toks)))) or (bool(segs) and _has_top_rep(segs[0]))
    subs = [x for seg in segs[1:] if seg for x in expand_rep_subs(seg)]
    return is_unsplit, subs


def is_dynamic_attr(inner: list[Tok]) -> bool:
    for k, tok in enumerate(inner):
        if tok[1] in ("(", "="):
            break
        if is_metavar(inner, k):
            return True
    if _has_top_rep(inner):
        return True
    ca = cfg_attr_args(inner)
    return ca is not None and (ca[0] or any(is_dynamic_attr(sub) for sub in ca[1]))


def is_cfg_test_attr(attr_text: str) -> bool:
    """Return True iff `#[cfg(...)]` or unconditional `#[cfg_attr(..., cfg(...))]` is strictly test-only."""
    return classify_attr(tokenize_rust(attr_text))[0]


from rust_macro_audit import (  # noqa: E402, F401
    collect_test_attr_aliases,
    collect_test_macro_names,
    find_forbidden_attrs,
    has_hash_test_bracket,
    has_test_attr_in_args,
    is_alias_test_attr,
    is_forwarded_meta_at,
    macro_lhs_and_forwarded_spans,
)
