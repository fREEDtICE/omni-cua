"""Forbidden-attribute, 4-Form macro-splice auditor, and transitive test alias/macro closure.

Built on `scripts/rust_lexer.py` and `scripts/rust_attrs.py` and re-exported by `scripts/rust_attrs.py`.
"""

from __future__ import annotations

import sys

sys.dont_write_bytecode = True

from rust_attrs import (  # noqa: E402
    _CFG_ATTR_PATHS,
    _CFG_F,
    _CFG_T,
    _eval_cfg_toks,
    _split_top_commas,
    cfg_attr_args,
    classify_attr,
    expand_rep_subs,
    is_dynamic_attr,
    is_metavar,
    is_test_audit_cfg,
    parse_attr_path,
)
from rust_lexer import (  # noqa: E402
    PAIRS,
    RUST_STRICT_KWS,
    Tok,
    iter_macro_rules_defs,
    norm_ident,
    scan_attr_chain,
    skip_pair,
    tokenize_rust,
)


def _args_have_forbidden_lint(args: list[Tok]) -> bool:
    for k, tok in enumerate(args):
        if is_metavar(args, k) and k + 1 < len(args) and args[k + 1][0] == "ID":
            return True
        if tok[0] != "ID":
            continue
        name = norm_ident(tok[1])
        if name == "warnings" or (name == "clippy" and k + 1 < len(args) and args[k + 1][1] == "::"):
            return True
    return False


def _audit_attr_inner(inner: list[Tok], check_lint: bool, check_ignore: bool, allow_dyn: bool = True) -> list[str]:
    if allow_dyn and is_dynamic_attr(inner):
        return (["lint"] if check_lint else []) + (["ignore"] if check_ignore else [])
    ca = cfg_attr_args(inner)
    if ca is not None:
        return [h for sub in ca[1] for h in _audit_attr_inner(sub, check_lint, check_ignore, allow_dyn)]
    segs_id, j = parse_attr_path(inner)
    if not segs_id:
        return []
    n = len(inner)
    if check_ignore and segs_id[-1] == "ignore":
        return ["ignore"]
    if check_lint and segs_id[-1] in ("allow", "expect") and j < n and inner[j][1] == "(":
        if _args_have_forbidden_lint(inner[j + 1 : skip_pair(inner, j) - 1]):
            return ["lint"]
    return []


def _rhs_has_hash_metavar(rhs: list[Tok]) -> bool:
    n = len(rhs)
    for k in range(n):
        if rhs[k][1] == "#" and not (k + 1 < n and rhs[k + 1][1] == "[") and not (k + 2 < n and rhs[k + 1][1] == "!" and rhs[k + 2][1] == "["):
            if (k + 1 < n and is_metavar(rhs, k + 1)) or (k + 2 < n and rhs[k + 1][1] == "!" and is_metavar(rhs, k + 2)):
                return True
    return False


def _rhs_can_splice_hash(rhs: list[Tok]) -> bool:
    if _rhs_has_hash_metavar(rhs):
        return True
    n = len(rhs)
    for k in range(n - 1):
        if is_metavar(rhs, k) and rhs[k + 1][0] == "ID":
            nxt = k + 3 if (k + 2 < n and rhs[k + 2][1] == "!") else k + 2
            if nxt < n and (rhs[nxt][1] == "[" or is_metavar(rhs, nxt)):
                return True
        if rhs[k][0] == "ID" and k + 2 < n and rhs[k + 1][1] == "!" and rhs[k + 2][1] in PAIRS:
            end = skip_pair(rhs, k + 2)
            if any(is_metavar(rhs, t) for t in range(k + 3, end - 1)):
                return True
    return False


def _tok_has_standalone_hash(toks: list[Tok], start: int, end: int) -> bool:
    for k in range(start, end):
        if toks[k][1] == "#" and not (k + 1 < end and toks[k + 1][1] == "[") and not (k + 2 < end and toks[k + 1][1] == "!" and toks[k + 2][1] == "["):
            return True
    return False


def has_hash_test_bracket(args: list[Tok], aliases: set[str] | None = None) -> bool:
    """Return True iff macro call `args` has both a standalone `#` and a `[...]` matching a test/dynamic attr."""
    if not _tok_has_standalone_hash(args, 0, len(args)):
        return False
    al = aliases or set()
    for k, tok in enumerate(args):
        if tok[1] == "[":
            b_in = args[k + 1 : skip_pair(args, k) - 1]
            if classify_attr(b_in)[2] or is_test_audit_cfg(b_in) or is_alias_test_attr(b_in, al) or is_dynamic_attr(b_in):
                return True
    return False


