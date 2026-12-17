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


_STD_NON_ATTR_MACROS = frozenset(
    (
        "assert", "assert_eq", "assert_ne", "cfg", "column", "concat", "dbg", "debug_assert",
        "debug_assert_eq", "debug_assert_ne", "env", "eprint", "eprintln", "file", "format",
        "format_args", "include_bytes", "include_str", "line", "matches", "module_path",
        "option_env", "panic", "print", "println", "stringify", "todo", "unimplemented",
        "unreachable", "vec", "write", "writeln",
    )
)


def _args_have_forbidden_lint(args: list[Tok]) -> bool:
    for k, tok in enumerate(args):
        if is_metavar(args, k) and k + 1 < len(args) and args[k + 1][0] == "ID":
            if k >= 2 and args[k - 1][1] == "=" and norm_ident(args[k - 2][1]) == "reason":
                continue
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
    if check_ignore and segs_id[-1] == "ignore" and (len(segs_id) == 1 or segs_id[0] in ("core", "std", "$crate")):
        return ["ignore"]
    if check_lint and segs_id[-1] in ("allow", "expect") and j < n and inner[j][1] == "(":
        if _args_have_forbidden_lint(inner[j + 1 : skip_pair(inner, j) - 1]):
            return ["lint"]
    return []


def _lhs_tt_names(toks: list[Tok], lhs_ranges: list[tuple[int, int]]) -> set[str]:
    out: set[str] = set()
    for s, e in lhs_ranges:
        for k in range(s, e - 3):
            if is_metavar(toks, k) and toks[k + 1][0] == "ID" and toks[k + 2][1] == ":" and toks[k + 3][1] == "tt":
                out.add(toks[k + 1][1])
    return out


def _lhs_has_tt_param(toks: list[Tok], lhs_ranges: list[tuple[int, int]]) -> bool:
    return bool(_lhs_tt_names(toks, lhs_ranges))


def _lhs_forwarded_meta_names(toks: list[Tok], lhs_ranges: list[tuple[int, int]]) -> set[str]:
    out: set[str] = set()
    for s, e in lhs_ranges:
        for k in range(s, e - 6):
            if (
                toks[k][1] == "#"
                and toks[k + 1][1] == "["
                and is_metavar(toks, k + 2)
                and toks[k + 3][0] == "ID"
                and toks[k + 4][1] == ":"
                and toks[k + 5][1] == "meta"
                and toks[k + 6][1] == "]"
            ):
                out.add(toks[k + 3][1])
    return out


def _is_forwarded_meta_attr(inner: list[Tok], forwarded: set[str]) -> bool:
    return bool(forwarded) and len(inner) == 2 and inner[0][1] == "$" and inner[1][1] in forwarded


def macro_lhs_and_forwarded_spans(
    toks: list[Tok],
) -> tuple[list[tuple[int, int]], list[tuple[int, int, set[str]]]]:
    """Return `(lhs_tok_idx_ranges, [(rhs_byte_start, rhs_byte_end, arm_forwarded_meta_names), ...])`."""
    defs = iter_macro_rules_defs(toks)
    lhs_ranges = [r for _, _, lr, _ in defs for r in lr]
    arm_fwd = []
    for _, _, lrs, rhss in defs:
        for lr, rhs in zip(lrs, rhss):
            if rhs:
                fwd = _lhs_forwarded_meta_names(toks, [lr])
                if fwd:
                    arm_fwd.append((rhs[0][2], rhs[-1][3], fwd))
    return lhs_ranges, arm_fwd


def is_forwarded_meta_at(inner: list[Tok], off: int, arm_fwd: list[tuple[int, int, set[str]]]) -> bool:
    if len(inner) != 2 or inner[0][1] != "$":
        return False
    return any(s <= off < e and inner[1][1] in fwd for s, e, fwd in arm_fwd)


