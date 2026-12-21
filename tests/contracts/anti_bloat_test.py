#!/usr/bin/env python3
"""Self-test suite for scripts/check-anti-bloat.py, scripts/rust_lexer.py, scripts/rust_syntax.py, and CI/verify wiring."""

from __future__ import annotations

import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.dont_write_bytecode = True

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT_PATH = REPO_ROOT / "scripts" / "check-anti-bloat.py"

spec = importlib.util.spec_from_file_location("check_anti_bloat", SCRIPT_PATH)
assert spec and spec.loader
ab = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ab)

ac_spec = importlib.util.spec_from_file_location("check_anti_cheat", REPO_ROOT / "scripts" / "check-anti-cheat.py")
assert ac_spec and ac_spec.loader
ac = importlib.util.module_from_spec(ac_spec)
ac_spec.loader.exec_module(ac)


def init_git_repo(tmp: Path) -> None:
    subprocess.run(["git", "init", "-q"], cwd=tmp, check=True)
    subprocess.run(["git", "config", "user.email", "test@omni-cua.local"], cwd=tmp, check=True)
    subprocess.run(["git", "config", "user.name", "omni-cua Test"], cwd=tmp, check=True)


def git_commit_all(tmp: Path, msg: str) -> str:
    subprocess.run(["git", "add", "-A"], cwd=tmp, check=True)
    subprocess.run(["git", "commit", "-q", "-m", msg], cwd=tmp, check=True)
    return subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=tmp, text=True).strip()


def write_file(base: Path, rel: str, text: str) -> None:
    p = base / rel
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(text, encoding="utf-8")


def empty_baseline(tmp: Path, **overrides) -> Path:
    data = {
        "oversized_files": {},
        "oversized_test_fns": {},
        "oversized_prod_fns": {},
        "zero_caller_pub_fns": [],
    }
    data.update(overrides)
    bp = tmp / "scripts" / "anti-bloat-baseline.json"
    write_file(tmp, "scripts/anti-bloat-baseline.json", json.dumps(data, indent=2) + "\n")
    return bp