def find_forbidden_attrs(masked: str, check_lint: bool = True, check_ignore: bool = True) -> list[tuple[int, str, str]]:
    """Return `(1-based line, kind: 'lint'|'ignore', snippet)` for forbidden outer `#[]` / inner `#![]` & spliced attrs."""
    toks = tokenize_rust(masked)
    defs = iter_macro_rules_defs(toks)
    lhs_ranges = [r for _, _, lr, _ in defs for r in lr]
    local_macros = {name for name, *_ in defs if name}
    splice_macros = _expand_alias_closure(
        {name for name, _, _, rhss in defs if name and any(_rhs_can_splice_hash(r) for r in rhss)},
        _collect_use_alias_edges(toks),
    )
    both_kinds = (["lint"] if check_lint else []) + (["ignore"] if check_ignore else [])
    hits: list[tuple[int, str, str]] = []
    seen: set[tuple[int, str]] = set()

    def in_lhs(idx: int) -> bool:
        return any(s <= idx < e for s, e in lhs_ranges)

    def add_hit(off: int, kinds: list[str], snip: str) -> None:
        line = masked.count("\n", 0, off) + 1
        for kind in dict.fromkeys(kinds):
            if (line, kind) not in seen:
                seen.add((line, kind))
                hits.append((line, kind, snip))

    for _, _, _, rhss in defs:
        for rhs in rhss:
            m = len(rhs)
            for k in range(m - 2):
                if is_metavar(rhs, k) and rhs[k + 1][0] == "ID":
                    b_idx = k + 3 if (k + 3 < m and rhs[k + 2][1] == "!" and rhs[k + 3][1] == "[") else (k + 2 if rhs[k + 2][1] == "[" else -1)
                    if b_idx != -1:
                        kinds = _audit_attr_inner(rhs[b_idx + 1 : skip_pair(rhs, b_idx) - 1], check_lint, check_ignore, allow_dyn=False)
                        if kinds:
                            add_hit(rhs[k][2], kinds, "$var [...] (macro attr splice)")

    i, n = 0, len(toks)
    while i < n:
        if toks[i][1] == "#":
            b_idx = i + 2 if (i + 2 < n and toks[i + 1][1] == "!" and toks[i + 2][1] == "[") else (i + 1 if (i + 1 < n and toks[i + 1][1] == "[") else -1)
            if b_idx != -1:
                end = skip_pair(toks, b_idx)
                kinds = _audit_attr_inner(toks[b_idx + 1 : end - 1], check_lint, check_ignore)
                if kinds:
                    add_hit(toks[i][2], kinds, " ".join(masked[toks[i][2] : toks[end - 1][3]].split()))
                i = end
                continue
            if not in_lhs(i) and (
                (i + 1 < n and is_metavar(toks, i + 1)) or (i + 2 < n and toks[i + 1][1] == "!" and is_metavar(toks, i + 2))
            ):
                add_hit(toks[i][2], both_kinds, "# $var (macro attr splice)")
        elif not in_lhs(i) and toks[i][0] == "ID" and toks[i][1] != "macro_rules" and i + 2 < n and toks[i + 1][1] == "!" and toks[i + 2][1] in PAIRS:
            end = skip_pair(toks, i + 2)
            if _tok_has_standalone_hash(toks, i + 3, end - 1):
                mac = norm_ident(toks[i][1])
                args = toks[i + 3 : end - 1]
                for k, tok in enumerate(args):
                    if tok[1] == "[":
                        kinds = _audit_attr_inner(args[k + 1 : skip_pair(args, k) - 1], check_lint, check_ignore)
                        if kinds:
                            add_hit(toks[i][2], kinds, f"{mac}!(# [...] macro attr splice)")
                if mac in splice_macros:
                    add_hit(toks[i][2], both_kinds, f"{mac}!(# macro attr splice)")
                elif mac not in local_macros:
                    seps = (",", ")", "]", "}", ";", "=>", ":")
                    for k in range(len(args)):
                        if args[k][1] == "#" and not (k + 1 < len(args) and args[k + 1][1] == "[") and not (k + 2 < len(args) and args[k + 1][1] == "!" and args[k + 2][1] == "["):
                            bare = (k + 1 < len(args) and args[k + 1][1] in seps) or (k + 2 < len(args) and args[k + 1][1] == "!" and args[k + 2][1] in seps)
                            head = k + 1 < len(args) and args[k + 1][0] == "ID" and norm_ident(args[k + 1][1]) in ("allow", "expect", "ignore", "cfg_attr", "cfg", "test")
                            if bare or head:
                                add_hit(args[k][2], both_kinds, f"{mac}!(# standalone attr token)")
        i += 1
    return hits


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
        return any(is_alias_test_attr(x, aliases) for sub in parts[1:] if sub for x in expand_rep_subs(sub))
    return segs[-1] in aliases and (j == n or (attr_toks[j][1] == "(" and skip_pair(attr_toks, j) == n))


def collect_test_macro_names(toks: list[Tok], aliases: set[str] | None = None) -> set[str]:
    """Collect transitive local `macro_rules!` names (incl. `use as`, `# $b`, & `$m!` dispatchers) emitting tests."""
    al = aliases or set()
    edges = _collect_use_alias_edges(toks)
    raw_defs = [(m, b, rhss) for m, b, _, rhss in iter_macro_rules_defs(toks) if m]
    defs = [(m, b) for m, b, _ in raw_defs]
    names: set[str] = set()
    for mac, _, rhss in raw_defs:
        for rhs in rhss:
            if _rhs_has_hash_metavar(rhs):
                names.add(mac)
                break
            k, m_len = 0, len(rhs)
            while k < m_len:
                chain = scan_attr_chain(rhs, k) if rhs[k][1] == "#" else None
                if chain is not None:
                    if any(
                        classify_attr(a)[2] or is_test_audit_cfg(a) or is_alias_test_attr(a, al) or is_dynamic_attr(a)
                        for a in chain[0]
                    ):
                        names.add(mac)
                        break
                    k = chain[1]
                    continue
                if is_metavar(rhs, k) and k + 2 < m_len and rhs[k + 1][0] == "ID":
                    b_idx = k + 3 if (k + 3 < m_len and rhs[k + 2][1] == "!" and rhs[k + 3][1] == "[") else (k + 2 if rhs[k + 2][1] == "[" else -1)
                    if b_idx != -1:
                        b_in = rhs[b_idx + 1 : skip_pair(rhs, b_idx) - 1]
                        if classify_attr(b_in)[2] or is_test_audit_cfg(b_in) or is_alias_test_attr(b_in, al):
                            names.add(mac)
                            break
                k += 1
            if mac in names:
                break
    n = len(toks)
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
