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
    ("test", "core::prelude::v1::test", "std::prelude::v1::test", "tokio::test")
)
PUB_USE_BLOCK_RE = re.compile(r"\bpub(?:\s*\([^)]*\))?\s+use\b[^;]*;", re.DOTALL)
IDENT_RE = re.compile(r"(?<![A-Za-z0-9_#])(?:r#)?[A-Za-z_][A-Za-z0-9_]*\b")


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
        elif t == ">":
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


def _split_top_commas(toks: list[Tok]) -> list[list[Tok]]:
    parts, cur, i, n = [], [], 0, len(toks)
    while i < n:
        if toks[i][1] in PAIRS:
            end = skip_pair(toks, i)
            cur.extend(toks[i:end])
            i = end
        elif toks[i][1] == ",":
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
        name, has_path = toks[pos][1], False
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
            return test_val if name == "test" else (_CFG_T if name == "true" else (_CFG_F if name == "false" else _CFG_U))
        return _CFG_U

    val = pred()
    return val if (val is not None and pos == n) else None


def classify_attr(inner: list[Tok]) -> tuple[bool, bool, bool]:
    """Return `(is_strict_cfg_test, is_uncond_test_attr, is_possible_test_attr)` for tokens inside `#[...]`."""
    if not inner or inner[0][0] != "ID":
        return False, False, False
    n = len(inner)
    if inner[0][1] == "cfg" and n >= 3 and inner[1][1] == "(" and skip_pair(inner, 1) == n:
        p = inner[2 : n - 1]
        return (_eval_cfg_toks(p, _CFG_F) == _CFG_F and _eval_cfg_toks(p, _CFG_T) in (_CFG_T, _CFG_U)), False, False
    if inner[0][1] == "cfg_attr" and n >= 3 and inner[1][1] == "(" and skip_pair(inner, 1) == n:
        segs = _split_top_commas(inner[2 : n - 1])
        if len(segs) < 2 or not segs[0]:
            return False, False, False
        pv, tv = _eval_cfg_toks(segs[0], _CFG_F), _eval_cfg_toks(segs[0], _CFG_T)
        if pv is None or tv is None:
            return False, False, False
        subs = [classify_attr(s) for s in segs[1:] if s]
        strict_cfg = pv == _CFG_T and any(c for c, _, _ in subs)
        uncond_tst = pv == _CFG_T and tv != _CFG_F and any(u for _, u, _ in subs)
        poss_tst = tv != _CFG_F and any(p for _, _, p in subs)
        return strict_cfg, uncond_tst, poss_tst
    j, segs_id = 0, []
    while j < n and inner[j][0] == "ID":
        segs_id.append(inner[j][1])
        j += 1
        if j < n and inner[j][1] == "::":
            j += 1
        else:
            break
    if segs_id and segs_id[-1] == "test":
        if j == n or (inner[j][1] == "(" and skip_pair(inner, j) == n):
            path_str = "::".join(segs_id)
            return False, (path_str in _STRICT_TEST_PATHS), True
    return False, False, False


def is_cfg_test_attr(attr_text: str) -> bool:
    """Return True iff `#[cfg(...)]` or unconditional `#[cfg_attr(..., cfg(...))]` is strictly test-only."""
    return classify_attr(tokenize_rust(attr_text))[0]
