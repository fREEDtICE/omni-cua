#!/usr/bin/env python3
"""Anti-God-File Modularity Guard with Bidirectional Debt Ledger (`scripts/known-large-files.txt`)."""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LEDGER_PATH = ROOT / "scripts/known-large-files.txt"

LIMITS = [
    ("prod_rust", 800),
    ("test_rust", 1200),
    ("script", 600),
]

MAX_LINES_RE = re.compile(r"\bmax_lines=(\d+)\b")


def classify_limit(rel_path: str) -> int | None:
    if rel_path.startswith("crates/") and "/src/" in rel_path and rel_path.endswith(".rs"):
        return 800
    if (
        (rel_path.startswith("tests/") or (rel_path.startswith("crates/") and "/tests/" in rel_path))
        and rel_path.endswith(".rs")
    ):
        return 1200
    if rel_path.startswith("scripts/") and (rel_path.endswith(".py") or rel_path.endswith(".sh")):
        return 600
    return None


def parse_ledger(text: str) -> dict[str, int]:
    ledger: dict[str, int] = {}
    for raw_line in text.splitlines():
        stripped = raw_line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        parts = stripped.split("#", 1)
        rel_path = parts[0].strip()
        comment = parts[1] if len(parts) > 1 else ""
        m = MAX_LINES_RE.search(comment)
        if not m:
            raise ValueError(
                f"Invalid ledger entry '{raw_line}': missing '# max_lines=<N> ...' annotation"
            )
        ledger[rel_path] = int(m.group(1))
    return ledger


def evaluate_sizes(file_counts: dict[str, int], ledger: dict[str, int]) -> list[str]:
    errors: list[str] = []
    for rel_path, lines in sorted(file_counts.items()):
        limit = classify_limit(rel_path)
        if limit is None:
            continue
        if lines > limit:
            if rel_path not in ledger:
                errors.append(
                    f"{rel_path}: {lines} lines exceeds limit {limit} "
                    f"(split into smaller modules or register explicit shrinking debt in scripts/known-large-files.txt)"
                )
            elif lines > ledger[rel_path]:
                errors.append(
                    f"{rel_path}: {lines} lines grew past ledger cap {ledger[rel_path]} "
                    f"(debt must shrink, never silently grow)"
                )

    for rel_path, cap in sorted(ledger.items()):
        limit = classify_limit(rel_path)
        if rel_path not in file_counts:
            errors.append(
                f"Stale ledger entry '{rel_path}': file no longer exists; remove it from scripts/known-large-files.txt"
            )
        elif limit is not None and file_counts[rel_path] <= limit:
            errors.append(
                f"Stale ledger entry '{rel_path}': {file_counts[rel_path]} lines is now <= limit {limit} "
                f"(cap was {cap}); remove it from scripts/known-large-files.txt"
            )

    return errors


def collect_repo_line_counts(root: Path) -> dict[str, int]:
    counts: dict[str, int] = {}
    for base in ("crates", "tests", "scripts"):
        base_dir = root / base
        if not base_dir.exists():
            continue
        for p in sorted(base_dir.rglob("*")):
            if not p.is_file():
                continue
            rel = p.relative_to(root).as_posix()
            if classify_limit(rel) is None:
                continue
            with p.open("r", encoding="utf-8") as fh:
                counts[rel] = sum(1 for _ in fh)
    return counts


def run_self_test() -> int:
    # 1. Clean repo passes.
    assert evaluate_sizes({"crates/a/src/lib.rs": 200, "scripts/x.py": 100}, {}) == []
    # 2. Unregistered oversized prod file fails.
    errs = evaluate_sizes({"crates/a/src/god.rs": 850}, {})
    assert len(errs) == 1 and "exceeds limit 800" in errs[0], errs
    # 3. Registered debt within cap passes.
    ledger = parse_ledger("crates/a/src/god.rs # max_lines=900 wave=1 reason=pending split\n")
    assert evaluate_sizes({"crates/a/src/god.rs": 850}, ledger) == []
    # 4. Registered debt that grows past cap fails.
    errs_grow = evaluate_sizes({"crates/a/src/god.rs": 901}, ledger)
    assert len(errs_grow) == 1 and "grew past ledger cap" in errs_grow[0], errs_grow
    # 5. Bidirectional lock: shrinking file below limit without removing ledger entry fails!
    errs_stale = evaluate_sizes({"crates/a/src/god.rs": 750}, ledger)
    assert len(errs_stale) == 1 and "Stale ledger entry" in errs_stale[0], errs_stale
    print("[FILE-SIZE SELF-TEST PASS] 5/5 bidirectional anti-god-file cases passed.")
    return 0


def main() -> int:
    if "--self-test" in sys.argv[1:]:
        return run_self_test()

    if not LEDGER_PATH.exists():
        print(f"[FILE-SIZE FAIL] Missing debt ledger: {LEDGER_PATH}", file=sys.stderr)
        return 1

    try:
        ledger = parse_ledger(LEDGER_PATH.read_text(encoding="utf-8"))
    except ValueError as err:
        print(f"[FILE-SIZE FAIL] {err}", file=sys.stderr)
        return 1

    counts = collect_repo_line_counts(ROOT)
    errors = evaluate_sizes(counts, ledger)
    if errors:
        for err in errors:
            print(f"[FILE-SIZE FAIL] {err}", file=sys.stderr)
        return 1

    print(
        f"[FILE-SIZE PASS] Audited {len(counts)} source/test/script files; "
        f"zero god-file violations ({len(ledger)} tracked debt entries)."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
