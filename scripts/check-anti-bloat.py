#!/usr/bin/env python3
"""Unified Mechanical Anti-Bloat Gate for omni-cua.

Replaces `scripts/check-file-size.py` and reuses `scripts/rust_lexer.py` + `scripts/rust_syntax.py` to enforce six
structural anti-bloat redlines with a tamper-proof `merge-base` bidirectional ratchet ledger:
  1. Hard char caps on AGENTS.md (<=5500), omni-cua-pr-gate/SKILL.md (<=8000), other SKILL.md (<=4000).
  2. Single-file line caps (prod Rust <=800L, test Rust <=1000L, scripts <=500L) with ratchet-down debt ceilings.
  3. Single-function line caps (test fn <=200L AND prod fn <=150L) with ratchet-down debt ceilings.
  4. Workspace-wide zero-caller `pub fn` detection in internal crates (stripping `pub use`,
     self-recursion, and `#[cfg(...test...)]` while keeping `#[cfg(not(test))]` scanned).
  5. Same-PR dual-track old/new implementation guard (--base <ref>).
  6. GC-Wave (Garbage Collection Wave) non-growth gate (--base <ref> --gc-wave / GC_WAVE=1) enforcing
     deletions >= additions (net <= 0) excluding `Cargo.lock`.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
from collections import Counter
from pathlib import Path

sys.dont_write_bytecode = True
_SCRIPTS_DIR = str(Path(__file__).resolve().parent)
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

from rust_lexer import IDENT_RE, PUB_USE_BLOCK_RE, norm_ident, strip_rust_comments  # noqa: E402
from rust_syntax import (  # noqa: E402
    body_calls_fn,
    extract_oversized_prod_fns,
    extract_oversized_tests,
    extract_prod_pub_fn_spans,
    find_block_end,
)

AGENTS_CHAR_CAP = 5500
PR_GATE_SKILL_CHAR_CAP = 8000
OTHER_SKILL_CHAR_CAP = 4000
PROD_RUST_FILE_LINE_CAP = 800
TEST_RUST_FILE_LINE_CAP = 1000
SCRIPT_FILE_LINE_CAP = 500
TEST_FN_LINE_CAP = 200
PROD_FN_LINE_CAP = 150
RATCHET_SLACK = 20

INTERNAL_CRATES = {
    "omni-cua-capture",
    "omni-cua-action",
    "omni-cua-model",
    "omni-cua-node-server",
    "omni-cua-runtime",
}
SKIP_PUB_FN_NAMES = {
    "main",
    "new",
    "default",
    "fmt",
    "from",
    "into",
    "try_from",
    "as_str",
    "into_inner",
    "is_empty",
    "len",
    "run",
}
DUAL_TRACK_SUFFIX_RE = re.compile(
    r"^([a-z][a-z0-9_]{2,})_(with_[a-z0-9_]+|v[1-9]\d*|new|old|detached|strict|atomic|safe|checked|honest|legacy|compat|next|alt|impl)$"
)
GENERATED_OR_LOCK_FILES = {"Cargo.lock"}


def list_repo_files(root: Path) -> list[str]:
    """List tracked + untracked (non-ignored) repository files relative to root."""
    out = subprocess.check_output(
        ["git", "-c", "core.quotepath=false", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        cwd=root,
    )
    return sorted({p for p in out.decode("utf-8", errors="replace").split("\0") if p and (root / p).is_file()})


def file_line_cap(rel: str) -> int | None:
    if rel.startswith("crates/") and "/src/" in rel and rel.endswith(".rs"):
        if rel.startswith("crates/omni-cua-harness-tests/"):
            return TEST_RUST_FILE_LINE_CAP
        return PROD_RUST_FILE_LINE_CAP
    if (rel.startswith("tests/") or (rel.startswith("crates/") and "/tests/" in rel)) and rel.endswith(".rs"):
        return TEST_RUST_FILE_LINE_CAP
    if rel.startswith("scripts/") and rel.endswith((".py", ".sh")):
        return SCRIPT_FILE_LINE_CAP
    return None


def scan_workspace(root: Path) -> dict:
    """Scan repository and compute all current anti-bloat metrics."""
    files = list_repo_files(root)
    doc_cap_violations: list[str] = []
    oversized_files: dict[str, int] = {}
    oversized_test_fns: dict[str, int] = {}
    oversized_prod_fns: dict[str, int] = {}
    cleaned_rs_text: dict[str, str] = {}
    ident_counts: Counter[str] = Counter()

    for rel in files:
        path = root / rel
        if rel == "AGENTS.md" or rel.endswith("/SKILL.md") or rel == "SKILL.md":
            chars = len(path.read_text(encoding="utf-8", errors="replace"))
            cap = (
                AGENTS_CHAR_CAP
                if rel == "AGENTS.md"
                else PR_GATE_SKILL_CHAR_CAP
                if rel == ".agents/skills/omni-cua-pr-gate/SKILL.md"
                else OTHER_SKILL_CHAR_CAP
            )
            if chars > cap:
                doc_cap_violations.append(
                    f"{rel}: {chars} chars exceeds hard cap {cap} (compress/purify instead of appending)"
                )

        cap = file_line_cap(rel)
        if cap is None:
            continue
        text = path.read_text(encoding="utf-8", errors="replace")
        n_lines = len(text.splitlines())
        if n_lines > cap:
            oversized_files[rel] = n_lines

        if rel.endswith(".rs"):
            clean = strip_rust_comments(text, mask_literals=True)
            clines = clean.splitlines()
            cleaned_rs_text[rel] = clean
            ident_counts.update(norm_ident(tok) for tok in IDENT_RE.findall(PUB_USE_BLOCK_RE.sub(" ", clean)))
            for key, span in extract_oversized_tests(rel, clines, TEST_FN_LINE_CAP):
                oversized_test_fns[key] = max(oversized_test_fns.get(key, 0), span)
            if rel.startswith("crates/") and "/src/" in rel and not rel.startswith("crates/omni-cua-harness-tests/"):
                for key, span in extract_oversized_prod_fns(rel, clines, PROD_FN_LINE_CAP):
                    oversized_prod_fns[key] = max(oversized_prod_fns.get(key, 0), span)

    zero_caller_pub_fns: list[str] = []
    prod_pub_fn_map: dict[str, list[tuple[str, int, int, int, int]]] = {}
    for rel, clean in sorted(cleaned_rs_text.items()):
        parts = rel.split("/")
        if len(parts) < 3 or parts[0] != "crates" or parts[1] not in INTERNAL_CRATES or parts[2] != "src":
            continue
        fns = extract_prod_pub_fn_spans(clean)
        prod_pub_fn_map[rel] = fns
        for name, _sl, _el, start_off, end_off in fns:
            if name in SKIP_PUB_FN_NAMES or name.startswith("$"):
                continue
            self_occ = sum(1 for tok in IDENT_RE.findall(clean[start_off:end_off]) if norm_ident(tok) == name)
            if ident_counts[name] <= self_occ:
                zero_caller_pub_fns.append(f"{rel}::{name}")

    return {
        "doc_cap_violations": doc_cap_violations,
        "oversized_files": dict(sorted(oversized_files.items())),
        "oversized_test_fns": dict(sorted(oversized_test_fns.items())),
        "oversized_prod_fns": dict(sorted(oversized_prod_fns.items())),
        "zero_caller_pub_fns": sorted(set(zero_caller_pub_fns)),
        "cleaned_rs_text": cleaned_rs_text,
        "prod_pub_fn_map": prod_pub_fn_map,
    }


def resolve_merge_base(root: Path, base_ref: str) -> str | None:
    if (
        subprocess.run(["git", "rev-parse", "--verify", f"{base_ref}^{{commit}}"], cwd=root, capture_output=True).returncode
        != 0
    ):
        return None
    mb = subprocess.run(["git", "merge-base", base_ref, "HEAD"], cwd=root, capture_output=True, text=True)
    return mb.stdout.strip() if mb.returncode == 0 and mb.stdout.strip() else None


def parse_baseline_json(raw: str, source_label: str) -> tuple[dict | None, list[str]]:
    """Parse and strictly validate baseline JSON schema/types (rejecting bool/non-positive int ceilings)."""
    try:
        data = json.loads(raw)
    except json.JSONDecodeError as exc:
        return None, [f"INVALID BASELINE ({source_label}): malformed JSON ({exc})"]
    if not isinstance(data, dict):
        return None, [f"INVALID BASELINE ({source_label}): top-level must be a JSON object"]
    errs: list[str] = []
    for map_field in ("oversized_files", "oversized_test_fns", "oversized_prod_fns"):
        val = data.get(map_field, {})
        if not isinstance(val, dict) or any(
            not isinstance(k, str) or isinstance(v, bool) or not isinstance(v, int) or v <= 0 for k, v in val.items()
        ):
            errs.append(f"INVALID BASELINE ({source_label}): '{map_field}' must map strings to positive integers")
    zlist = data.get("zero_caller_pub_fns", [])
    if not isinstance(zlist, list) or any(not isinstance(s, str) for s in zlist):
        errs.append(f"INVALID BASELINE ({source_label}): 'zero_caller_pub_fns' must be a list of strings")
    if errs:
        return None, errs
    return {
        "oversized_files": dict(data.get("oversized_files", {})),
        "oversized_test_fns": dict(data.get("oversized_test_fns", {})),
        "oversized_prod_fns": dict(data.get("oversized_prod_fns", {})),
        "zero_caller_pub_fns": list(data.get("zero_caller_pub_fns", [])),
    }, []


def check_baseline_ratchet(root: Path, merge_base: str, baseline_path: Path, cur: dict) -> list[str]:
    """Fail closed if the PR added debt entries or raised ceilings in anti-bloat-baseline.json vs merge_base."""
    try:
        rel = baseline_path.resolve().relative_to(root.resolve()).as_posix()
    except ValueError:
        rel = "scripts/anti-bloat-baseline.json"
    if subprocess.run(["git", "cat-file", "-e", f"{merge_base}:{rel}"], cwd=root, capture_output=True).returncode != 0:
        # Newly bootstrapped baseline file: refuse to seed any non-empty debt ledger on introduction.
        errs: list[str] = []
        for label, field in (
            ("FILE", "oversized_files"),
            ("TEST_FN", "oversized_test_fns"),
            ("PROD_FN", "oversized_prod_fns"),
        ):
            for k in sorted(cur[field]):
                errs.append(f"BASELINE TAMPER ({label}): {k} seeded into new {baseline_path.name} (start debt-free)")
        for sym in sorted(cur["zero_caller_pub_fns"]):
            errs.append(f"BASELINE TAMPER (ZERO-CALLER): {sym} seeded into new {baseline_path.name} (start debt-free)")
        return errs

    show = subprocess.run(["git", "show", f"{merge_base}:{rel}"], cwd=root, capture_output=True, text=True)
    if show.returncode != 0:
        return [f"INVALID BASELINE ({merge_base}:{rel}): unable to read merge-base ledger"]
    base, parse_errs = parse_baseline_json(show.stdout, f"{merge_base}:{rel}")
    if parse_errs or base is None:
        return parse_errs
    errs = []
    for label, field in (
        ("FILE", "oversized_files"),
        ("TEST_FN", "oversized_test_fns"),
        ("PROD_FN", "oversized_prod_fns"),
    ):
        for k, cur_val in sorted(cur[field].items()):
            if k not in base[field]:
                errs.append(f"BASELINE TAMPER ({label}): {k} newly added to {baseline_path.name} (ratchet-down only)")
            elif cur_val > base[field][k]:
                errs.append(
                    f"BASELINE TAMPER ({label}): {k} ceiling raised {base[field][k]}L -> {cur_val}L in {baseline_path.name}"
                )
    for sym in sorted(set(cur["zero_caller_pub_fns"]) - set(base["zero_caller_pub_fns"])):
        errs.append(f"BASELINE TAMPER (ZERO-CALLER): {sym} newly added to {baseline_path.name} (ratchet-down only)")
    return errs


def check_dual_track_diff(root: Path, merge_base: str, scan: dict) -> list[str]:
    """Block same-PR dual-track coexistence: newly added `pub fn <base>_<suffix>` alongside non-delegating `pub fn <base>`."""
    diff_out = subprocess.check_output(
        ["git", "-c", "core.quotepath=false", "diff", "--no-renames", "--name-only", merge_base, "--", "crates"],
        cwd=root,
        text=True,
    )
    untracked_out = subprocess.check_output(
        ["git", "-c", "core.quotepath=false", "ls-files", "--others", "--exclude-standard", "--", "crates"],
        cwd=root,
        text=True,
    )
    touched = sorted({p for p in (diff_out + "\n" + untracked_out).splitlines() if p.endswith(".rs")})
    crate_fns: dict[str, dict[str, list[tuple[str, int, int, int, int]]]] = {}
    for rel, fns in scan["prod_pub_fn_map"].items():
        bucket = crate_fns.setdefault(rel.split("/")[1], {})
        for name, sl, el, so, eo in fns:
            bucket.setdefault(name, []).append((rel, sl, el, so, eo))

    errors: list[str] = []
    for rel in touched:
        if rel not in scan["prod_pub_fn_map"]:
            continue
        crate = rel.split("/")[1]
        pre = subprocess.run(["git", "show", f"{merge_base}:{rel}"], cwd=root, capture_output=True, text=True)
        pre_fns = (
            {n for n, _, _, _, _ in extract_prod_pub_fn_spans(strip_rust_comments(pre.stdout, mask_literals=True))}
            if pre.returncode == 0
            else set()
        )
        cur_file_fns = {n for n, _, _, _, _ in scan["prod_pub_fn_map"][rel]}
        for new_name in sorted(cur_file_fns - pre_fns):
            m = DUAL_TRACK_SUFFIX_RE.match(new_name)
            if not m:
                continue
            base_name = m.group(1)
            for base_rel, b_start, b_end, b_so, b_eo in crate_fns.get(crate, {}).get(base_name, []):
                b_span = b_end - b_start + 1
                b_body = scan["cleaned_rs_text"][base_rel][b_so:b_eo]
                if not (b_span <= 12 and body_calls_fn(b_body, new_name)):
                    errors.append(
                        f"DUAL-TRACK VIOLATION in {rel}: newly added `pub fn {new_name}` coexists with "
                        f"non-delegating `pub fn {base_name}` ({base_rel}, {b_span}L). Replace/delete `{base_name}` in the same PR."
                    )
    return errors


def check_gc_wave(root: Path, merge_base: str) -> tuple[list[str], int, int]:
    """Verify deletions >= additions (net <= 0) across non-lock tracked + untracked files for GC Wave PRs."""
    numstat = subprocess.check_output(
        ["git", "-c", "core.quotepath=false", "diff", "--no-renames", "--numstat", merge_base],
        cwd=root,
        text=True,
    )
    additions = deletions = 0
    for line in numstat.splitlines():
        parts = line.split("\t")
        if len(parts) == 3 and parts[0] != "-" and parts[1] != "-" and parts[2] not in GENERATED_OR_LOCK_FILES:
            additions += int(parts[0])
            deletions += int(parts[1])

    untracked = (
        subprocess.check_output(
            ["git", "-c", "core.quotepath=false", "ls-files", "-z", "--others", "--exclude-standard"],
            cwd=root,
        )
        .decode("utf-8", errors="replace")
        .split("\0")
    )
    for rel in untracked:
        if rel and rel not in GENERATED_OR_LOCK_FILES and (root / rel).is_file():
            additions += len((root / rel).read_text(encoding="utf-8", errors="replace").splitlines())

    errs = []
    if additions == 0 and deletions == 0:
        errs.append("GC-WAVE VIOLATION: empty non-lock diff (+0 / -0); a GC Wave must perform real cleanup/compaction.")
    elif deletions < additions:
        errs.append(
            f"GC-WAVE VIOLATION: expected deletions >= additions (net <= 0, excluding lock files), "
            f"got +{additions} / -{deletions} (net {additions - deletions:+d})."
        )
    return errs, additions, deletions


def evaluate(
    root: Path, baseline_path: Path, base_ref: str | None = None, gc_wave: bool = False
) -> tuple[int, list[str], str]:
    """Run all anti-bloat gates against `root` and `baseline_path`."""
    merge_base: str | None = None
    if base_ref is not None:
        merge_base = resolve_merge_base(root, base_ref)
        if not merge_base:
            return 1, [f"Invalid or unfetched base ref: '{base_ref}' (refusing to fail-open)."], ""
    if not baseline_path.is_file():
        return 1, [f"Missing anti-bloat baseline ledger: {baseline_path}"], ""

    baseline, parse_errs = parse_baseline_json(baseline_path.read_text(encoding="utf-8"), baseline_path.name)
    if parse_errs or baseline is None:
        return 1, parse_errs, ""

    scan = scan_workspace(root)
    errors: list[str] = list(scan["doc_cap_violations"])
    if merge_base:
        errors.extend(check_baseline_ratchet(root, merge_base, baseline_path, baseline))

    def check_ceiling_map(label: str, cap_fn, current: dict[str, int], expected: dict[str, int]) -> None:
        for k, cur_val in sorted(current.items()):
            cap = cap_fn(k)
            if k not in expected:
                errors.append(
                    f"NEW {label} BLOAT: {k} is {cur_val}L (hard cap {cap}L; refactor/split instead of growing)"
                )
            elif cur_val > expected[k]:
                errors.append(
                    f"{label} CEILING GREW: {k} grew from frozen {expected[k]}L -> {cur_val}L (legacy items may NEVER grow even +1L)"
                )
            elif expected[k] - cur_val >= RATCHET_SLACK:
                errors.append(
                    f"STALE {label} CEILING: {k} shrank from {expected[k]}L -> {cur_val}L (lower ceiling in {baseline_path.name})"
                )
        for k in sorted(set(expected) - set(current)):
            errors.append(
                f"STALE {label} BASELINE: {k} is now <= {cap_fn(k)}L or removed (delete entry from {baseline_path.name})"
            )

    check_ceiling_map("FILE", file_line_cap, scan["oversized_files"], baseline["oversized_files"])
    check_ceiling_map("TEST_FN", lambda _: TEST_FN_LINE_CAP, scan["oversized_test_fns"], baseline["oversized_test_fns"])
    check_ceiling_map("PROD_FN", lambda _: PROD_FN_LINE_CAP, scan["oversized_prod_fns"], baseline["oversized_prod_fns"])

    cur_dead, exp_dead = set(scan["zero_caller_pub_fns"]), set(baseline["zero_caller_pub_fns"])
    for sym in sorted(cur_dead - exp_dead):
        errors.append(
            f"NEW ZERO-CALLER PUB FN: {sym} has 0 workspace callers (wire it up, tighten visibility, or delete it)"
        )
    for sym in sorted(exp_dead - cur_dead):
        errors.append(f"STALE ZERO-CALLER BASELINE: {sym} is resolved/deleted (remove from {baseline_path.name})")

    gc_summary = ""
    if merge_base:
        errors.extend(check_dual_track_diff(root, merge_base, scan))
        if gc_wave:
            gw_errs, a, d = check_gc_wave(root, merge_base)
            errors.extend(gw_errs)
            gc_summary = f"; gc-wave +{a}/-{d} (net {a - d:+d})"

    summary = (
        f"[ANTI-BLOAT PASS] AGENTS/SKILL char caps OK; "
        f"{len(scan['oversized_files'])} oversized files; "
        f"{len(scan['oversized_test_fns'])} oversized test fns; "
        f"{len(scan['oversized_prod_fns'])} oversized prod fns; "
        f"{len(scan['zero_caller_pub_fns'])} zero-caller pub fns{gc_summary}."
    )
    return (1 if errors else 0), errors, summary


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="omni-cua Unified Mechanical Anti-Bloat Gate")
    parser.add_argument("--base", default=None, help="Git base ref for dual-track, ratchet & gc-wave checks")
    parser.add_argument("--gc-wave", action="store_true", help="Require net non-growth vs --base and origin/main")
    parser.add_argument("--write-baseline", action="store_true", help="Regenerate scripts/anti-bloat-baseline.json")
    parser.add_argument("--self-test", action="store_true", help="Run tests/contracts/anti_bloat_test.py")
    args = parser.parse_args(argv)

    root = Path(__file__).resolve().parent.parent
    if args.self_test:
        env = dict(os.environ)
        env["PYTHONPATH"] = str(root) + (os.pathsep + env["PYTHONPATH"] if env.get("PYTHONPATH") else "")
        return subprocess.call(
            [sys.executable, "-B", str(root / "tests" / "contracts" / "anti_bloat_test.py"), "-v"],
            cwd=root,
            env=env,
        )

    baseline_path = root / "scripts" / "anti-bloat-baseline.json"
    if args.write_baseline:
        scan = scan_workspace(root)
        payload = {
            "caps": {
                "agents_md_chars": AGENTS_CHAR_CAP,
                "pr_gate_skill_chars": PR_GATE_SKILL_CHAR_CAP,
                "other_skill_chars": OTHER_SKILL_CHAR_CAP,
                "prod_rust_file_lines": PROD_RUST_FILE_LINE_CAP,
                "test_rust_file_lines": TEST_RUST_FILE_LINE_CAP,
                "script_file_lines": SCRIPT_FILE_LINE_CAP,
                "test_fn_lines": TEST_FN_LINE_CAP,
                "prod_fn_lines": PROD_FN_LINE_CAP,
            },
            "oversized_files": scan["oversized_files"],
            "oversized_test_fns": scan["oversized_test_fns"],
            "oversized_prod_fns": scan["oversized_prod_fns"],
            "zero_caller_pub_fns": scan["zero_caller_pub_fns"],
        }
        baseline_path.write_text(json.dumps(payload, indent=2, sort_keys=False) + "\n", encoding="utf-8")
        print(f"Wrote {baseline_path}")
        return 0

    gc_wave = args.gc_wave or os.environ.get("GC_WAVE") == "1"
    if gc_wave and not args.base:
        print("[ANTI-BLOAT FAIL] --gc-wave / GC_WAVE=1 requires --base <ref>.", file=sys.stderr)
        return 1

    bases = [args.base]
    docs_status = 0
    if gc_wave:
        # Engineering harness §3.3 also requires non-growth against main, even for stacked PRs.
        main_ref = subprocess.run(
            ["git", "show-ref", "--verify", "--hash", "refs/remotes/origin/main"],
            cwd=root, capture_output=True, text=True,
        )
        if main_ref.returncode != 0:
            print("[ANTI-BLOAT FAIL] GC Wave requires fetched origin/main.", file=sys.stderr)
            return 1
        main_sha = main_ref.stdout.strip()
        if args.base in ("origin/main", "refs/remotes/origin/main", main_sha):
            bases = [main_sha]
        else:
            bases.append(main_sha)
        # Link reachability depends on the working tree, not on either comparison base.
        docs_status = subprocess.call([sys.executable, str(root / "scripts/check_docs.py"), "--review"], cwd=root)
    for base in bases:
        if gc_wave:
            print(f"[GC-WAVE] Checking {base}")
        code, errors, summary = evaluate(root, baseline_path, base_ref=base, gc_wave=gc_wave)
        if code != 0:
            for e in errors:
                print(f"[ANTI-BLOAT FAIL] {e}", file=sys.stderr)
            return 1
        print(summary)
    return int(docs_status != 0)


if __name__ == "__main__":
    sys.exit(main())