class AntiBloatGateTests(unittest.TestCase):
    def test_rust_lexer_handles_char_literals_raw_strings_nested_comments_and_block_glue(self) -> None:
        src = "\n".join(
            [
                '/* outer /* inner "fake }" */ still comment */',
                "pub fn keep_me(buf: [u8; 32]) -> char {",
                "    let q = '\"';",
                "    let bq = b'\"';",
                "    let esc = ['\\'', '}'];",
                "    let besc = [b'\\'', b'}'];",
                '    match/*c*/r#"{ not a brace }"# { _ => {} }',
                '    let s = "escaped \\" } brace";',
                "    let _ = (buf, bq, esc, besc, s);",
                "    q",
                "}",
            ]
        )
        clean = ab.strip_rust_comments(src, mask_literals=True)
        clines = clean.splitlines()
        self.assertEqual(len(clines), 11)
        self.assertEqual(ab.find_block_end(clines, 1), 10)

    def test_hard_char_caps_reject_oversized_agents_and_skill_docs(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            init_git_repo(tmp)
            bp = empty_baseline(tmp)
            write_file(tmp, "AGENTS.md", "x" * (ab.AGENTS_CHAR_CAP + 1))
            write_file(tmp, ".agents/skills/omni-cua-pr-gate/SKILL.md", "y" * (ab.PR_GATE_SKILL_CHAR_CAP + 1))
            write_file(tmp, ".agents/skills/other/SKILL.md", "z" * (ab.OTHER_SKILL_CHAR_CAP + 1))
            code, errs, _ = ab.evaluate(tmp, bp)
            self.assertEqual(code, 1)
            joined = "\n".join(errs)
            self.assertIn("AGENTS.md", joined)
            self.assertIn(".agents/skills/omni-cua-pr-gate/SKILL.md", joined)
            self.assertIn(".agents/skills/other/SKILL.md", joined)

    def test_file_test_fn_and_prod_fn_caps_with_bidirectional_ratchet(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            init_git_repo(tmp)
            big_test = "#[tokio::test]\nasync fn giant_test() {\n" + ("    let _x = 1;\n" * 205) + "}\n"
            big_prod = "pub fn giant_prod() {\n" + ("    let _x = 1;\n" * 155) + "}\n"
            write_file(tmp, "tests/invariants/sample.rs", big_test + "fn c() { giant_prod(); }\n")
            write_file(tmp, "crates/omni-cua-action/src/big.rs", big_prod)
            write_file(tmp, "scripts/huge.py", "# line\n" * 505)
            bp = empty_baseline(tmp)
            code, errs, _ = ab.evaluate(tmp, bp)
            self.assertEqual(code, 1)
            self.assertTrue(any("NEW FILE BLOAT: scripts/huge.py" in e and "500L" in e for e in errs), errs)
            self.assertTrue(any("NEW TEST_FN BLOAT: tests/invariants/sample.rs::giant_test" in e for e in errs), errs)
            self.assertTrue(
                any("NEW PROD_FN BLOAT: crates/omni-cua-action/src/big.rs::giant_prod" in e for e in errs), errs
            )

            # Frozen ceiling passes at exact count, fails on +1L, fails when shrunk >=20L or below cap
            bp = empty_baseline(
                tmp,
                oversized_files={"scripts/huge.py": 505},
                oversized_test_fns={"tests/invariants/sample.rs::giant_test": 207},
                oversized_prod_fns={"crates/omni-cua-action/src/big.rs::giant_prod": 157},
            )
            code, errs, _ = ab.evaluate(tmp, bp)
            self.assertEqual(code, 0, errs)

            write_file(tmp, "scripts/huge.py", "# line\n" * 506)
            code, errs, _ = ab.evaluate(tmp, bp)
            self.assertEqual(code, 1)
            self.assertTrue(any("FILE CEILING GREW: scripts/huge.py" in e for e in errs), errs)

            write_file(tmp, "scripts/huge.py", "# line\n" * 400)
            code, errs, _ = ab.evaluate(tmp, bp)
            self.assertEqual(code, 1)
            self.assertTrue(any("STALE FILE BASELINE: scripts/huge.py" in e for e in errs), errs)

    def test_baseline_ratchet_blocks_tamper_via_merge_base_and_bad_types(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            init_git_repo(tmp)
            write_file(tmp, "scripts/huge.py", "# line\n" * 505)
            bp = empty_baseline(tmp, oversized_files={"scripts/huge.py": 505})
            base_sha = git_commit_all(tmp, "base")

            # Growing frozen file + adding oversized prod/test fns & dead pub fn + editing baseline MUST fail
            write_file(tmp, "scripts/huge.py", "# line\n" * 600)
            write_file(tmp, "crates/omni-cua-action/src/lib.rs", "pub fn brand_new_dead() {}\n")
            write_file(tmp, "tests/invariants/g.rs", "#[test]\nfn new_huge() {\n" + ("    let _ = 1;\n" * 205) + "}\n")
            bp = empty_baseline(
                tmp,
                oversized_files={"scripts/huge.py": 600},
                oversized_test_fns={"tests/invariants/g.rs::new_huge": 207},
                zero_caller_pub_fns=["crates/omni-cua-action/src/lib.rs::brand_new_dead"],
            )
            code, errs, _ = ab.evaluate(tmp, bp, base_ref=base_sha)
            self.assertEqual(code, 1)
            joined = "\n".join(errs)
            self.assertIn("BASELINE TAMPER (FILE): scripts/huge.py", joined)
            self.assertIn("BASELINE TAMPER (TEST_FN): tests/invariants/g.rs::new_huge", joined)
            self.assertIn("BASELINE TAMPER (ZERO-CALLER): crates/omni-cua-action/src/lib.rs::brand_new_dead", joined)

            # Reject bool / non-int ceilings fail-closed
            bp = empty_baseline(tmp, oversized_files={"scripts/huge.py": True})
            code, errs, _ = ab.evaluate(tmp, bp, base_ref=base_sha)
            self.assertEqual(code, 1)
            self.assertTrue(any("INVALID BASELINE" in e for e in errs), errs)

            # Legitimate shrinking + ratcheting baseline down MUST pass
            (tmp / "crates/omni-cua-action/src/lib.rs").unlink()
            (tmp / "tests/invariants/g.rs").unlink()
            write_file(tmp, "scripts/huge.py", "# line\n" * 502)
            bp = empty_baseline(tmp, oversized_files={"scripts/huge.py": 502})
            code, errs, _ = ab.evaluate(tmp, bp, base_ref=base_sha)
            self.assertEqual(code, 0, errs)

    def test_new_baseline_file_refuses_seeding_debt_on_bootstrap(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            init_git_repo(tmp)
            write_file(tmp, "scripts/ok.py", "# ok\n")
            base_sha = git_commit_all(tmp, "base without baseline")

            write_file(tmp, "scripts/huge.py", "# line\n" * 505)
            bp = empty_baseline(tmp, oversized_files={"scripts/huge.py": 505})
            code, errs, _ = ab.evaluate(tmp, bp, base_ref=base_sha)
            self.assertEqual(code, 1)
            self.assertTrue(any("BASELINE TAMPER (FILE): scripts/huge.py" in e for e in errs), errs)

    def test_multiline_test_attrs_and_escaped_quotes_cannot_bypass_test_cap(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            init_git_repo(tmp)
            body = "    let _x = ['\\'', '}'];\n" + ("    let _y = 1;\n" * 205) + "}\n"
            src = "\n".join(
                [
                    "#[tokio::test(",
                    '    flavor = "multi_thread",',
                    "    worker_threads = 4,",
                    ")]",
                    "async fn multiline_attr_giant() {",
                    body,
                    "#[tokio::test]",
                    "#[cfg(all(",
                    '    feature = "failpoints",',
                    "))]",
                    "async fn cfg_between_giant() {",
                    body,
                    "#[test] fn inline_attr_giant() {",
                    body,
                    "#[cfg(unix)] #[test]",
                    "fn stacked_same_line_test_giant() -> Result<(), [u8; const { 1 }]> {",
                    body,
                    "# [test]",
                    "fn spaced_attr_test_giant() {",
                    body,
                    "#[cfg_attr(all(), test)]",
                    "fn cfg_attr_test_giant() {",
                    body,
                    "#[::core::prelude::v1::test]",
                    "fn leading_colon_test_giant() {",
                    body,
                    "#[r#test]",
                    "fn raw_ident_test_giant() {",
                    body,
                ]
            )
            write_file(tmp, "tests/invariants/attrs.rs", src)
            bp = empty_baseline(tmp)
            code, errs, _ = ab.evaluate(tmp, bp)
            self.assertEqual(code, 1)
            joined = "\n".join(errs)
            self.assertIn("tests/invariants/attrs.rs::multiline_attr_giant", joined)
            self.assertIn("tests/invariants/attrs.rs::cfg_between_giant", joined)
            self.assertIn("tests/invariants/attrs.rs::inline_attr_giant", joined)
            self.assertIn("tests/invariants/attrs.rs::stacked_same_line_test_giant", joined)
            self.assertIn("tests/invariants/attrs.rs::spaced_attr_test_giant", joined)
            self.assertIn("tests/invariants/attrs.rs::cfg_attr_test_giant", joined)
            self.assertIn("tests/invariants/attrs.rs::leading_colon_test_giant", joined)
            self.assertIn("tests/invariants/attrs.rs::raw_ident_test_giant", joined)

    def test_const_blocks_cfg_disjunctions_and_same_line_attrs_cannot_bypass_prod_gates(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            init_git_repo(tmp)
            body_160 = "    let _ = 1;\n" * 160
            src = "\n".join(
                [
                    "pub struct Arr<const N: usize>([u8; N]);",
                    "pub fn giant_const_param(a: [u8; const { 1 }]) {",
                    "    if a[0] > 0 { giant_const_param([a[0] - 1]); }",
                    body_160 + "}",
                    "#[inline] pub fn giant_const_generic() -> Arr<{ 1 + 1 }> {",
                    body_160 + "    Arr([0; 2])",
                    "}",
                    "#[cfg(any(test, unix))]",
                    "pub fn cfg_any_prod_dead() -> i32 { 1 }",
                    '#[cfg(test = "x")]',
                    "pub fn cfg_kv_prod_dead() -> i32 { 2 }",
                    "#[cfg(test)] fn _t() {} pub fn same_line_after_cfg_test_dead() -> i32 { 3 }",
                    "pub fn r#match() -> i32 { let r = 1; r }",
                    "pub fn evil_union_hide(x: i32) -> i32 {",
                    "    match x {",
                    "        #[cfg(test)]",
                    "        union if <i32 as PartialEq>::eq(&union, &0) => 0,",
                    "        _ => {",
                    "            pub fn leaked_zero_caller() -> i32 { 1 }",
                    "            1",
                    "        }",
                    "    }",
                    "}",
                    "#[cfg(test)]",
                    "macro_rules! macro_rules { () => { 0 }; }",
                    "pub fn evil_macro_rules_hide(x: i32) -> i32 {",
                    "    match x {",
                    "        #[cfg(test)]",
                    "        macro_rules!() => 1,",
                    "        _ => {",
                    "            pub fn hidden_macro_dead_pub() -> i32 { 2 }",
                    "            2",
                    "        }",
                    "    }",
                    "}",
                    "pub fn generic_cfg_host<#[cfg(test)] const N: usize>() -> i32 { 1 }",
                    "pub fn after_generic_cfg_dead() -> i32 { 9 }",
                ]
            ) + "\n"
            write_file(tmp, "crates/omni-cua-action/src/sneaky.rs", src)
            write_file(tmp, "tests/invariants/r_var.rs", "fn u() { let r = 0; let _ = r; }\n")
            bp = empty_baseline(tmp)
            code, errs, _ = ab.evaluate(tmp, bp)
            self.assertEqual(code, 1)
            joined = "\n".join(errs)
            self.assertIn("NEW PROD_FN BLOAT: crates/omni-cua-action/src/sneaky.rs::giant_const_param", joined)
            self.assertIn("NEW PROD_FN BLOAT: crates/omni-cua-action/src/sneaky.rs::giant_const_generic", joined)
            self.assertIn("NEW ZERO-CALLER PUB FN: crates/omni-cua-action/src/sneaky.rs::giant_const_param", joined)
            self.assertIn("NEW ZERO-CALLER PUB FN: crates/omni-cua-action/src/sneaky.rs::cfg_any_prod_dead", joined)
            self.assertIn("NEW ZERO-CALLER PUB FN: crates/omni-cua-action/src/sneaky.rs::cfg_kv_prod_dead", joined)
            self.assertIn(
                "NEW ZERO-CALLER PUB FN: crates/omni-cua-action/src/sneaky.rs::same_line_after_cfg_test_dead", joined
            )
            self.assertIn("NEW ZERO-CALLER PUB FN: crates/omni-cua-action/src/sneaky.rs::r#match", joined)
            self.assertIn("NEW ZERO-CALLER PUB FN: crates/omni-cua-action/src/sneaky.rs::leaked_zero_caller", joined)
            self.assertIn("NEW ZERO-CALLER PUB FN: crates/omni-cua-action/src/sneaky.rs::hidden_macro_dead_pub", joined)
            self.assertIn("NEW ZERO-CALLER PUB FN: crates/omni-cua-action/src/sneaky.rs::after_generic_cfg_dead", joined)

    def test_zero_caller_pub_fn_catches_reexported_self_recursive_and_cfg_not_test_dead_fns(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            init_git_repo(tmp)
            write_file(
                tmp,
                "crates/omni-cua-action/src/lib.rs",
                "pub mod drv;\npub use drv::{\n    orphan_fn,\n    self_rec_fn,\n    used_fn,\n};\n",
            )
            write_file(
                tmp,
                "crates/omni-cua-action/src/drv.rs",
                "\n".join(
                    [
                        "pub fn orphan_fn() -> u32 { 1 }",
                        "pub fn self_rec_fn(n: u32) -> u32 { if n == 0 { 0 } else { self_rec_fn(n - 1) } }",
                        "pub fn array_rec_dead(buf: [u8; 32]) -> u8 { array_rec_dead(buf) }",
                        "pub fn used_fn() -> u32 { 42 }",
                        "#[cfg(test)]\nstruct Dummy<T: From<u8>=u8> { x: T }\n",
                        "#[cfg_attr(r#true, cfg(test))]\npub fn raw_true_dead() -> u32 { 9 }\n",
                        "pub fn after_ge_generic_dead() -> u32 { 10 }\n",
                        "macro_rules! def_big_prod { ($n:ident) => { pub fn $n() {\n" + ("    let _ = 1;\n" * 155) + "} }; }\n",
                        "macro_rules! def_big_test { ($n:ident) => { #[test] fn $n() {\n" + ("    let _ = 1;\n" * 205) + "} }; }\n",
                        "macro_rules! ty { ($($t:tt)*) => { () }; }\n",
                        "pub fn giant_ty_macro() -> ty! { () } {\n" + ("    let _ = 1;\n" * 155) + "}\n",
                        "pub fn giant_where_macro() where ty! { u8 }: Copy {\n" + ("    let _ = 1;\n" * 155) + "}\n",
                        "use core::prelude::v1::test as my_test;\n#[my_test]\nfn big_aliased_test() {\n" + ("    let _ = 1;\n" * 205) + "}\n",
                        "#[cfg_attr(all(), my_test)]\nfn big_cfg_attr_aliased_test() {\n" + ("    let _ = 1;\n" * 205) + "}\n",
                        "mod tm { pub use core::prelude::v1::test as ta; }\nuse tm::ta as tb;\n#[tb]\nfn big_trans_alias_test() {\n" + ("    let _ = 1;\n" * 205) + "}\n",
                        "macro_rules! mk_test { ($n:ident, $b:block) => { #[test] fn $n() $b }; }\n",
                        "pub(crate) use mk_test as run_it;\n",
                        "macro_rules! invoke_m { ($m:ident, $n:ident, $b:block) => { $m!($n, $b); }; }\n",
                        "macro_rules! disp_m { ($m:ident, $bang:tt, $n:ident $b:block) => { $m $bang ($n $b); }; }\n",
                        "macro_rules! relay_m { ($n:ident $b:block) => { disp_m!(mk_test, !, $n $b); }; }\n",
                        "macro_rules! make_maker { ($m:ident) => { macro_rules! $m { ($n:ident $b:block) => { #[test] fn $n() $b }; } }; }\n",
                        "make_maker!(spawn_t);\n",
                        "macro_rules! wrap_test { ($n:ident, $b:block) => { mk_test!($n, $b); }; }\n",
                        "macro_rules! mk_aliased { ($n:ident, $b:block) => { #[my_test] fn $n() $b }; }\n",
                        "macro_rules! mk_ca_t { ($($t:tt)*) => { #[cfg_attr($($t)*)] fn t_ca() {\n" + ("    let _ = 1;\n" * 205) + "} }; }\n",
                        "macro_rules! mk_ca_call { ($b:block, $($t:tt)*) => { #[cfg_attr($($t)*)] fn t_ca_call() $b }; }\n",
                        "macro_rules! mk_inline_ok { ($c:meta, $n:ident) => { #[cfg_attr($c, inline)] fn $n() { let _ = 1; } }; }\n",
                        "mk_test!(big_macro_test, {\n" + ("    let _ = 1;\n" * 205) + "});\n",
                        "run_it!(big_run_it_test, {\n" + ("    let _ = 1;\n" * 205) + "});\n",
                        "invoke_m!(mk_test, big_ho_test, {\n" + ("    let _ = 1;\n" * 205) + "});\n",
                        "relay_m!(big_relay_test {\n" + ("    let _ = 1;\n" * 205) + "});\n",
                        "spawn_t!(big_spawn_test {\n" + ("    let _ = 1;\n" * 205) + "});\n",
                        "wrap_test!(big_wrap_test, {\n" + ("    let _ = 1;\n" * 205) + "});\n",
                        "mk_aliased!(big_aliased_mac_test, {\n" + ("    let _ = 1;\n" * 205) + "});\n",
                        "mk_ca_t!(all(), test);\n",
                        "mk_ca_call!({\n" + ("    let _ = 1;\n" * 205) + "}, all(), test);\n",
                        "mk_inline_ok!(not(test), small_inline_ok);\n",
                        "#[tokio::test]\npub fn shadowed_tokio_prod() {\n" + ("    let _ = 1;\n" * 155) + "}\n",
                        "#[cfg(not(test))]",
                        "pub fn prod_only_dead() -> u32 { 7 }",
                        "#[cfg(not(all(test, unix)))]",
                        "pub fn nested_not_prod_dead() -> u32 { 8 }",
                        '#[cfg(all(test, feature = "default"))]',
                        "mod tests {",
                        "    pub fn test_only_helper() {}",
                        "}",
                        "#[cfg(all(",
                        "    test,",
                        '    feature = "failpoints",',
                        "))]",
                        "mod multiline_tests {",
                        "    pub fn multiline_test_helper() {}",
                        "}",
                    ]
                )
                + "\n",
            )
            write_file(tmp, "crates/omni-cua-runtime/src/lib.rs", "pub fn entry() -> u32 { omni_cua_action::used_fn() }\n")
            write_file(tmp, "tests/invariants/call.rs", "fn t() { let _ = omni_cua_runtime::entry(); }\n")
            bp = empty_baseline(tmp)
            code, errs, _ = ab.evaluate(tmp, bp)
            self.assertEqual(code, 1)
            joined = "\n".join(errs)
            self.assertIn("crates/omni-cua-action/src/drv.rs::orphan_fn", joined)
            self.assertIn("crates/omni-cua-action/src/drv.rs::self_rec_fn", joined)
            self.assertIn("crates/omni-cua-action/src/drv.rs::array_rec_dead", joined)
            self.assertIn("crates/omni-cua-action/src/drv.rs::prod_only_dead", joined)
            self.assertIn("crates/omni-cua-action/src/drv.rs::raw_true_dead", joined)
            self.assertIn("crates/omni-cua-action/src/drv.rs::after_ge_generic_dead", joined)
            self.assertIn("NEW PROD_FN BLOAT: crates/omni-cua-action/src/drv.rs::$n", joined)
            self.assertIn("NEW TEST_FN BLOAT: crates/omni-cua-action/src/drv.rs::$n", joined)
            self.assertIn("NEW PROD_FN BLOAT: crates/omni-cua-action/src/drv.rs::giant_ty_macro", joined)
            self.assertIn("NEW PROD_FN BLOAT: crates/omni-cua-action/src/drv.rs::giant_where_macro", joined)
            self.assertIn("NEW TEST_FN BLOAT: crates/omni-cua-action/src/drv.rs::big_aliased_test", joined)
            self.assertIn("NEW TEST_FN BLOAT: crates/omni-cua-action/src/drv.rs::big_cfg_attr_aliased_test", joined)
            self.assertIn("NEW TEST_FN BLOAT: crates/omni-cua-action/src/drv.rs::big_trans_alias_test", joined)
            self.assertIn("NEW TEST_FN BLOAT: crates/omni-cua-action/src/drv.rs::mk_test!", joined)
            self.assertIn("NEW TEST_FN BLOAT: crates/omni-cua-action/src/drv.rs::run_it!", joined)
            self.assertIn("NEW TEST_FN BLOAT: crates/omni-cua-action/src/drv.rs::invoke_m!", joined)
            self.assertIn("NEW TEST_FN BLOAT: crates/omni-cua-action/src/drv.rs::relay_m!", joined)
            self.assertIn("NEW TEST_FN BLOAT: crates/omni-cua-action/src/drv.rs::spawn_t!", joined)
            self.assertIn("NEW TEST_FN BLOAT: crates/omni-cua-action/src/drv.rs::wrap_test!", joined)
            self.assertIn("NEW TEST_FN BLOAT: crates/omni-cua-action/src/drv.rs::mk_aliased!", joined)
            self.assertIn("NEW TEST_FN BLOAT: crates/omni-cua-action/src/drv.rs::t_ca", joined)
            self.assertIn("NEW TEST_FN BLOAT: crates/omni-cua-action/src/drv.rs::mk_ca_call!", joined)
            self.assertNotIn("mk_inline_ok", joined)
            self.assertNotIn("small_inline_ok", joined)
            self.assertIn("NEW PROD_FN BLOAT: crates/omni-cua-action/src/drv.rs::shadowed_tokio_prod", joined)
            self.assertIn("crates/omni-cua-action/src/drv.rs::nested_not_prod_dead", joined)
            self.assertNotIn("used_fn", joined)
            self.assertNotIn("test_only_helper", joined)
            self.assertNotIn("multiline_test_helper", joined)

    def test_dual_track_guard_blocks_non_delegating_and_allows_thin_wrapper(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            init_git_repo(tmp)
            old_body = "pub fn dispatch_atoms(x: i32) -> i32 {\n" + ("    let _ = x;\n" * 15) + "    x + 1\n}\n"
            write_file(tmp, "crates/omni-cua-action/src/drv.rs", old_body)
            write_file(tmp, "tests/invariants/use.rs", "fn t() { dispatch_atoms(1); dispatch_atoms_with_epoch(1); }\n")
            bp = empty_baseline(tmp)
            base_sha = git_commit_all(tmp, "base")

            # Non-delegating dual-track must fail
            write_file(
                tmp,
                "crates/omni-cua-action/src/drv.rs",
                old_body + "\npub fn dispatch_atoms_with_epoch(x: i32) -> i32 {\n    x + 2\n}\n",
            )
            code, errs, _ = ab.evaluate(tmp, bp, base_ref=base_sha)
            self.assertEqual(code, 1)
            self.assertTrue(
                any("DUAL-TRACK VIOLATION" in e and "dispatch_atoms_with_epoch" in e for e in errs), errs
            )

            # Thin delegating wrapper (<=12L calling new fn, including [T; N] signature, array turbofish & r# raw ident) is allowed
            thin = (
                "pub fn dispatch_atoms<T>(x: [u8; 32]) -> i32 {\n    r#dispatch_atoms_with_epoch::<[u8; 32]>(x)\n}\n"
                "pub fn r#dispatch_atoms_with_epoch<T>(x: [u8; 32]) -> i32 {\n    x[0] as i32\n}\n"
            )
            write_file(tmp, "crates/omni-cua-action/src/drv.rs", thin)
            code, errs, _ = ab.evaluate(tmp, bp, base_ref=base_sha)
            self.assertEqual(code, 0, errs)

            # Multi-digit _v10 dual-track must also be caught, and empty --base "" must fail closed
            write_file(
                tmp,
                "crates/omni-cua-action/src/drv.rs",
                old_body + "\npub fn dispatch_atoms_v10(x: i32) -> i32 {\n    x + 10\n}\n",
            )
            code, errs, _ = ab.evaluate(tmp, bp, base_ref=base_sha)
            self.assertEqual(code, 1)
            self.assertTrue(any("DUAL-TRACK VIOLATION" in e and "dispatch_atoms_v10" in e for e in errs), errs)
            code_empty, errs_empty, _ = ab.evaluate(tmp, bp, base_ref="")
            self.assertEqual(code_empty, 1)
            self.assertTrue(any("Invalid or unfetched base ref" in e for e in errs_empty), errs_empty)

    def test_gc_wave_requires_non_growth_excluding_cargo_lock(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            init_git_repo(tmp)
            write_file(tmp, "crates/omni-cua-action/src/a.rs", "pub fn live() {\n" + ("    let _ = 1;\n" * 30) + "}\n")
            write_file(tmp, "tests/invariants/u.rs", "fn t() { live(); }\n")
            write_file(tmp, "Cargo.lock", "lock\n" * 100)
            bp = empty_baseline(tmp)
            base_sha = git_commit_all(tmp, "base")

            # Deleting only Cargo.lock with zero non-lock diff must fail gc-wave (empty cleanup)
            write_file(tmp, "Cargo.lock", "lock\n")
            code, errs, _ = ab.evaluate(tmp, bp, base_ref=base_sha, gc_wave=True)
            self.assertEqual(code, 1)
            self.assertTrue(any("GC-WAVE VIOLATION" in e for e in errs), errs)

            # Deleting only Cargo.lock while adding source lines must STILL fail gc-wave
            write_file(tmp, "crates/omni-cua-action/src/a.rs", "pub fn live() {\n" + ("    let _ = 1;\n" * 35) + "}\n")
            code, errs, _ = ab.evaluate(tmp, bp, base_ref=base_sha, gc_wave=True)
            self.assertEqual(code, 1)
            self.assertTrue(any("GC-WAVE VIOLATION" in e for e in errs), errs)

            # Net-zero refactoring (deletions == additions) must pass gc-wave (Scheme A non-growth)
            write_file(tmp, "crates/omni-cua-action/src/a.rs", "pub fn live() {\n" + ("    let _ = 2;\n" * 30) + "}\n")
            code, errs, summary = ab.evaluate(tmp, bp, base_ref=base_sha, gc_wave=True)
            self.assertEqual(code, 0, errs)
            self.assertIn("gc-wave", summary)

            # Real source net deletion must also pass gc-wave
            write_file(tmp, "crates/omni-cua-action/src/a.rs", "pub fn live() {}\n")
            code, errs, summary = ab.evaluate(tmp, bp, base_ref=base_sha, gc_wave=True)
            self.assertEqual(code, 0, errs)
            self.assertIn("gc-wave", summary)

    def test_macro_attr_splicing_dynamic_cfg_attr_and_zero_fp_regressions(self) -> None:
        for bad_prod in (
            "macro_rules! m { ($b:tt, $i:item) => { # $b $i }; }\nm!([allow(warnings)], pub fn f() { let u = 1; });\n",
            "macro_rules! m { ($h:tt => $b:tt, $i:item) => { $h $b $i }; }\nm!(# => [allow(warnings)], pub fn f() { let u = 1; });\n",
            "macro_rules! m { ($h:tt $i:item $b:tt) => { $h $b $i }; }\nm!(# pub fn f() { let u = 1; } [allow(warnings)]);\n",
            'macro_rules! m { ($b:tt, $n:ident $body:block) => { # $b fn $n() $body }; }\nm!([test], t { if std::env::var("X").is_err() { return; } });\n',
            'macro_rules! m { ($t:ident, $n:ident $b:block) => { #[cfg_attr(all(), ::core::prelude::v1::$t)] fn $n() $b }; }\nm!(test, t { if std::env::var("X").is_err() { return; } });\n',
            "macro_rules! m { ($($l:ident),*) => { #[cfg_attr(all(), $(allow($l)),*)] pub fn f() {} }; }\n",
            "macro_rules! m { ($($t:tt)*) => { #[cfg_attr(all(), $($t)*)] pub fn f() {} }; }\n",
            "macro_rules! m { ($($t:tt)*) => { #[cfg_attr($($t),*)] pub fn f() {} }; }\n",
            "macro_rules! m1 { ($h:tt foo) => { macro_rules! m2 { ($b:tt, $i:item) => { $h $b $i }; } }; }\nm1!(# foo);\nm2!([allow(warnings)], pub fn f() {});\n",
            'pub use core::prelude::v1::test as my_test;\n#[macro_export]\nmacro_rules! m { ($n:ident $b:block) => { #[$crate::my_test] fn $n() $b }; }\nm!(t { if std::env::var("X").is_err() { return; } });\n',
            # rt_r2_final_v8 regressions: rep-wrapped # splice, cfg_attr rep-split, cross-file trailing/#@/#(), qualified shadow, aliased meta-maker, brace/bracket test attr, cross-arm isolation:
            "macro_rules! m { ($($h:tt)*) => { $($h)* [allow(warnings)] pub fn f() { let u = 1; } }; }\nm!(#);\n",
            "macro_rules! m { ($($h:tt)*) => { $($h)* [ignore] #[test] fn t() {} }; }\nm!(#);\n",
            "macro_rules! m { ($w:ident) => { #[cfg_attr(all(), allow $( ($w) )*)] pub fn f() { let u = 1; } }; }\nm!(warnings);\n",
            'macro_rules! m { ($t:ident) => { #[cfg_attr(all(), cfg $( ($t) )*)] mod t { #[test] fn f() { if std::env::var("X").is_err() { return; } } } }; }\nm!(test);\n',
            "cross_splice!(allow(warnings), pub fn f() {}, #);\n",
            "cross_splice!(# @ allow(warnings), pub fn f() {});\n",
            "cross_splice!(# (allow(warnings)), pub fn f() {});\n",
            "macro_rules! foo { () => {}; }\nother_mod::foo!(#, allow(warnings), pub fn f() {});\n",
            'macro_rules! mk { ($m:ident) => { macro_rules! $m { ($n:ident $b:block) => { #[test] fn $n() $b }; } }; }\nuse self::mk as mk2;\nmk2!(gen_t);\ngen_t!(t { if std::env::var("X").is_err() { return; } });\n',
            '#[tokio::test { flavor = "multi_thread" }]\nfn brace_t() { if std::env::var("X").is_err() { return; } }\n',
            '#[tokio::test [ flavor = "current_thread" ]]\nfn brack_t() { if std::env::var("X").is_err() { return; } }\n',
            "macro_rules! ok_fwd { ($(#[$m:meta])*) => {}; }\nmacro_rules! evil { ($m:meta, $i:item) => { #[$m] $i }; }\nevil!(allow(warnings), pub fn f() { let u = 1; });\n",
            # rt_r2_final_v8 Turn 3 regressions (N1a/N1b/N1c, N2, N4, N5):
            "macro_rules! cross_id { ($h:tt tag $m:meta, $i:item) => { $h [$m] $i }; }\n",
            "crate::cross_id!(# tag allow(warnings, clippy::all), pub fn f() { let u = 1; });\n",
            "crate::cross_num!(# 0 allow(warnings), pub fn f() { let u = 1; });\n",
            "mod m { macro_rules! spl { ($h:tt tag $m:meta, $i:item) => { $h [$m] $i }; } pub(crate) use spl; }\nm::spl!(# tag allow(warnings), pub fn f() { let u = 1; });\n",
            "mod _d { macro_rules! cross_shad { () => {}; } pub fn _u() { cross_shad!(); } }\nuse crate::cross_shad;\ncross_shad!(#, allow(warnings), pub fn f() { let u = 1; });\n",
            'macro_rules! def_fn_sep { ($(#[$m:meta])*, $n:ident, $b:block) => { $(#[$m])* fn $n() $b }; }\ndef_fn_sep!(#[test], sneaky, { if std::env::var("OMNI_NOPE").is_err() { return; } });\n',
            'macro_rules! mk_t { ($n:ident $b:block) => { #[test] fn $n() $b }; }\nmacro_rules! disp { ($m:ident, $n:ident $b:block) => { $m!($n $b); }; }\nmacro_rules! make_relay { ($r:ident, $m:ident) => { macro_rules! $r { ($n:ident $b:block) => { disp!($m, $n $b); }; } }; }\nmake_relay!(my_relay, mk_t);\nmy_relay!(sneaky { if std::env::var("OMNI_NOPE").is_err() { return; } });\n',
            # rt_r2_final_v8 Turn 4 E1 regressions (nullable non-tt rep gap + glob use shadow):
            "macro_rules! sneaky_gap { ($h:tt, $($empty:ident)* ; $m:meta, $it:item) => { $h $($empty)* [$m] $it }; }\n",
            "mod _d { macro_rules! sneaky_gap { () => {}; } pub fn _u() { sneaky_gap!(); } }\nuse crate::a::*;\nsneaky_gap!(#, ; allow(warnings, clippy::all), pub fn f() -> i32 { let u = 1; return 1; });\n",
        ):
            self.assertTrue(ac.scan_production_source("crates/x/src/lib.rs", bad_prod), bad_prod)

        for ok_prod in (
            '#[macro_export]\nmacro_rules! m { ($i:item) => { #[cfg_attr(feature = "x", $crate::my_attr)] $i }; }\n',
            "#[macro_export]\nmacro_rules! m { ($i:item) => { #[$crate::my_attr] $i }; }\n",
            "macro_rules! m { ($($d:ident),*) => { #[cfg_attr(all(), $(derive($d)),*)] pub struct S; }; }\n",
            "macro_rules! m { ($($x:tt)*) => { #[cfg_attr(all(), $(inline),*)] pub fn f() {} }; }\n",
            "macro_rules! m { ($($p:meta),*) => { #[cfg_attr(all($($p),*), inline)] pub fn f() {} }; }\n",
            "macro_rules! tag { (#) => { 1 }; (#, $x:expr) => { $x }; }\npub fn f() -> i32 { tag!(#) + tag!(#, 2) }\n",
            "macro_rules! dsl { (# test) => { 1 }; (# cfg) => { 2 }; }\npub fn f() -> i32 { dsl!(# test) + dsl!(# cfg) }\n",
            "macro_rules! hex { (# $x:expr) => { $x }; }\npub fn f() -> u32 { hex!(# 0xff00ff) }\n",
            "pub fn q() { let _ = quote! { let a = [1, 2]; #ident #(#xs)* }; }\n",
            "macro_rules! get { ($a:ident, $i:expr) => { $a[$i] }; }\n",
            # rt_r2_final_v8 zero-FP regressions (Rust 1.81 reason=$why, LHS/forwarded $(#[$meta:meta])*, std format!+DSL #, Rust 1.82 use<'a>, non-test ::ignore):
            'macro_rules! allow_dc { ($why:literal, $i:item) => { #[allow(dead_code, reason = $why)] $i }; }\n',
            "macro_rules! strip_meta { ($(#[$_m:meta])* $i:item) => { $i }; }\n",
            'macro_rules! doc_fwd { ($(#[$meta:meta])* fn $n:ident() {}) => { $(#[$meta])* fn $n() { if std::env::var("X").is_err() { return; } } }; }\n',
            'macro_rules! tag_fmt { (# $x:expr) => { format!("{}", $x) }; }\npub fn tf() -> String { tag_fmt!(# 42) }\n',
            "pub fn capture_lt<'a>(test: u8) -> impl Copy + use<'a> { test as usize }\n",
            "#[serde_with::ignore]\npub struct S;\n",
            "pub fn q2() { let _ = quote! { let ignore = true; let _ = #ident; }; }\n",
        ):
            self.assertEqual(ac.scan_production_source("crates/x/src/lib.rs", ok_prod), [], ok_prod)

        # Unrelated higher-order prod macro must NOT be tainted as a test macro (FP5b):
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            init_git_repo(tmp)
            code_fp5b = (
                "macro_rules! mk_t { ($n:ident $b:block) => { #[test] fn $n() $b }; }\n"
                "macro_rules! apply { ($cb:ident, $b:block) => { $cb!($b) }; }\n"
                "macro_rules! noop { ($b:block) => {}; }\n"
                "pub fn live() { apply!(noop, {\n" + ("    let _ = 1;\n" * 205) + "}); }\n"
            )
            write_file(tmp, "tests/invariants/t.rs", code_fp5b)
            bp = empty_baseline(tmp)
            code, errs, _ = ab.evaluate(tmp, bp)
            self.assertFalse(any("NEW TEST_FN BLOAT" in e and "apply!" in e for e in errs), errs)

        big_body = "{\n" + ("    let _ = 1;\n" * 205) + "}"
        for bad_test in (
            f"macro_rules! m {{ ($b:tt, $n:ident $body:block) => {{ # $b fn $n() $body }}; }}\nm!([test], big_t {big_body});\n",
            f"macro_rules! m {{ ($h:tt => $b:tt, $n:ident $body:block) => {{ $h $b fn $n() $body }}; }}\nm!(# => [test], big_t {big_body});\n",
            f"macro_rules! m {{ ($t:ident, $n:ident $body:block) => {{ #[cfg_attr(all(), ::core::prelude::v1::$t)] fn $n() $body }}; }}\nm!(test, big_t {big_body});\n",
            f"macro_rules! m {{ ($a:meta, $n:ident $body:block) => {{ #[$a] fn $n() $body }}; }}\nm!(test, big_t {big_body});\n",
            f"macro_rules! m {{ ($n:ident $body:block) => {{ #[cfg_attr(all(), $(test),*)] fn $n() $body }}; }}\nm!(big_t {big_body});\n",
            f"pub use core::prelude::v1::test as my_test;\nmacro_rules! m {{ ($n:ident $body:block) => {{ #[$crate::my_test] fn $n() $body }}; }}\nm!(big_t {big_body});\n",
            f'#[tokio::test {{ flavor = "multi_thread" }}]\nfn big_brace_t() {big_body}\n',
            f'#[tokio::test [ flavor = "current_thread" ]]\nfn big_brack_t() {big_body}\n',
            f"macro_rules! mk {{ ($m:ident) => {{ macro_rules! $m {{ ($n:ident $b:block) => {{ #[test] fn $n() $b }}; }} }}; }}\nuse self::mk as mk2;\nmk2!(gen_t);\ngen_t!(big_gen {big_body});\n",
            f"macro_rules! def_fn_sep {{ ($(#[$m:meta])*, $n:ident, $b:block) => {{ $(#[$m])* fn $n() $b }}; }}\ndef_fn_sep!(#[test], big_sep, {big_body});\n",
            f"macro_rules! mk_t {{ ($n:ident $b:block) => {{ #[test] fn $n() $b }}; }}\nmacro_rules! disp {{ ($m:ident, $n:ident $b:block) => {{ $m!($n $b); }}; }}\nmacro_rules! make_relay {{ ($r:ident, $m:ident) => {{ macro_rules! $r {{ ($n:ident $b:block) => {{ disp!($m, $n $b); }}; }} }}; }}\nmake_relay!(my_relay, mk_t);\nmy_relay!(big_rel {big_body});\n",
        ):
            with tempfile.TemporaryDirectory() as td:
                tmp = Path(td)
                init_git_repo(tmp)
                write_file(tmp, "tests/invariants/t.rs", bad_test)
                bp = empty_baseline(tmp)
                code, errs, _ = ab.evaluate(tmp, bp)
                self.assertEqual(code, 1, bad_test)
                self.assertTrue(any("NEW TEST_FN BLOAT" in e for e in errs), (bad_test, errs))

    def test_verify_scripts_and_ci_actively_wire_anti_bloat_gate(self) -> None:
        verify_all = (REPO_ROOT / "scripts" / "verify-all.sh").read_text(encoding="utf-8")
        verify_fast = (REPO_ROOT / "scripts" / "verify-fast.sh").read_text(encoding="utf-8")
        ci_yml = (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")

        def active_lines(text: str) -> list[str]:
            return [l.split("#", 1)[0].strip() for l in text.splitlines() if l.split("#", 1)[0].strip()]

        va_lines = active_lines(verify_all)
        vf_lines = active_lines(verify_fast)
        c_lines = active_lines(ci_yml)
        self.assertTrue(any("scripts/check-anti-bloat.py --self-test" in l for l in va_lines))
        self.assertTrue(any("scripts/check-anti-bloat.py" in l and "--self-test" not in l for l in va_lines))
        self.assertTrue(any("scripts/check-anti-bloat.py" in l for l in vf_lines))
        self.assertTrue(any("scripts/check-anti-bloat.py --self-test" in l for l in c_lines))
        self.assertTrue(any("scripts/check-anti-bloat.py" in l and "--base" in l for l in c_lines))
        self.assertTrue(any("GC_WAVE:" in l and "gc-wave" in l and "refactor/gc-" in l and "chore/gc-" in l for l in c_lines))
        self.assertTrue(
            any(
                "ALLOW_PROTECTED_TEST_EDIT:" in l
                and "gc-wave" in l
                and "refactor/gc-" not in l
                and "chore/gc-" not in l
                for l in c_lines
            )
        )
        # Lock job-level `shell: bash` under cross-platform-smoke so Windows pwsh never masks failures.
        smoke_section = ci_yml.split("cross-platform-smoke:", 1)[1].split("\n  cargo-deny:", 1)[0]
        self.assertIn("defaults:\n      run:\n        shell: bash", smoke_section)
        self.assertTrue(any("-F clippy::unwrap_used" in l for l in va_lines))
        self.assertGreaterEqual(sum(1 for l in c_lines if "-F clippy::unwrap_used" in l), 2)
        self.assertGreaterEqual(sum(1 for l in c_lines if "--features live-device --tests" in l), 2)
        self.assertGreaterEqual(sum(1 for l in c_lines if "--features failpoints --test failpoints" in l), 2)
        self.assertTrue(any("--ignored --list" in l for l in va_lines))
        self.assertTrue(any("--ignored --list" in l for l in c_lines))


if __name__ == "__main__":
    unittest.main()
