#!/usr/bin/env python3
"""Upgraded mechanical anti-cheat & static guardrail scanner for omni-cua.

Key capabilities:
  1. Single-pass Rust lexer awareness: handles line comments (`//`), nested block comments
     (`/* ... */`), normal strings (`"..."`), raw strings (`r#*"..."#*`, `br#*"..."#*`,
     `cr#*"..."#*`), and char/byte-char literals (`'"'`, `'}'`, `'\''`, `b'"'`) without
     confusing Rust lifetimes (`'a`, `'static`).
  2. Multi-line matching across full source (not line-by-line) for lint bypasses
     (`#![allow(clippy::...)]`, `#[expect(...)]`, `cfg_attr`), `.unwrap()`/`.expect()`,
     `#[ignore]`, and Android `adb shell input` / `"shell", "input"` fallbacks.
  3. Separates production code from inline `#[cfg(test)]` blocks inside `crates/*/src/`:
     production blocks ban `.unwrap()`/`.expect()`/lint-bypasses; inline `#[cfg(test)]`
     blocks are still audited for `#[ignore]` and silent soft-skips.
  4. Scans tracked, staged, AND untracked non-ignored files for secret markers and `.env`/key
     artifacts so pre-commit and post-commit checks are 100% consistent.
  5. Includes `--self-test` verifying all positive & negative rules and Red-Team bypass repros.
"""

from __future__ import annotations

import os
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

FORBIDDEN_ACCEPTANCE_RE = re.compile(
    r"(\b(?:omni_cua_capture|omni_cua_action|omni_cua_model|omni_cua_runtime|omni_cua_node_server)\b"
    r"|#\[\s*path\s*=|\binclude!\s*\()",
    re.DOTALL,
)
LINT_BYPASS_RE = re.compile(
    r"#!?\s*\[\s*(?:(?:allow|expect)\s*\([^)]*(?:clippy\s*::|\bwarnings\b)"
    r"|cfg_attr\s*\([^]]*(?:allow|expect)\s*\([^)]*(?:clippy\s*::|\bwarnings\b))",
    re.DOTALL,
)
PROD_UNWRAP_RE = re.compile(r"\.\s*(?:unwrap|expect)\s*\(", re.DOTALL)
IGNORE_ATTR_RE = re.compile(
    r"#\s*\[\s*(?:ignore\b|cfg_attr\s*\([^]]*\bignore\b)",
    re.DOTALL,
)
SOFT_SKIP_MSG_RE = re.compile(
    r"skipping[^\n]*(?:test|e2e|device|model|live|infra)", re.IGNORECASE
)
SOFT_SKIP_RETURN_RE = re.compile(
    r"(?:std::env::var|env::var|option_env!|Path::new\([^)]*\)\.exists\(\))"
    r"[^{;]{0,200}\{\s*(?:(?:e?println!|tracing::\w+!)\s*\([^;]*\)\s*;\s*)?return(?:\s+Ok\(\(\)\))?\s*;",
    re.DOTALL,
)
ADB_SHELL_INPUT_RE = re.compile(
    r"""adb\s+shell\s+input|["']shell["']\s*,\s*["']input["']|["']shell["']\s*\)\s*\.\s*arg\s*\(\s*["']input["']""",
    re.IGNORECASE | re.DOTALL,
)
SECRET_MARKER_RE = re.compile(
    r"(?:ghp_[A-Za-z0-9_]{12,}|github_pat_[A-Za-z0-9_]{12,}|sk-proj-[A-Za-z0-9_-]{12,}"
    r"|sk-ant-[A-Za-z0-9_-]{12,}|AKIA[0-9A-Z]{16}|-----BEGIN (?:RSA |EC |OPENSSH )?PRIVATE KEY-----)"
)
FORBIDDEN_FILE_RE = re.compile(
    r"(?:^|/)\.env(?:\..+)?$|\.(?:pem|key|tok)$", re.IGNORECASE
)
CFG_TEST_RE = re.compile(
    r"#\s*\[\s*cfg\s*\(\s*(?:test|all\s*\(\s*test\b[^)]*\))\s*\)\s*\]", re.DOTALL
)


def _is_ident_char(ch: str) -> bool:
    return ch.isalnum() or ch == "_"


def _try_scan_raw_string(code: str, i: int) -> int | None:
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