def _preceded_by_metavar_or_rep(rhs: list[Tok], idx: int, tt_names: set[str] | None = None) -> bool:
    cur = idx
    while True:
        p = cur - 2 if (cur >= 2 and rhs[cur - 1][1] == "!") else cur - 1
        if p < 1:
            return False
        if rhs[p][0] == "ID" and is_metavar(rhs, p - 1):
            return tt_names is None or rhs[p][1] in tt_names
        if rhs[p][1] in ("*", "+", "?") and (rhs[p - 1][1] == ")" or (p >= 2 and rhs[p - 2][1] == ")")):
            close_p = p - 1 if rhs[p - 1][1] == ")" else p - 2
            depth, q = 1, close_p - 1
            while q >= 0 and depth > 0:
                depth += (rhs[q][1] == ")") - (rhs[q][1] == "(")
                q -= 1
            open_p = q + 1
            if tt_names is None or any(is_metavar(rhs, j) and j + 1 < close_p and rhs[j + 1][1] in tt_names for j in range(open_p, close_p)):
                return True
            if rhs[p][1] in ("*", "?") and open_p >= 1 and rhs[open_p - 1][1] == "$":
                cur = open_p - 1
                continue
        return False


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
    for k in range(n):
        if rhs[k][1] == "[" and _preceded_by_metavar_or_rep(rhs, k):
            return True
        if k + 1 < n and is_metavar(rhs, k) and rhs[k + 1][0] == "ID":
            nxt = k + 3 if (k + 2 < n and rhs[k + 2][1] == "!") else k + 2
            if nxt < n and is_metavar(rhs, nxt):
                return True
        if rhs[k][0] == "ID" and k + 2 < n and rhs[k + 1][1] == "!" and rhs[k + 2][1] in PAIRS:
            if norm_ident(rhs[k][1]) not in _STD_NON_ATTR_MACROS:
                end = skip_pair(rhs, k + 2)
                if any(is_metavar(rhs, t) for t in range(k + 3, end - 1)):
                    return True
    return False


def _is_safe_ext_hash(args: list[Tok], k: int) -> bool:
    n = len(args)
    if k + 1 >= n:
        return False
    nxt = args[k + 1]
    if nxt[0] == "ID":
        return norm_ident(nxt[1]) not in ("allow", "expect", "ignore", "cfg_attr", "cfg", "test")
    if nxt[1] == "(":
        end = skip_pair(args, k + 1)
        inner = args[k + 2 : end - 1]
        if any(t[0] == "ID" and norm_ident(t[1]) in ("allow", "expect", "ignore", "cfg_attr", "cfg", "test") for t in inner):
            return False
        return end < n and args[end][1] in ("*", "+", "?", ",")
    return nxt[1].isdigit()


def _tok_has_standalone_hash(toks: list[Tok], start: int, end: int) -> bool:
    for k in range(start, end):
        if toks[k][1] == "#" and not (k + 1 < end and toks[k + 1][1] == "[") and not (k + 2 < end and toks[k + 1][1] == "!" and toks[k + 2][1] == "["):
            return True
    return False


def _args_have_suspicious_attr_tokens(args: list[Tok], check_lint: bool, check_ignore: bool) -> list[str]:
    hits: list[str] = []
    n = len(args)
    for k, tok in enumerate(args):
        if tok[0] != "ID":
            continue
        nm = norm_ident(tok[1])
        if check_ignore and nm == "ignore" and not (k > 0 and args[k - 1][1] in ("let", "mut", "ref", ".", ":")):
            hits.append("ignore")
        if check_lint and nm in ("allow", "expect") and k + 1 < n and args[k + 1][1] == "(":
            if _args_have_forbidden_lint(args[k + 2 : skip_pair(args, k + 1) - 1]):
                hits.append("lint")
    return hits


