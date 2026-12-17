#!/usr/bin/env python3
"""Upgraded mechanical anti-cheat & static guardrail scanner for omni-cua.

Reuses `scripts/rust_lexer.py` + `scripts/rust_syntax.py` (single source of truth for Rust lexing & cfg/test syntax) to enforce:
  1. Zero production lint bypasses (`#![allow]`, `#[expect]`, `cfg_attr`), `.unwrap()`/`.expect()`,
     or Android `adb shell input` / chained `.arg("shell").arg("input")` fallbacks.
  2. Zero `#[ignore]` / `#[cfg_attr(..., ignore)]` or env/path soft-skips across `tests/`,
     `crates/*/tests/`, AND inline `#[cfg(test)]` blocks inside `crates/*/src/`.
  3. True black-box isolation in `tests/acceptance/` (zero internal crate imports / `#[path]` / `include!`).
  4. Fail-closed protected assertion deletion guard (overridable only via `allow-protected-test-edit`
     or `deletion-wave` maintainer labels with Red-Team Coverage Equivalence Proof Card).
  5. Tracked, staged, AND untracked non-ignored secret/key scanning + CI workflow hygiene.
"""

from __future__ import annotations

import os
import re
import subprocess
import sys
from pathlib import Path

sys.dont_write_bytecode = True
_SCRIPTS_DIR = str(Path(__file__).resolve().parent)
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

from rust_lexer import find_forbidden_attrs, strip_rust_comments  # noqa: E402
from rust_syntax import split_prod_and_cfg_test  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent

FORBIDDEN_ACCEPTANCE_RE = re.compile(
    r"(\b(?:omni_cua_capture|omni_cua_action|omni_cua_model|omni_cua_runtime|omni_cua_node_server)\b"
    r"|#\s*\[\s*(?:r#)?path\s*=|\b(?:r#)?include!\s*\()",
    re.DOTALL,
)
PROD_UNWRAP_RE = re.compile(r"(?:\.|::)\s*(?:r#)?(?:unwrap|expect)\s*\(", re.DOTALL)
SOFT_SKIP_MSG_RE = re.compile(
    r"skipping[^\n]*(?:test|e2e|device|model|live|infra)", re.IGNORECASE
)
SOFT_SKIP_RETURN_RE = re.compile(
    r"(?:std::env::var|env::var|option_env!|Path::new\([^)]*\)\.exists\(\))"
    r"[^{;]{0,200}\{\s*(?:(?:e?println!|tracing::\w+!)\s*\([^;]*\)\s*;\s*)?return(?:\s+Ok\(\(\)\))?\s*;",
    re.DOTALL,
)
ADB_SHELL_INPUT_RE = re.compile(
    r"""adb\s+shell\s+input|["']shell["']\s*,\s*["']input["']|["']shell["']\s*\)\s*\.\s*(?:r#)?arg\s*\(\s*["']input["']""",
    re.IGNORECASE | re.DOTALL,
)
SECRET_MARKER_RE = re.compile(
    r"(?:ghp_[A-Za-z0-9_]{12,}|github_pat_[A-Za-z0-9_]{12,}|sk-proj-[A-Za-z0-9_-]{12,}"
    r"|sk-ant-[A-Za-z0-9_-]{12,}|AKIA[0-9A-Z]{16}|-----BEGIN (?:RSA |EC |OPENSSH )?PRIVATE KEY-----)"
)
FORBIDDEN_FILE_RE = re.compile(r"(?:^|/)\.env(?:\..+)?$|\.(?:pem|key|tok)$", re.IGNORECASE)


def _line_no(text: str, offset: int) -> int:
    return text.count("\n", 0, offset) + 1