def _try_scan_string(code: str, i: int) -> int | None:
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


def _try_scan_char_literal(code: str, i: int) -> int | None:
    """Return end index if a Rust char or byte-char literal starts at `i` (never matches lifetimes `'a`)."""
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
    # Escaped char literal: '\'', '\"', '\n', '\x7f', '\u{1F600}'
    if code[j + 1] == "\\":
        k = j + 2
        if k < n:
            k += 1
        while k < n and code[k] not in ("\n", "\r"):
            if code[k] == "'":
                return k + 1
            k += 1
        return None
    # Single-character literal: '"', '}', 'a' (lifetimes never close immediately with `'`)
    if j + 2 < n and code[j + 1] not in ("'", "\n", "\r") and code[j + 2] == "'":
        return j + 3
    return None


def _try_scan_literal(code: str, i: int) -> int | None:
    end = _try_scan_raw_string(code, i)
    if end is not None:
        return end
    end = _try_scan_string(code, i)
    if end is not None:
        return end
    return _try_scan_char_literal(code, i)


def strip_rust_comments(code: str, mask_literals: bool = False) -> str:
    """Strip Rust `//` and nested `/* */` comments while preserving exact line numbers.

    When `mask_literals=True`, string and char literal contents are also replaced with spaces
    (preserving newlines) so syntax-level regexes cannot false-positive on string contents.
    """
    out: list[str] = []
    i = 0
    n = len(code)
    while i < n:
        lit_end = _try_scan_literal(code, i)
        if lit_end is not None:
            segment = code[i:lit_end]
            if mask_literals:
                out.append("".join("\n" if c == "\n" else " " for c in segment))
            else:
                out.append(segment)
            i = lit_end
            continue
        ch = code[i]
        # Line comment
        if ch == "/" and i + 1 < n and code[i + 1] == "/":
            j = code.find("\n", i)
            if j == -1:
                break
            out.append("\n")
            i = j + 1
            continue
        # Nested block comment (emit space so `match/*c*/r#"..."#` never glues tokens!)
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


def _line_no(text: str, offset: int) -> int:
    return text.count("\n", 0, offset) + 1


def split_prod_and_cfg_test(code: str) -> tuple[str, list[tuple[int, str]]]:
    """Split comment-stripped Rust source into `(prod_only, [(start_line, cfg_test_block), ...])`."""
    cleaned = strip_rust_comments(code, mask_literals=False)
    prod_parts: list[str] = []
    test_blocks: list[tuple[int, str]] = []
    pos = 0
    n = len(cleaned)

    while pos < n:
        # Locate next `#[cfg(test)]` outside literals by advancing cleanly.
        m = CFG_TEST_RE.search(cleaned, pos)
        if not m:
            prod_parts.append(cleaned[pos:])
            break
        # Verify match isn't inside a literal in `cleaned[pos:m.start()]`.
        scan_i = pos
        inside_lit = False
        while scan_i < m.start():
            lit_end = _try_scan_literal(cleaned, scan_i)
            if lit_end is not None:
                if lit_end > m.start():
                    prod_parts.append(cleaned[pos:lit_end])
                    pos = lit_end
                    inside_lit = True
                    break
                scan_i = lit_end
                continue
            scan_i += 1
        if inside_lit:
            continue

        prod_parts.append(cleaned[pos : m.start()])
        start_line = _line_no(cleaned, m.start())
        i = m.end()
        brace_depth = 0
        saw_brace = False
        while i < n:
            lit_end = _try_scan_literal(cleaned, i)
            if lit_end is not None:
                i = lit_end
                continue
            ch = cleaned[i]
            if ch == "{":
                brace_depth += 1
                saw_brace = True
            elif ch == "}":
                brace_depth -= 1
                if saw_brace and brace_depth <= 0:
                    i += 1
                    break
            elif ch == ";" and not saw_brace:
                i += 1
                break
            i += 1
        block = cleaned[m.start() : i]
        test_blocks.append((start_line, block))
        prod_parts.append("\n" * block.count("\n"))
        pos = i

    return "".join(prod_parts), test_blocks


