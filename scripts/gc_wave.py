"""GC accounting for the actual target and the independent main audit (§3.3)."""

import os
from pathlib import Path
import subprocess

INTEGRATION = "codex/runtime-agent-base"
REMOTE = f"refs/remotes/origin/{INTEGRATION}"


def integration_base(root: Path, base: str, merge_base) -> str | None:
    """Require both the intended target and its verified fork point, never a SHA alone."""
    event = os.environ.get("GITHUB_BASE_REF")
    if event or os.environ.get("GITHUB_EVENT_NAME", "").startswith("pull_request"):
        if event != INTEGRATION:
            return None
    elif base != REMOTE and os.environ.get("GATE_TARGET") != REMOTE:
        return None
    tip = remote_tip(root, REMOTE)
    fork = merge_base(root, tip) if tip else None
    return fork if base in (REMOTE, fork) else None


def remote_tip(root: Path, ref: str) -> str | None:
    result = subprocess.run(
        ["git", "show-ref", "--verify", "--hash", ref], cwd=root, capture_output=True, text=True
    )
    return result.stdout.strip() if result.returncode == 0 else None


def counts(root: Path, start: str, end: str | None = None) -> tuple[int, int]:
    """Use one numstat convention for both snapshots. Only the workspace has untracked files."""
    args = ["git", "diff", "--no-renames", "--numstat", "-z", start]
    if end:
        args.append(end)
    records = subprocess.check_output([*args, "--"], cwd=root).split(b"\0")
    additions = deletions = 0
    for record in filter(None, records):
        added, deleted, name = record.split(b"\t", 2)
        if name != b"Cargo.lock" and added != b"-" and deleted != b"-":
            additions += int(added)
            deletions += int(deleted)
    if not end:
        others = subprocess.check_output(["git", "ls-files", "-z", "--others", "--exclude-standard"], cwd=root)
        for name in filter(None, others.split(b"\0")):
            path = root / os.fsdecode(name)
            if name != b"Cargo.lock" and path.is_file():
                additions += len(path.read_text(encoding="utf-8", errors="replace").splitlines())
    return additions, deletions


def check_gc_wave(root: Path, merge_base: str, before: str | None = None) -> tuple[list[str], int, int]:
    additions, deletions = counts(root, merge_base)
    limit = 0
    if before:
        a, d = counts(root, merge_base, before)
        limit = a - d
        print(f"[GC-WAVE] main cumulative {limit:+d} -> {additions - deletions:+d} (base {merge_base})")

    errors = []
    if not before and additions == deletions == 0:
        errors.append("GC-WAVE VIOLATION: empty non-lock diff (+0 / -0); a GC Wave must perform real cleanup/compaction.")
    elif additions - deletions > limit:
        rule = f"main cumulative net <= {limit:+d}" if before else "deletions >= additions (net <= 0, excluding lock files)"
        errors.append(
            f"GC-WAVE VIOLATION: expected {rule}, got +{additions} / -{deletions} (net {additions - deletions:+d})."
        )
    return errors, additions, deletions