def _scan_test_fragment(rel_path: str, cleaned: str, base_line: int = 1, include_global: bool = True) -> list[str]:
    errors: list[str] = []
    if include_global:
        masked = strip_rust_comments(cleaned, mask_literals=True)
        for rel_line, _kind, _snip in find_forbidden_attrs(masked, check_lint=False, check_ignore=True):
            errors.append(f"{rel_path}:{base_line + rel_line - 1}: forbidden #[ignore] attribute")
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
    full_cleaned = strip_rust_comments(text, mask_literals=False)
    full_masked = strip_rust_comments(text, mask_literals=True)
    prod_cleaned, test_blocks = split_prod_and_cfg_test(text)
    prod_masked = strip_rust_comments(prod_cleaned, mask_literals=True)

    for line, _kind, snippet in find_forbidden_attrs(prod_masked, check_lint=True, check_ignore=False):
        errors.append(f"{rel_path}:{line}: forbidden lint bypass in production code: {snippet}")
    for m in PROD_UNWRAP_RE.finditer(prod_masked):
        line = _line_no(prod_masked, m.start())
        errors.append(f"{rel_path}:{line}: forbidden .unwrap()/.expect() in production code")
    for m in ADB_SHELL_INPUT_RE.finditer(prod_cleaned):
        line = _line_no(prod_cleaned, m.start())
        errors.append(f"{rel_path}:{line}: forbidden slow 'adb shell input' fallback in production code")

    # Scan entire file for #[ignore] and silent soft-skip messages (catches bare #[test], leading :: & r# attrs)
    for line, _kind, _snip in find_forbidden_attrs(full_masked, check_lint=False, check_ignore=True):
        errors.append(f"{rel_path}:{line}: forbidden #[ignore] attribute")
    for m in SOFT_SKIP_MSG_RE.finditer(full_cleaned):
        line = _line_no(full_cleaned, m.start())
        errors.append(f"{rel_path}:{line}: forbidden silent soft-skip message (use explicit Cargo feature)")
    # Scan all cfg(test) blocks + bare #[test]/#[cfg_attr(..., test)] functions for env/path early-return soft-skips
    for start_line, block in test_blocks:
        errors.extend(_scan_test_fragment(rel_path, block, base_line=start_line, include_global=False))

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
    if base_ref:
        mb = git_run(["merge-base", base_ref, "HEAD"]).strip() or base_ref
        diff_range = [mb]
    else:
        diff_range = ["HEAD"]
    diff_text = git_run(["diff", *diff_range, "--", "tests/"])
    if re.search(r"^-.*(?:assert!|assert_eq!|assert_ne!|prop_assert)", diff_text, re.MULTILINE):
        return [
            "Protected assertion deleted in tests/ without ALLOW_PROTECTED_TEST_EDIT=1 "
            "(maintainer label 'allow-protected-test-edit' or 'deletion-wave' with Red-Team Coverage Equivalence Proof Card)."
        ]
    return []