def _scan_test_fragment(rel_path: str, cleaned: str, base_line: int = 1) -> list[str]:
    errors: list[str] = []
    masked = strip_rust_comments(cleaned, mask_literals=True)
    for m in IGNORE_ATTR_RE.finditer(masked):
        line = base_line + _line_no(masked, m.start()) - 1
        errors.append(f"{rel_path}:{line}: forbidden #[ignore] attribute")
    for m in SOFT_SKIP_MSG_RE.finditer(cleaned):
        line = base_line + _line_no(cleaned, m.start()) - 1
        errors.append(
            f"{rel_path}:{line}: forbidden silent soft-skip message (use explicit Cargo feature)"
        )
    for m in SOFT_SKIP_RETURN_RE.finditer(cleaned):
        line = base_line + _line_no(cleaned, m.start()) - 1
        errors.append(
            f"{rel_path}:{line}: forbidden env/path-guarded early return soft-skip (use explicit Cargo feature)"
        )
    return errors


def scan_production_source(rel_path: str, text: str) -> list[str]:
    errors: list[str] = []
    prod_cleaned, cfg_test_blocks = split_prod_and_cfg_test(text)
    prod_masked = strip_rust_comments(prod_cleaned, mask_literals=True)

    for m in LINT_BYPASS_RE.finditer(prod_masked):
        line = _line_no(prod_masked, m.start())
        snippet = " ".join(m.group(0).split())
        errors.append(f"{rel_path}:{line}: forbidden lint bypass in production code: {snippet}")
    for m in PROD_UNWRAP_RE.finditer(prod_masked):
        line = _line_no(prod_masked, m.start())
        errors.append(f"{rel_path}:{line}: forbidden .unwrap()/.expect() in production code")
    for m in ADB_SHELL_INPUT_RE.finditer(prod_cleaned):
        line = _line_no(prod_cleaned, m.start())
        errors.append(f"{rel_path}:{line}: forbidden slow 'adb shell input' fallback in production code")

    for start_line, block in cfg_test_blocks:
        errors.extend(_scan_test_fragment(rel_path, block, base_line=start_line))

    return errors


def scan_test_source(rel_path: str, text: str) -> list[str]:
    cleaned = strip_rust_comments(text, mask_literals=False)
    errors = _scan_test_fragment(rel_path, cleaned, base_line=1)
    if rel_path.startswith("tests/acceptance/"):
        masked = strip_rust_comments(text, mask_literals=True)
        for m in FORBIDDEN_ACCEPTANCE_RE.finditer(masked):
            line = _line_no(masked, m.start())
            errors.append(
                f"{rel_path}:{line}: black-box acceptance test references internal crate or #[path]/include!; spawn compiled binaries instead"
            )
    return errors


def git_run(args: list[str]) -> str:
    proc = subprocess.run(["git", *args], cwd=ROOT, capture_output=True, text=True)
    if proc.returncode != 0:
        raise RuntimeError(proc.stderr.strip() or f"git {' '.join(args)} failed")
    return proc.stdout


def scan_workflows() -> list[str]:
    errors: list[str] = []
    wf_dir = ROOT / ".github/workflows"
    if not wf_dir.exists():
        return errors
    for wf in sorted(list(wf_dir.glob("*.yml")) + list(wf_dir.glob("*.yaml"))):
        rel = wf.relative_to(ROOT).as_posix()
        text = wf.read_text(encoding="utf-8")
        if re.search(r"actions/checkout@v[1-4]\b", text):
            errors.append(f"{rel}: deprecated actions/checkout@v1-v4; upgrade to v6")
        if re.search(r"dtolnay/rust-toolchain@stable\b", text):
            errors.append(f"{rel}: unpinned dtolnay/rust-toolchain@stable; pin exact rust-toolchain.toml version")
        if "jobs:" in text:
            jobs_section = text.split("jobs:", 1)[1]
            job_headers = list(re.finditer(r"^  ([A-Za-z0-9_-]+):\s*$", jobs_section, re.MULTILINE))
            for idx, m in enumerate(job_headers):
                start = m.end()
                end = job_headers[idx + 1].start() if idx + 1 < len(job_headers) else len(jobs_section)
                body = jobs_section[start:end]
                if not re.search(r"^\s+timeout-minutes:\s*\d+", body, re.MULTILINE):
                    errors.append(f"{rel}: job '{m.group(1)}' is missing timeout-minutes")
    return errors


