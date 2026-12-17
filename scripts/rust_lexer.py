"""Shared Rust lexical scanner, tokenizer, and 3-valued `cfg`/`cfg_attr` classifier.

Reused by `scripts/rust_syntax.py`, `scripts/check-anti-cheat.py`, and `scripts/check-anti-bloat.py`
as the single source of truth for Rust comment/literal stripping, tokenizing (preserving `r#ident`),
and Kleene 3-valued attribute predicate evaluation.
"""

from __future__ import annotations

import re
import sys

sys.dont_write_bytecode = True

Tok = tuple[str, str, int, int]  # (kind: ID|STR|P, text, start_off, end_off)
_CFG_F, _CFG_U, _CFG_T = 0, 1, 2
_TWO_CHAR_OPS = frozenset(("::", "->", "=>", "<=", ">=", "==", "!=", "..", "&&", "||"))
PAIRS = {"(": ")", "[": "]", "{": "}"}
_STRICT_TEST_PATHS = frozenset(
    ("test", "tokio::test")
    + tuple(
        f"{root}::prelude::{ed}::test"
        for root in ("core", "std")
        for ed in ("v1", "rust_2015", "rust_2018", "rust_2021", "rust_2024")
    )
)
_CFG_PATHS = frozenset(("cfg", "core::prelude::v1::cfg", "std::prelude::v1::cfg"))
_CFG_ATTR_PATHS = frozenset(("cfg_attr", "core::prelude::v1::cfg_attr", "std::prelude::v1::cfg_attr"))
PUB_USE_BLOCK_RE = re.compile(r"\bpub(?:\s*\([^)]*\))?\s+use\b[^;]*;", re.DOTALL)
IDENT_RE = re.compile(r"(?<![A-Za-z0-9_#])(?:r#)?[A-Za-z_][A-Za-z0-9_]*\b")


RUST_STRICT_KWS = frozenset(
    (
        "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
        "extern", "false", "fn", "for", "gen", "if", "impl", "in", "let", "loop", "match", "mod",
        "move", "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait",
        "true", "type", "unsafe", "use", "where", "while",
    )
)


def norm_ident(text: str) -> str:
    """Normalize `r#ident` to `ident` iff `ident` is not a Rust strict keyword (preserves `r#match`/`r#true`)."""
    if text.startswith("r#"):
        bare = text[2:]
        return text if bare in RUST_STRICT_KWS else bare
    return text


_norm_id = norm_ident


def _is_id(ch: str) -> bool:
    return ch.isalnum() or ch == "_"


def try_scan_raw_string(code: str, i: int) -> int | None:
    """Return end index if a Rust raw string (`r#*"..."#*`, `br#*"..."#*`, `cr#*"..."#*`) starts at `i`."""
    n = len(code)
    if i > 0 and _is_id(code[i - 1]):
        return None
    if code[i] in ("b", "c") and i + 1 < n and code[i + 1] == "r":
        j = i + 2
    elif code[i] == "r":
        j = i + 1
    else:
        return None
    h0 = j
    while j < n and code[j] == "#":
        j += 1
    if j < n and code[j] == '"':
        closing = '"' + "#" * (j - h0)
        end = code.find(closing, j + 1)
        return n if end == -1 else end + len(closing)
    return None


def try_scan_string(code: str, i: int) -> int | None:
    """Return end index if a Rust quoted string (`"..."`, `b"..."`, `c"..."`) starts at `i`."""
    n, j = len(code), i
    if code[j] in ("b", "c"):
        if (i > 0 and _is_id(code[i - 1])) or j + 1 >= n or code[j + 1] != '"':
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
        if (i > 0 and _is_id(code[i - 1])) or j + 1 >= n or code[j + 1] != "'":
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
    return j + 3 if (j + 2 < n and code[j + 1] not in ("'", "\n", "\r") and code[j + 2] == "'") else None


def try_scan_literal(code: str, i: int) -> int | None:
    for fn in (try_scan_raw_string, try_scan_string, try_scan_char_literal):
        end = fn(code, i)
        if end is not None:
            return end
    return None


