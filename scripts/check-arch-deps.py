#!/usr/bin/env python3
"""Enforce omni-cua crate dependency and architectural isolation boundaries."""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

BANNED_GLOBALLY = {"openssl-sys", "openssl", "native-tls"}

# Pure K2 protocol crate MUST remain completely OS/network/async/GUI/engine-free.
BANNED_FOR_PROTOCOL = {
    "tokio",
    "async-trait",
    "reqwest",
    "hyper",
    "axum",
    "tonic",
    "sqlx",
    "core-graphics",
    "x11rb",
    "windows",
    "windows-sys",
    "omni-cua-capture",
    "omni-cua-action",
    "omni-cua-model",
    "omni-cua-runtime",
    "omni-cua-node-server",
}

# Independent platform-action layer MUST remain zero-capture and zero-model.
BANNED_FOR_ACTION = {
    "omni-cua-capture",
    "omni-cua-model",
    "omni-cua-runtime",
    "omni-cua-node-server",
    "reqwest",
    "axum",
    "tonic",
}

# Resident capture & L1 diff layer MUST remain zero-action and zero-model.
BANNED_FOR_CAPTURE = {
    "omni-cua-action",
    "omni-cua-model",
    "omni-cua-runtime",
    "omni-cua-node-server",
    "reqwest",
    "axum",
    "tonic",
}

# Thin model transport layer MUST remain zero-capture, zero-action, and zero OS GUI FFI.
BANNED_FOR_MODEL = {
    "omni-cua-capture",
    "omni-cua-action",
    "omni-cua-runtime",
    "omni-cua-node-server",
    "core-graphics",
    "x11rb",
    "windows",
    "windows-sys",
}


def transitive_deps(resolve_nodes: dict, root_id: str) -> set[str]:
    visited: set[str] = set()
    stack = [root_id]
    while stack:
        cur = stack.pop()
        if cur in visited:
            continue
        visited.add(cur)
        for dep in resolve_nodes.get(cur, {}).get("deps", []):
            stack.append(dep["pkg"])
    visited.discard(root_id)
    return visited


def check_boundary(
    name: str,
    banned: set[str],
    name_to_id: dict[str, str],
    pkgs: dict[str, str],
    resolve_nodes: dict,
    errors: list[str],
) -> None:
    pkg_id = name_to_id.get(name)
    if not pkg_id:
        errors.append(f"Missing expected workspace crate: {name}")
        return
    dep_names = {pkgs[d] for d in transitive_deps(resolve_nodes, pkg_id)}
    bad = sorted(dep_names & banned)
    if bad:
        errors.append(f"BOUNDARY VIOLATION: {name} transitively depends on {bad}")


def main() -> int:
    proc = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--all-features"],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=True,
    )
    meta = json.loads(proc.stdout)
    pkgs = {p["id"]: p["name"] for p in meta["packages"]}
    workspace_members = set(meta["workspace_members"])
    name_to_id = {p["name"]: p["id"] for p in meta["packages"] if p["id"] in workspace_members}
    resolve_nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}

    errors: list[str] = []

    found_global = sorted(set(pkgs.values()) & BANNED_GLOBALLY)
    if found_global:
        errors.append(f"GLOBAL BAN violated: found forbidden crates {found_global}")

    check_boundary("omni-cua-protocol", BANNED_FOR_PROTOCOL, name_to_id, pkgs, resolve_nodes, errors)
    check_boundary("omni-cua-action", BANNED_FOR_ACTION, name_to_id, pkgs, resolve_nodes, errors)
    check_boundary("omni-cua-capture", BANNED_FOR_CAPTURE, name_to_id, pkgs, resolve_nodes, errors)
    check_boundary("omni-cua-model", BANNED_FOR_MODEL, name_to_id, pkgs, resolve_nodes, errors)

    if errors:
        for err in errors:
            print(f"[ARCH-CHECK FAIL] {err}", file=sys.stderr)
        return 1

    print(
        "[ARCH-CHECK PASS] Zero openssl-sys/native-tls; omni-cua-protocol pure; "
        "action/capture/model isolation verified."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