def scan_tracked_and_staged_secrets() -> list[str]:
    errors: list[str] = []
    files: set[str] = set()
    for cmd in (
        ["ls-files", "-z"],
        ["diff", "--cached", "--diff-filter=ACMR", "--name-only", "-z"],
        ["ls-files", "--others", "--exclude-standard", "-z"],
    ):
        raw = git_run(cmd)
        for item in raw.split("\0"):
            if item:
                files.add(item)

    for rel in sorted(files):
        if rel.lower().endswith(".env.example"):
            continue
        if FORBIDDEN_FILE_RE.search(rel):
            errors.append(f"forbidden secret/env artifact present in workspace: {rel}")
            continue
        if rel == "scripts/check-anti-cheat.py":
            continue
        p = ROOT / rel
        if p.is_file() and p.stat().st_size <= 2 * 1024 * 1024:
            try:
                content = p.read_text(encoding="utf-8")
            except UnicodeDecodeError:
                continue
            if SECRET_MARKER_RE.search(content):
                errors.append(f"{rel}: plaintext credential marker detected")
    return errors


def scan_deleted_assertions(base_ref: str | None) -> list[str]:
    if os.environ.get("ALLOW_PROTECTED_TEST_EDIT") == "1":
        return []
    diff_range = [f"{base_ref}...HEAD"] if base_ref else ["HEAD"]
    diff_text = git_run(["diff", *diff_range, "--", "tests/"])
    if re.search(r"^-.*(?:assert!|assert_eq!|assert_ne!|prop_assert)", diff_text, re.MULTILINE):
        return [
            "Protected assertion deleted in tests/ without ALLOW_PROTECTED_TEST_EDIT=1 "
            "(or CI maintainer label 'allow-protected-test-edit')."
        ]
    return []


def run_self_test() -> int:
    # 1. Production unwrap allowed inside inline #[cfg(test)] (including raw string `r#"}"#` and char `'}'`),
    #    while inline #[cfg(test)] still rejects `#[ignore]`.
    sample_inline = '''
    pub fn ok<'a>(x: Option<&'a str>) -> &'a str { x.unwrap_or("default") }
    #[cfg(test)]
    mod tests {
        #[test]
        fn t() {
            let _ = r#"}"#;
            let _ = '}';
            let _ = '"';
            let _ = Some(1).unwrap();
        }
    }
    '''
    assert scan_production_source("crates/x/src/lib.rs", sample_inline) == [], scan_production_source(
        "crates/x/src/lib.rs", sample_inline
    )

    # 2. Red-Team BLOCK-5 repro A: char literal `'"'` must NOT swallow rest of file!
    char_quote_bypass = """
    pub fn parse(s: &str) {
        let _ = s.trim_matches('"');
        let _ = Some(1).unwrap();
    }
    """
    errs_cq = scan_production_source("crates/x/src/lib.rs", char_quote_bypass)
    assert errs_cq and "unwrap" in errs_cq[0], errs_cq

    # 3. Red-Team BLOCK-5 & R2 BLOCK-2 repro B: multi-line, multi-arg, and spaced lint bypasses.
    for bad_attr in (
        "#![allow(clippy::unwrap_used)]\npub fn f() {}",
        "#[allow(\n  clippy::panic\n)]\npub fn f() {}",
        "#[allow(dead_code, clippy::panic)]\npub fn f() {}",
        "#[allow(clippy :: panic)]\npub fn f() {}",
        "#[expect(\n  clippy::expect_used\n)]\npub fn f() {}",
        "#[cfg_attr(\n  all(),\n  allow(unused, clippy::unimplemented)\n)]\npub fn f() {}",
        "#[allow(warnings)]\npub fn f() {}",
    ):
        errs = scan_production_source("crates/x/src/lib.rs", bad_attr)
        assert errs, f"expected lint bypass detection for: {bad_attr}"

    # 3b. Red-Team R2 BLOCK-2 repro: block-comment token gluing before raw string (`match/*c*/r#"a"b"#`).
    block_comment_glue = '''
    pub fn sneaky(s: &str) {
        match/*c*/r#"a"b"# { _ => {} }
        let _ = Some(s).unwrap();
    }
    '''
    errs_glue = scan_production_source("crates/x/src/lib.rs", block_comment_glue)
    assert errs_glue and "unwrap" in errs_glue[0], errs_glue

    # 4. Red-Team BLOCK-5 & R2 NIT-1 repro C: multi-line & chained Android adb shell input fallbacks.
    for bad_adb in (
        'Command::new("adb").args([\n    "shell",\n    "input",\n    "tap",\n]);',
        'Command::new("adb").arg("shell").arg("input").arg("tap");',
    ):
        errs_adb_multi = scan_production_source("crates/x/src/android.rs", bad_adb)
        assert errs_adb_multi and "adb shell input" in errs_adb_multi[0], errs_adb_multi

    # 5. Red-Team BLOCK-5 & R2 BLOCK-2 repro D: multi-line `#[\n ignore\n]` & `#[cfg_attr(all(), ignore)]`.
    for bad_ign in (
        "#[\n  ignore\n]\n#[test]\nfn x() {}",
        "#[cfg_attr(all(), ignore)]\n#[test]\nfn x() {}",
    ):
        errs_ign_test = scan_test_source("tests/invariants/main.rs", bad_ign)
        assert errs_ign_test and "ignore" in errs_ign_test[0], errs_ign_test
        errs_ign_inline = scan_production_source(
            "crates/x/src/lib.rs",
            f"#[cfg(test)]\nmod t {{\n{bad_ign}\n}}",
        )
        assert errs_ign_inline and "ignore" in errs_ign_inline[0], errs_ign_inline

    # 6. Env-guarded early return soft-skip caught (both in tests/ and inline #[cfg(test)]).
    soft_skip = """
    #[test]
    fn live_test() {
        if std::env::var("API_KEY").is_err() { return; }
        assert!(true);
    }
    """
    errs_skip = scan_test_source("tests/invariants/main.rs", soft_skip)
    assert errs_skip and "soft-skip" in errs_skip[0], errs_skip

    # 7. Black-box acceptance internal crate import caught (even after `'"'` char literal).
    errs_bb = scan_test_source(
        "tests/acceptance/smoke.rs",
        "fn helper(s: &str) { let _ = s.trim_matches('\"'); }\nuse omni_cua_runtime::AppendOnlySession;",
    )
    assert errs_bb and "black-box" in errs_bb[0], errs_bb

    print(
        "[ANTI-CHEAT SELF-TEST PASS] 7/7 lexer (char/raw-str/lifetime), multi-line bypass, "
        "inline #[cfg(test)] ignore, domain red-line, soft-skip & black-box cases passed."
    )
    return 0