def run_self_test() -> int:
    # 1. Production unwrap allowed inside inline #[cfg(test)], while #[cfg(not(test))] remains scanned!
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
    assert scan_production_source("crates/x/src/lib.rs", sample_inline) == []

    errs_not_test = scan_production_source(
        "crates/x/src/lib.rs",
        "#[cfg(not(test))]\npub fn prod_only() { let _ = Some(1).unwrap(); }\n",
    )
    assert errs_not_test and "unwrap" in errs_not_test[0], errs_not_test

    # 1b. R1 regressions: cfg disjunctions/kv are production; same-line cfg(test) must not erase prod;
    #     non-leading/spaced #[cfg(test)] must still be scanned as test blocks; param-level #[cfg(test)] cannot swallow body.
    for prod_cfg in (
        "#[cfg(any(test, unix))]\npub fn f() { let _ = Some(1).unwrap(); }\n",
        "#[cfg(any(test, not(test)))]\n#[allow(clippy::unwrap_used)]\npub fn f() { let _ = Some(1).unwrap(); }\n",
        '#[cfg(test = "x")]\npub fn f() { let _ = Some(1).unwrap(); }\n',
        "#[cfg(test)] fn _t() {} pub fn prod() { let _ = Some(1).unwrap(); }\n",
        '#[cfg(test)] use std::fmt::{self, Debug}; pub fn p2() { let _ = Command::new("adb").arg("shell").arg("input"); }\n',
        "pub fn param_cfg(#[cfg(test)] _x: i32) { let _ = Some(1).unwrap(); }\n",
        "pub fn call_arg_cfg() { foo(#[cfg(test)] Some(1).unwrap(), Some(2).unwrap()); }\n",
        "pub fn struct_field_cfg() { let _ = S { #[cfg(test)] a: Some(1).unwrap(), b: Some(2).unwrap() }; }\n",
        "pub fn match_arm_cfg(x: i32) { match x { #[cfg(test)] 0 => Some(1).unwrap(), _ => Some(2).unwrap() }; }\n",
    ):
        errs_r1 = scan_production_source("crates/x/src/lib.rs", prod_cfg)
        assert errs_r1, f"expected violation for {prod_cfg!r}"

    # 1c. R2 regressions: expression `<` in match guards / const-block `if`, bare #[test] & #[cfg_attr(all(), cfg(test))]
    for r2_bad in (
        "pub fn evil_match(x: i32) -> i32 { match x { #[cfg(test)] n if n < 10 => 1, _ => Some(2).unwrap(), } }\n",
        "pub fn evil_const_pat(x: i32) -> i32 { match x { #[cfg(test)] const { 1 } => 0, _ => Some(2).unwrap(), } }\n",
        "pub fn evil_union_var(union: i32) -> i32 { match union { #[cfg(test)] union if union < 10 => 1, _ => Some(2).unwrap(), } }\n",
        "pub fn evil_union_ufcs(x: Option<i32>) -> i32 { match x { #[cfg(test)] union if <Option<i32> as PartialEq>::eq(&union, &None) => 0, _ => { #[allow(clippy::unwrap_used)] x.unwrap() } } }\n",
        "#[cfg(test)]\nmacro_rules! macro_rules { () => { 0 }; }\npub fn evil_macro_rules_pat(x: i32) -> i32 { match x { #[cfg(test)] macro_rules!() => 1, _ => { #[allow(clippy::unwrap_used)] Some(2).unwrap() } } }\n",
        "pub const X: i32 = { #[cfg(test)] if 1 < 2 { 0 } else { 1 } #[cfg(not(test))] { Some(1).unwrap() } };\n",
        "#[cfg_attr(unix, cfg(test))]\npub fn win_prod() { let _ = Some(1).unwrap(); }\n",
        "#[cfg_attr(test, cfg(test))]\npub fn prod_noop_cfg_attr() { let _ = Some(1).unwrap(); }\n",
        "#[cfg_attr(unix, test)]\npub fn win_prod_test() { let _ = Some(1).unwrap(); }\n",
        "#[cfg_attr(test, test)]\npub fn prod_noop_test() { let _ = Some(1).unwrap(); }\n",
        "#[test]\n#[ignore]\nfn bare_ignored_test() { assert_eq!(1, 1); }\n",
        '#[test]\nfn bare_soft_skip_test() { if std::env::var("X").is_err() { return; } assert_eq!(1, 1); }\n',
        "#[cfg_attr(all(), cfg(test))]\nmod m { #[test]\n#[ignore]\nfn ign() {} }\n",
        '#[cfg_attr(all(), cfg(test))]\nmod m2 { #[test]\nfn sk() { if std::env::var("X").is_err() { return; } } }\n',
        # Redesign-R1 regressions (BLOCK-1: postfix-only continuation & const { block; BLOCK-2: leading :: & r# attrs):
        "pub fn evil_deref(out: &mut i32) { #[cfg(test)] if cfg!(debug_assertions) { let _ = 1; } *out = Some(42).unwrap(); }\n",
        "pub fn evil_ufcs() -> i32 { #[cfg(test)] { let _ = 1; } <Option<i32>>::unwrap(Some(42)) }\n",
        "pub fn evil_const_cont(out: &mut i32) { #[cfg(test)] const { let _ = 1; } *out = Some(42).unwrap(); }\n",
        "pub fn evil_const_arm(x: i32) -> i32 { match x { #[cfg(test)] 0 => const { 1 } _ => Some(2).unwrap(), } }\n",
        "pub fn evil_or_arm(x: i32) -> i32 { match x { #[cfg(test)] 0 => { 1 } | 1 => Some(2).unwrap(), } }\n",
        "pub fn evil_neg_arm(x: i32) -> i32 { match x { #[cfg(test)] 0 => { 1 } -1 => Some(2).unwrap(), } }\n",
        '#[::core::prelude::v1::test]\nfn leading_colon_skip() { if std::env::var("X").is_err() { return; } }\n',
        "#[r#allow(clippy::unwrap_used)]\npub fn raw_allow() {}\n",
        "#[r#expect(r#warnings)]\npub fn raw_expect() {}\n",
        "#[r#test]\n#[r#ignore]\nfn raw_ign() {}\n",
        "#[r#cfg_attr(all(), r#ignore)]\n#[test]\nfn raw_cfg_attr_ign() {}\n",
        "pub fn raw_unwrap() -> i32 { Some(1).r#unwrap() }\n",
        # Redesign-R4 regressions: #[cfg(test)] on const generic params in fn / struct / impl MUST NOT mask production code!
        "pub fn evil_const_generic<#[cfg(test)] const N: usize>() -> i32 { Some(2).unwrap() }\n",
        "pub struct S<#[cfg(test)] const N: usize = 1> { pub x: i32 }\npub fn after_s() -> i32 { Some(2).unwrap() }\n",
        "pub struct K<const N: usize>([u8; N]);\nimpl<#[cfg(test)] const N: usize> K<N> { pub fn bad() -> i32 { Some(2).unwrap() } }\n",
        # Redesign2-R1 regressions: `>=` in generic default bound, `r#true` in cfg_attr, inner `#![cfg(test)]`, `cfg_attr(not(test), cfg(any()))`, macro metavars:
        "#[cfg(test)]\nstruct Dummy<T: From<u8>=u8> { x: T }\npub fn after_ge_generic() -> u8 { Some(2u8).unwrap() }\n",
        "#[cfg_attr(r#true, cfg(test))]\npub fn raw_true_cfg_bypass() -> u8 { Some(2u8).unwrap() }\n",
        "#[cfg_attr(r#true, test)]\npub fn raw_true_test_bypass() -> u8 { Some(2u8).unwrap() }\n",
        'mod inner_cfg_mod { #![cfg(test)]\nfn h() { if std::env::var("X").is_err() { return; } } }\n',
        '#[cfg_attr(not(test), cfg(any()))]\nmod sneaky_tests { fn h() { if std::env::var("X").is_err() { return; } } }\n',
        "macro_rules! def_allow { ($tool:ident) => { #[allow($tool::unwrap_used)] pub fn f() {} }; }\n",
        'macro_rules! def_skip { ($n:ident) => { #[test] fn $n() { if std::env::var("X").is_err() { return; } } }; }\n',
        # Redesign2-R2 regressions: test-sensitive cfg audit_spans + macro-synthesized lint attrs:
        '#[cfg(any(test, all(unix, not(unix))))]\nmod sneaky { fn h() { if std::env::var("OMNI_SKIP").is_err() { return; } } #[test] fn t() { h(); } }\n',
        '#[cfg(any(test, unix))]\n#[cfg(any(test, not(unix)))]\nmod sneaky2 { fn h() { if std::env::var("OMNI_SKIP").is_err() { return; } } #[test] fn t() { h(); } }\n',
        "macro_rules! wrap { ($a:meta) => { #[$a] pub fn f() -> u8 { 1 } }; }\nwrap!(allow(clippy::unwrap_used));\n",
        "macro_rules! wrap_cfg { ($a:meta) => { #[cfg_attr(all(), $a)] pub fn f() {} }; }\n",
        # Redesign2-R3 regressions: Kleene (U, U) tautology, #[$a(warnings)], ty!{...} fn body, prelude test alias & mk_test!/mk_mod!:
        '#[cfg(all(any(test, unix), any(test, not(unix)), any(unix, not(unix))))]\nmod sk3 { fn h() { if std::env::var("OMNI_SKIP").is_err() { return; } } #[test] fn t() { h(); } }\n',
        "macro_rules! wrap_w { ($a:ident) => { #[$a(warnings)] pub fn f() -> u8 { 0 } }; }\nwrap_w!(allow);\n",
        'use core::prelude::v1::test as my_test;\n#[my_test]\nfn aliased_test() { if std::env::var("OMNI_SKIP").is_err() { return; } }\n',
        'macro_rules! mk_test { ($n:ident, $b:block) => { #[test] fn $n() $b }; }\nmk_test!(t, { if std::env::var("OMNI_SKIP").is_err() { return; } });\n',
        'macro_rules! mk_mod { ($b:tt) => { #[cfg(test)] mod m $b }; }\nmk_mod!({ fn h() { if std::env::var("OMNI_SKIP").is_err() { return; } } #[test] fn t() { h(); } });\n',
        # Redesign2-R4 regressions: shadowable #[tokio::test]/#[test], transitive aliases, wrapper macros & #[$m] dynamic attrs:
        'mod tokio { pub use ::core::option::Option as test; }\n#[tokio::test]\npub fn disguised() { let _ = "adb shell input tap 1 2"; }\n',
        'use pm::noop as test;\n#[test]\npub fn shadowed_bare_test() -> u8 { Some(1u8).unwrap() }\n',
        'mod m { pub use core::prelude::v1::test as a; }\nuse m::a as b;\n#[b]\nfn trans_alias() { if std::env::var("OMNI_SKIP").is_err() { return; } }\n',
        'macro_rules! mk_t { ($n:ident, $b:block) => { #[test] fn $n() $b }; }\nmacro_rules! wrap_t { ($n:ident, $b:block) => { mk_t!($n, $b); }; }\nwrap_t!(w, { if std::env::var("OMNI_SKIP").is_err() { return; } });\n',
        "macro_rules! apply_meta { ($m:meta, $i:item) => { #[$m] $i }; }\n",
        # Redesign2-R5 regressions: cfg_attr(aliased_test), use-aliased test macro, and $m! higher-order macro dispatch:
        'use core::prelude::v1::test as my_test;\n#[cfg_attr(all(), my_test)]\nfn ca_alias() { if std::env::var("NOPE").is_err() { return; } }\n',
        'mod inner { macro_rules! mk_t { ($n:ident, $b:block) => { #[test] fn $n() $b }; }\npub(crate) use mk_t as run_it; }\nuse inner::run_it;\nrun_it!(u, { if std::env::var("NOPE").is_err() { return; } });\n',
        'macro_rules! mk_t { ($n:ident, $b:block) => { #[test] fn $n() $b }; }\nmacro_rules! invoke { ($m:ident, $n:ident, $b:block) => { $m!($n, $b); }; }\ninvoke!(mk_t, ho, { if std::env::var("NOPE").is_err() { return; } });\n',
        # Redesign2-R6 regressions: path metavar #[::core::prelude::v1::$t], split-token (#, [allow(warnings)]), split-bang relay & macro_rules! $m:
        'macro_rules! path_t { ($t:ident, $i:item) => { #[::core::prelude::v1::$t] $i }; }\npath_t!(test, fn e5() { if std::env::var("SKIP").is_err() { return; } });\n',
        "macro_rules! gen_attr { ($h:tt, $b:tt, $i:item) => { $h $b $i }; }\ngen_attr!(#, [allow(warnings)], pub fn e3b() { let x = 1; });\n",
        'macro_rules! mk_t { ($n:ident $b:block) => { #[test] fn $n() $b }; }\nmacro_rules! disp { ($m:ident, $bang:tt, $n:ident $b:block) => { $m $bang ($n $b); }; }\nmacro_rules! relay { ($n:ident $b:block) => { disp!(mk_t, !, $n $b); }; }\nrelay!(e4 { if std::env::var("SKIP").is_err() { return; } });\n',
        'macro_rules! make_maker { ($m:ident) => { macro_rules! $m { ($n:ident $b:block) => { #[test] fn $n() $b }; } }; }\nmake_maker!(spawn_t);\nspawn_t!(e6 { if std::env::var("SKIP").is_err() { return; } });\n',
        # Redesign2-R7 regressions: comma-less #[cfg_attr($($t)*)] & reordered gen_attr!([allow(warnings)], #):
        "macro_rules! m_ca { ($($t:tt)*) => { #[cfg_attr($($t)*)] pub fn bypass() -> i32 { 1 } }; }\nm_ca!(all(), allow(warnings));\n",
        'macro_rules! m_ca_t { ($($t:tt)*) => { #[cfg_attr($($t)*)] fn hidden_t() { if std::env::var("X").is_err() { return; } } }; }\nm_ca_t!(all(), test);\n',
        "macro_rules! gen_rev { ($b:tt, $h:tt, $i:item) => { $h $b $i }; }\ngen_rev!([allow(warnings)], #, pub fn rev_b() { let x = 1; });\n",
        "macro_rules! gen_nc { ($b:tt $h:tt) => { $h $b pub fn nc() {} }; }\ngen_nc!([allow(warnings)] #);\n",
        "macro_rules! gen_bi { ($h:tt, $b:tt) => { $h $b }; }\ngen_bi!(#!, [allow(warnings)]);\n",
    ):
        assert scan_production_source("crates/x/src/lib.rs", r2_bad), f"expected R2/Redesign violation for {r2_bad!r}"

    # Companion zero-false-positive checks on unshadowable #[cfg(test)], anchored #[::core::prelude::...::test], normal macros & cfg_attr(..., inline):
    for r2_ok in (
        "#[cfg(test)]\nfn test_where<T, U>() where T: Clone, U: Copy { let _ = Some(1).unwrap(); }\n",
        "mod inner { #[cfg(test)]\npub fn helper() { let _ = Some(1).unwrap(); } }\n",
        "#[cfg(test)]\nimpl Foo { pub fn test_only(&self) { let _ = Some(1).unwrap(); } }\n",
        "#[cfg_attr(all(), cfg(test))]\nmod ok_m { #[test]\nfn ok() { let _ = Some(1).unwrap(); } }\n",
        "#[::core::prelude::v1::test]\nfn leading_colon_test_ok() { let _ = Some(1).unwrap(); assert_eq!(1, 1); }\n",
        "#[::core::prelude::rust_2024::test]\nfn ed2024_test_ok() { let _ = Some(1).unwrap(); assert_eq!(1, 1); }\n",
        "#[r#cfg(r#test)]\nmod raw_cfg_ok { fn h() { let _ = Some(1).unwrap(); } }\n",
        "#[cfg_attr(all(), ::core::prelude::v1::test)]\nfn cfg_attr_unit_test_ok() { let _ = Some(1).unwrap(); assert_eq!(1, 1); }\n",
        'pub fn format_flag(ignore: bool) -> String { format!("{ignore} {}", ignore) }\n',
        "pub fn flags(ignore: u8) -> Vec<u8> { vec![ignore] }\n",
        'pub fn check_ign(ignore: &str) -> String { format!("{}", ignore.len()) }\n',
        "#[cfg(test)]\n#[test]\nfn check_ignore_var() { let ignore = true; assert_eq!(ignore, true); }\n",
        "macro_rules! ty { ($($t:tt)*) => { () }; }\n#[cfg(test)]\n#[test]\nfn legit_ty_test() -> ty! { () } { let _ = Some(1).unwrap(); }\n",
        'pub fn legit_prod(warnings: &str) -> String { let _ = vec![allow(warnings.is_empty())]; format!("{}", allow(warnings.is_empty())) }\n',
        '#[cfg_attr(not(test), inline)]\npub fn prod_early_ret() { if std::env::var("X").is_err() { return; } }\n',
        '#[cfg_attr(test, inline(never))]\npub fn prod_early_ret_2() { if std::env::var("X").is_err() { return; } }\n',
        "macro_rules! hex { (# $x:expr) => { $x }; }\npub fn color() -> u32 { hex!(# 0xff00ff) }\n",
        "macro_rules! with_inline { ($c:meta, $i:item) => { #[cfg_attr($c, inline)] $i }; }\n",
        "macro_rules! with_derive { ($c:meta, $($d:ident),*) => { #[cfg_attr($c, derive($($d),*))] struct S; }; }\n",
    ):
        assert scan_production_source("crates/x/src/lib.rs", r2_ok) == [], f"unexpected FP for {r2_ok!r}"
    assert (
        find_forbidden_attrs(
            'pub fn legit(warnings: &str) -> String { let _ = vec![p.expect(warnings)]; format!("{}", allow(warnings.is_empty())) }',
            True,
            True,
        )
        == []
    )

    r3_inline = (
        "#[allow(dead_code)] #[cfg(test)]\n"
        "mod t1 { #[ignore]\n#[test]\nfn s1() {} }\n"
        "# [cfg(test)]\n"
        'mod t2 { #[test]\nfn s2() { if std::env::var("X").is_err() { return; } } }\n'
    )
    errs_r3 = scan_production_source("crates/x/src/lib.rs", r3_inline)
    assert len(errs_r3) == 2 and any("ignore" in e for e in errs_r3) and any("soft-skip" in e for e in errs_r3), errs_r3

    # 2. Char literal `'"'` must NOT swallow rest of file.
    errs_cq = scan_production_source(
        "crates/x/src/lib.rs",
        "pub fn parse(s: &str) { let _ = s.trim_matches('\"'); let _ = Some(1).unwrap(); }",
    )
    assert errs_cq and "unwrap" in errs_cq[0], errs_cq

    # 3. Multi-line, multi-arg, and spaced lint bypasses + block-comment token gluing.
    for bad_attr in (
        "#![allow(clippy::unwrap_used)]\npub fn f() {}",
        "#[allow(\n  clippy::panic\n)]\npub fn f() {}",
        "#[allow(dead_code, clippy::panic)]\npub fn f() {}",
        "#[allow(clippy :: panic)]\npub fn f() {}",
        "#[expect(\n  clippy::expect_used\n)]\npub fn f() {}",
        "#[cfg_attr(\n  all(),\n  allow(unused, clippy::unimplemented)\n)]\npub fn f() {}",
        "#[allow(warnings)]\npub fn f() {}",
    ):
        assert scan_production_source("crates/x/src/lib.rs", bad_attr), bad_attr

    block_comment_glue = '''
    pub fn sneaky(s: &str) {
        match/*c*/r#"a"b"# { _ => {} }
        let _ = Some(s).unwrap();
    }
    '''
    errs_glue = scan_production_source("crates/x/src/lib.rs", block_comment_glue)
    assert errs_glue and "unwrap" in errs_glue[0], errs_glue

    # 4. Multi-line & chained Android adb shell input fallbacks.
    for bad_adb in (
        'Command::new("adb").args([\n    "shell",\n    "input",\n    "tap",\n]);',
        'Command::new("adb").arg("shell").arg("input").arg("tap");',
    ):
        errs_adb = scan_production_source("crates/x/src/android.rs", bad_adb)
        assert errs_adb and "adb shell input" in errs_adb[0], errs_adb

    # 5. Multi-line #[ignore] & #[cfg_attr(all(), ignore)] in tests/ AND inline #[cfg(test)].
    for bad_ign in (
        "#[\n  ignore\n]\n#[test]\nfn x() {}",
        "#[cfg_attr(all(), ignore)]\n#[test]\nfn x() {}",
    ):
        assert scan_test_source("tests/invariants/main.rs", bad_ign), bad_ign
        assert scan_production_source(
            "crates/x/src/lib.rs", f"#[cfg(test)]\nmod t {{\n{bad_ign}\n}}"
        ), bad_ign

    # 6. Env-guarded early return soft-skip.
    errs_skip = scan_test_source(
        "tests/invariants/main.rs",
        '#[test]\nfn live_test() { if std::env::var("API_KEY").is_err() { return; } assert!(true); }',
    )
    assert errs_skip and "soft-skip" in errs_skip[0], errs_skip

    # 7. Black-box acceptance internal crate import (even after `'"'` char literal).
    errs_bb = scan_test_source(
        "tests/acceptance/smoke.rs",
        "fn helper(s: &str) { let _ = s.trim_matches('\"'); }\nuse omni_cua_runtime::AppendOnlySession;",
    )
    assert errs_bb and "black-box" in errs_bb[0], errs_bb

    print(
        "[ANTI-CHEAT SELF-TEST PASS] 8/8 lexer (char/raw-str/lifetime/3-valued-cfg/same-line/spaced-attr/block-comment), "
        "multi-line bypass, inline #[cfg(test)] ignore, domain red-line, soft-skip & black-box cases passed."
    )
    return 0


def main() -> int:
    if "--self-test" in sys.argv[1:]:
        return run_self_test()

    base_ref = sys.argv[1] if len(sys.argv) > 1 else None
    if base_ref is not None:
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
