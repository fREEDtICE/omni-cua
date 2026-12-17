#!/usr/bin/env python3
"""Compute directly and transitively affected workspace crates from git diff + cargo metadata.

Used by `scripts/verify-fast.sh` to implement T0/T1 dependency-graph impact regression.
"""

from __future__ import annotations

import json
import subprocess
import sys
from collections import defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def compute_affected(
    changed_paths: list[str],
    crate_dirs: dict[str, str],
    reverse_deps: dict[str, set[str]],
) -> list[str]:
    # Root Cargo.toml / Cargo.lock / clippy.toml changes affect every workspace crate.
    for path in changed_paths:
        if path in {"Cargo.toml", "Cargo.lock", "clippy.toml", "rust-toolchain.toml"}:
            return sorted(crate_dirs.keys())

    direct: set[str] = set()
    for path in changed_paths:
        for crate_name, crate_rel_dir in crate_dirs.items():
            prefix = crate_rel_dir.rstrip("/") + "/"
            if path == crate_rel_dir or path.startswith(prefix):
                direct.add(crate_name)

    # Transitive reverse closure: if crate A changed and B depends on A, B is also affected.
    affected: set[str] = set()
    stack = list(direct)
    while stack:
        cur = stack.pop()
        if cur in affected:
            continue
        affected.add(cur)
        for dependent in reverse_deps.get(cur, set()):
            if dependent not in affected:
                stack.append(dependent)

    return sorted(affected)


def git_changed_files(base_ref: str | None) -> list[str]:
    cmds: list[list[str]] = []
    if base_ref:
        cmds.append(["git", "-c", "core.quotepath=false", "diff", "--name-only", f"{base_ref}...HEAD"])
    cmds.extend(
        [
            ["git", "-c", "core.quotepath=false", "diff", "--name-only", "HEAD"],
            ["git", "-c", "core.quotepath=false", "diff", "--cached", "--name-only"],
            ["git", "-c", "core.quotepath=false", "ls-files", "--others", "--exclude-standard"],
        ]
    )
    changed: set[str] = set()
    for cmd in cmds:
        proc = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True)
        if proc.returncode == 0:
            for line in proc.stdout.splitlines():
                s = line.strip()
                if s:
                    changed.add(s)
    return sorted(changed)


def run_self_test() -> int:
    crate_dirs = {
        "omni-cua-protocol": "crates/omni-cua-protocol",
        "omni-cua-action": "crates/omni-cua-action",
        "omni-cua-runtime": "crates/omni-cua-runtime",
    }
    rev_deps = {
        "omni-cua-protocol": {"omni-cua-action", "omni-cua-runtime"},
        "omni-cua-action": {"omni-cua-runtime"},
        "omni-cua-runtime": set(),
    }
    assert compute_affected(["crates/omni-cua-action/src/lib.rs"], crate_dirs, rev_deps) == [
        "omni-cua-action",
        "omni-cua-runtime",
    ]
    assert compute_affected(["crates/omni-cua-protocol/src/atom.rs"], crate_dirs, rev_deps) == [
        "omni-cua-action",
        "omni-cua-protocol",
        "omni-cua-runtime",
    ]
    assert compute_affected(["docs/BACKLOG.md"], crate_dirs, rev_deps) == []
    assert compute_affected(["Cargo.toml"], crate_dirs, rev_deps) == sorted(crate_dirs.keys())
    print("[AFFECTED-CRATES SELF-TEST PASS] 4/4 dependency-graph closure cases passed.")
    return 0


def main() -> int:
    if "--self-test" in sys.argv[1:]:
        return run_self_test()

    base_ref = sys.argv[1] if len(sys.argv) > 1 else None
    proc = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps"],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=True,
    )
    meta = json.loads(proc.stdout)
    ws_ids = set(meta["workspace_members"])
    crate_dirs: dict[str, str] = {}
    ws_names: set[str] = set()
    for pkg in meta["packages"]:
        if pkg["id"] not in ws_ids:
            continue
        name = pkg["name"]
        ws_names.add(name)
        manifest_dir = Path(pkg["manifest_path"]).resolve().parent
        crate_dirs[name] = manifest_dir.relative_to(ROOT).as_posix()

    reverse_deps: dict[str, set[str]] = defaultdict(set)
    for pkg in meta["packages"]:
        if pkg["id"] not in ws_ids:
            continue
        src = pkg["name"]
        for dep in pkg.get("dependencies", []):
            dep_name = dep["name"]
            if dep_name in ws_names:
                reverse_deps[dep_name].add(src)

    changed = git_changed_files(base_ref)
    affected = compute_affected(changed, crate_dirs, reverse_deps)
    # Exclude test-only harness crate from unit-test list (handled separately by invariants/contracts).
    affected = [c for c in affected if c != "omni-cua-harness-tests"]
    for crate in affected:
        print(crate)
    return 0


if __name__ == "__main__":
    sys.exit(main())