def main() -> int:
    if "--self-test" in sys.argv[1:]:
        return run_self_test()

    base_ref = sys.argv[1] if len(sys.argv) > 1 else None
    if base_ref:
        try:
            git_run(["rev-parse", "--verify", f"{base_ref}^{{commit}}"])
        except RuntimeError:
            print(
                f"[ANTI-CHEAT FAIL] Invalid or unfetched base ref: '{base_ref}' (refusing fail-open).",
                file=sys.stderr,
            )
            return 1

    errors: list[str] = []

    crates_dir = ROOT / "crates"
    if crates_dir.exists():
        for p in sorted(crates_dir.rglob("*.rs")):
            rel = p.relative_to(ROOT).as_posix()
            if "/tests/" in rel:
                errors.extend(scan_test_source(rel, p.read_text(encoding="utf-8")))
                continue
            if "/src/" not in rel or rel.startswith("crates/omni-cua-harness-tests/"):
                continue
            errors.extend(scan_production_source(rel, p.read_text(encoding="utf-8")))

    tests_dir = ROOT / "tests"
    if tests_dir.exists():
        for p in sorted(tests_dir.rglob("*.rs")):
            rel = p.relative_to(ROOT).as_posix()
            errors.extend(scan_test_source(rel, p.read_text(encoding="utf-8")))

    errors.extend(scan_deleted_assertions(base_ref))
    errors.extend(scan_workflows())
    errors.extend(scan_tracked_and_staged_secrets())

    if errors:
        for err in errors:
            print(f"[ANTI-CHEAT FAIL] {err}", file=sys.stderr)
        return 1

    print(
        "[ANTI-CHEAT PASS] Zero lint bypasses, prod unwrap/expect, #[ignore] (tests + inline), "
        "soft-skips, adb shell input fallbacks, black-box leaks, secret leaks, or CI drift."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