def strip_rust_comments(code: str, mask_literals: bool = False) -> str:
    """Strip Rust `//` and nested `/* */` comments preserving exact offsets and line numbers.

    INVARIANT: `mask_literals=False` and `mask_literals=True` return identical length & newline offsets.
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


def tokenize_rust(code: str) -> list[Tok]:
    """Tokenize comment-stripped Rust source (masked or unmasked) preserving `r#ident` and byte offsets."""
    toks: list[Tok] = []
    i, n = 0, len(code)
    while i < n:
        ch = code[i]
        if ch.isspace():
            i += 1
            continue
        lit_end = try_scan_literal(code, i)
        if lit_end is not None:
            toks.append(("STR", code[i:lit_end], i, lit_end))
            i = lit_end
        elif code[i : i + 2] == "r#" and i + 2 < n and (code[i + 2].isalpha() or code[i + 2] == "_"):
            j = i + 3
            while j < n and _is_id(code[j]):
                j += 1
            toks.append(("ID", code[i:j], i, j))
            i = j
        elif ch.isalpha() or ch == "_":
            j = i + 1
            while j < n and _is_id(code[j]):
                j += 1
            toks.append(("ID", code[i:j], i, j))
            i = j
        elif code[i : i + 2] in _TWO_CHAR_OPS:
            toks.append(("P", code[i : i + 2], i, i + 2))
            i += 2
        else:
            toks.append(("P", ch, i, i + 1))
            i += 1
    return toks


def skip_pair(toks: list[Tok], i: int) -> int:
    op = toks[i][1]
    cl = PAIRS[op]
    depth, i, n = 1, i + 1, len(toks)
    while i < n and depth > 0:
        t = toks[i][1]
        depth += (t == op) - (t == cl)
        i += 1
    return i


def skip_angles(toks: list[Tok], i: int) -> int:
    depth, i, n = 1, i + 1, len(toks)
    while i < n and depth > 0:
        t = toks[i][1]
        if t in PAIRS:
            i = skip_pair(toks, i)
        elif t == "<":
            depth, i = depth + 1, i + 1
        elif t in (">", ">="):
            depth, i = depth - 1, i + 1
        elif t == ";":
            break
        else:
            i += 1
    return i


def scan_attr_chain(toks: list[Tok], i: int) -> tuple[list[list[Tok]], int] | None:
    """Scan consecutive outer `# [ ... ]` attributes starting at `#` token index `i` (skips `#![...]`)."""
    n, attrs, cur = len(toks), [], i
    while cur + 1 < n and toks[cur][1] == "#" and toks[cur + 1][1] == "[":
        end = skip_pair(toks, cur + 1)
        attrs.append(toks[cur + 2 : end - 1])
        cur = end
    return (attrs, cur) if attrs else None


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


def _parse_attr_path(inner: list[Tok]) -> tuple[list[str], int]:
    j, n, segs = (1 if inner and inner[0][1] == "::" else 0), len(inner), []
    while j < n and inner[j][0] == "ID":
        segs.append(_norm_id(inner[j][1]))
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
    segs_id, j = _parse_attr_path(inner)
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


def is_test_audit_cfg(inner: list[Tok]) -> bool:
    """Return True when `cfg`/`cfg_attr` enables an item under `test` differently from prod (audit-only)."""
    eff_p, eff_t = _eval_cfg_effect(inner)
    return eff_p != eff_t and eff_t != _CFG_F


def classify_attr(inner: list[Tok]) -> tuple[bool, bool, bool]:
    """Return `(is_strict_cfg_test, is_uncond_test_attr, is_possible_test_attr)` for tokens inside `#[...]`."""
    segs_id, j = _parse_attr_path(inner)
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
        return False, (path_str in _STRICT_TEST_PATHS), True
    return False, False, False


def _audit_attr_inner(inner: list[Tok], check_lint: bool, check_ignore: bool) -> list[str]:
    segs_id, j = _parse_attr_path(inner)
    if not segs_id:
        return []
    n, path_str = len(inner), "::".join(segs_id)
    if path_str in _CFG_ATTR_PATHS and j + 2 <= n and inner[j][1] == "(" and skip_pair(inner, j) == n:
        hits: list[str] = []
        for sub in _split_top_commas(inner[j + 1 : n - 1])[1:]:
            if not sub:
                continue
            if sub[0][1] == "$":
                if check_lint:
                    hits.append("lint")
                if check_ignore:
                    hits.append("ignore")
            else:
                hits.extend(_audit_attr_inner(sub, check_lint, check_ignore))
        return hits
    if check_ignore and segs_id[-1] == "ignore":
        return ["ignore"]
    if check_lint and segs_id[-1] in ("allow", "expect") and j < n and inner[j][1] == "(":
        args = inner[j + 1 : skip_pair(inner, j) - 1]
        for k, tok in enumerate(args):
            if tok[1] == "$" and k + 1 < len(args) and args[k + 1][0] == "ID":
                return ["lint"]
            if tok[0] != "ID":
                continue
            name = norm_ident(tok[1])
            if name == "warnings" or (name == "clippy" and k + 1 < len(args) and args[k + 1][1] == "::"):
                return ["lint"]
    return []


def _audit_macro_args(args: list[Tok], check_lint: bool, check_ignore: bool, has_meta_attr: bool) -> list[str]:
    hits: list[str] = []
    for seg in _split_top_commas(args, (",", ";")):
        if seg:
            hits.extend(_audit_attr_inner(seg, check_lint, check_ignore))
    for k, tok in enumerate(args):
        if tok[0] != "ID":
            continue
        name = norm_ident(tok[1])
        if check_lint and name in ("allow", "expect", "cfg_attr") and k + 1 < len(args) and args[k + 1][1] == "(":
            hits.extend(_audit_attr_inner(args[k : skip_pair(args, k + 1)], True, False))
        elif check_ignore and has_meta_attr and name == "ignore":
            hits.append("ignore")
    return hits


def find_forbidden_attrs(masked: str, check_lint: bool = True, check_ignore: bool = True) -> list[tuple[int, str, str]]:
    """Return `(1-based line, kind: 'lint'|'ignore', snippet)` for forbidden outer `#[]` / inner `#![]` & macro attrs."""
    toks = tokenize_rust(masked)
    hits: list[tuple[int, str, str]] = []

    def record(start_idx: int, end_idx: int, kinds: list[str]) -> None:
        if not kinds:
            return
        line = masked.count("\n", 0, toks[start_idx][2]) + 1
        snip = " ".join(masked[toks[start_idx][2] : toks[end_idx - 1][3]].split())
        for kind in dict.fromkeys(kinds):
            hits.append((line, kind, snip))

    has_meta_attr, i, n = False, 0, len(toks)
    while i < n:
        if toks[i][1] == "#":
            b_idx = i + 2 if (i + 2 < n and toks[i + 1][1] == "!" and toks[i + 2][1] == "[") else (
                i + 1 if (i + 1 < n and toks[i + 1][1] == "[") else -1
            )
            if b_idx != -1:
                end = skip_pair(toks, b_idx)
                has_meta_attr = has_meta_attr or (b_idx + 1 < end - 1 and toks[b_idx + 1][1] == "$")
                record(i, end, _audit_attr_inner(toks[b_idx + 1 : end - 1], check_lint, check_ignore))
                i = end
                continue
        i += 1
    for i in range(max(0, n - 2)):
        if toks[i][0] == "ID" and toks[i][1] != "macro_rules" and toks[i + 1][1] == "!" and toks[i + 2][1] in PAIRS:
            end = skip_pair(toks, i + 2)
            record(i, end, _audit_macro_args(toks[i + 3 : end - 1], check_lint, check_ignore, has_meta_attr))
    return hits


def is_cfg_test_attr(attr_text: str) -> bool:
    """Return True iff `#[cfg(...)]` or unconditional `#[cfg_attr(..., cfg(...))]` is strictly test-only."""
    return classify_attr(tokenize_rust(attr_text))[0]