def _collect_use_imported_names(toks: list[Tok]) -> tuple[set[str], bool]:
    imported: set[str] = set()
    has_glob, i, n = False, 0, len(toks)
    while i < n:
        if toks[i][1] == "use":
            if i + 1 < n and toks[i + 1][1] == "<":
                i += 1
                continue
            end = i + 1
            while end < n and toks[end][1] != ";":
                end = skip_pair(toks, end) if toks[end][1] in PAIRS else end + 1
            for k in range(i + 1, min(end, n)):
                if toks[k][1] == "*":
                    has_glob = True
                elif toks[k][0] == "ID" and toks[k][1] not in RUST_STRICT_KWS:
                    if k + 1 >= min(end, n) or toks[k + 1][1] in (",", "}", ";"):
                        imported.add(norm_ident(toks[k][1]))
            i = end + 1
            continue
        i += 1
    return imported, has_glob


def has_test_attr_in_args(args: list[Tok], aliases: set[str] | None = None) -> bool:
    """Return True iff macro call `args` directly passes a test/cfg(test)/alias attribute (e.g. `m!(#[test], ...)`)."""
    al = aliases or set()
    k, n = 0, len(args)
    while k < n:
        chain = scan_attr_chain(args, k) if args[k][1] == "#" else None
        if chain is not None:
            if any(classify_attr(a)[2] or is_test_audit_cfg(a) or is_alias_test_attr(a, al) or is_dynamic_attr(a) for a in chain[0]):
                return True
            k = chain[1]
            continue
        k += 1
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
    lhs_ranges, arm_fwd = macro_lhs_and_forwarded_spans(toks)
    imported_names, has_glob_use = _collect_use_imported_names(toks)
    local_macros = set() if has_glob_use else ({name for name, *_ in defs if name} - imported_names)
    splice_macros = _expand_alias_closure(
        {
            name
            for name, _, lr, rhss in defs
            if name and _lhs_has_tt_param(toks, lr) and any(_rhs_can_splice_hash(r) for r in rhss)
        },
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

    for _, _, lrs, rhss in defs:
        for lr, rhs in zip(lrs, rhss):
            tt_names = _lhs_tt_names(toks, [lr])
            for k, tok in enumerate(rhs):
                if tok[1] == "[" and _preceded_by_metavar_or_rep(rhs, k):
                    is_tt_splice = bool(tt_names) and _preceded_by_metavar_or_rep(rhs, k, tt_names)
                    kinds = _audit_attr_inner(rhs[k + 1 : skip_pair(rhs, k) - 1], check_lint, check_ignore, allow_dyn=is_tt_splice)
                    if kinds:
                        add_hit(tok[2], kinds, "$var [...] (macro attr splice)")

    i, n = 0, len(toks)
    while i < n:
        if toks[i][1] == "#":
            b_idx = i + 2 if (i + 2 < n and toks[i + 1][1] == "!" and toks[i + 2][1] == "[") else (i + 1 if (i + 1 < n and toks[i + 1][1] == "[") else -1)
            if b_idx != -1:
                end = skip_pair(toks, b_idx)
                inner = toks[b_idx + 1 : end - 1]
                if not in_lhs(i) and not is_forwarded_meta_at(inner, toks[i][2], arm_fwd):
                    kinds = _audit_attr_inner(inner, check_lint, check_ignore)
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
                is_qualified = i > 0 and toks[i - 1][1] == "::"
                args = toks[i + 3 : end - 1]
                for k, tok in enumerate(args):
                    if tok[1] == "[":
                        kinds = _audit_attr_inner(args[k + 1 : skip_pair(args, k) - 1], check_lint, check_ignore)
                        if kinds:
                            add_hit(toks[i][2], kinds, f"{mac}!(# [...] macro attr splice)")
                if mac in splice_macros:
                    add_hit(toks[i][2], both_kinds, f"{mac}!(# macro attr splice)")
                elif is_qualified or mac not in local_macros:
                    susp = _args_have_suspicious_attr_tokens(args, check_lint, check_ignore)
                    if susp:
                        add_hit(toks[i][2], susp, f"{mac}!(# attr token splice)")
                    for k in range(len(args)):
                        if args[k][1] == "#" and not (k + 1 < len(args) and args[k + 1][1] == "[") and not (k + 2 < len(args) and args[k + 1][1] == "!" and args[k + 2][1] == "["):
                            if not _is_safe_ext_hash(args, k):
                                add_hit(args[k][2], both_kinds, f"{mac}!(# standalone attr token)")
        i += 1
    return hits


def _collect_use_alias_edges(toks: list[Tok]) -> list[tuple[str, str]]:
    edges: list[tuple[str, str]] = []
    i, n = 0, len(toks)
    while i < n:
        if toks[i][1] == "use":
            if i + 1 < n and toks[i + 1][1] == "<":
                i += 1
                continue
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
    return segs[-1] in aliases and (j == n or (attr_toks[j][1] in PAIRS and skip_pair(attr_toks, j) == n))


def collect_test_macro_names(toks: list[Tok], aliases: set[str] | None = None) -> set[str]:
    """Collect transitive local `macro_rules!` names (incl. `use as`, `# $b`, & meta-makers) emitting tests."""
    al = aliases or set()
    edges = _collect_use_alias_edges(toks)
    all_defs = iter_macro_rules_defs(toks)
    raw_defs = [(m, b, lrs, rhss) for m, b, lrs, rhss in all_defs if m]
    defs = [(m, b) for m, b, _, _ in raw_defs]
    names: set[str] = set()
    for mac, _, lrs, rhss in raw_defs:
        for lr, rhs in zip(lrs, rhss):
            arm_fwd = _lhs_forwarded_meta_names(toks, [lr])
            if _rhs_has_hash_metavar(rhs):
                names.add(mac)
                break
            k, m_len = 0, len(rhs)
            while k < m_len:
                chain = scan_attr_chain(rhs, k) if rhs[k][1] == "#" else None
                if chain is not None:
                    if any(
                        not _is_forwarded_meta_attr(a, arm_fwd)
                        and (classify_attr(a)[2] or is_test_audit_cfg(a) or is_alias_test_attr(a, al) or is_dynamic_attr(a))
                        for a in chain[0]
                    ):
                        names.add(mac)
                        break
                    k = chain[1]
                    continue
                if rhs[k][1] == "[" and _preceded_by_metavar_or_rep(rhs, k):
                    b_in = rhs[k + 1 : skip_pair(rhs, k) - 1]
                    if classify_attr(b_in)[2] or is_test_audit_cfg(b_in) or is_alias_test_attr(b_in, al):
                        names.add(mac)
                        break
                k += 1
            if mac in names:
                break
    n = len(toks)
    meta_makers = _expand_alias_closure(
        {
            mac
            for mac, body in defs
            if any(
                body[k][1] == "macro_rules" and k + 2 < len(body) and body[k + 1][1] == "!" and body[k + 2][1] == "$"
                for k in range(len(body))
            )
        },
        edges,
    )
    changed = True
    while changed:
        changed = False
        expanded = _expand_alias_closure(names, edges)
        if len(expanded) > len(names):
            names, changed = expanded, True
        for k in range(max(0, n - 2)):
            if (
                toks[k][0] == "ID"
                and norm_ident(toks[k][1]) in meta_makers
                and toks[k + 1][1] == "!"
                and toks[k + 2][1] in PAIRS
            ):
                end = skip_pair(toks, k + 2)
                arg_toks = toks[k + 3 : end - 1]
                if norm_ident(toks[k][1]) in names or any(a[0] == "ID" and norm_ident(a[1]) in names for a in arg_toks):
                    for arg in arg_toks:
                        if arg[0] == "ID" and arg[1] not in RUST_STRICT_KWS:
                            cand = norm_ident(arg[1])
                            if cand not in names:
                                names.add(cand)
                                changed = True
        for mac, body in defs:
            if mac in names or not names:
                continue
            if any(t[0] == "ID" and norm_ident(t[1]) in names for t in body):
                names.add(mac)
                changed = True
    return names
