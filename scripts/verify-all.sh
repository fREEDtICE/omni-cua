#!/usr/bin/env bash
# T2 Full Pre-PR Mechanical Gate for omni-cua (zero warnings, zero fake-green).
set -euo pipefail

export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:$PATH"
export RUSTFLAGS="-D warnings"
export RUSTDOCFLAGS="-D warnings"

resolved=$(bash scripts/resolve-gate-base.sh --with-target "$@")
BASE_REF=${resolved%% *}
export GATE_TARGET="${resolved#* }"

echo "=== [1/11] Documentation and formatting checks ==="
python3 scripts/test_check_docs.py
python3 scripts/check_docs.py
cargo fmt --all -- --check

echo "=== [2/11] Strict Clippy & Cargo Manifest Lints (default + feature matrix + prod -F forbid) ==="
PROD_FORBID_LINTS=(
  -F clippy::unwrap_used -F clippy::expect_used -F clippy::panic -F clippy::todo
  -F clippy::unimplemented -F clippy::dbg_macro -F clippy::undocumented_unsafe_blocks
  -F clippy::await_holding_lock
)
cargo clippy --workspace --lib --bins -- -D warnings "${PROD_FORBID_LINTS[@]}"
cargo clippy --workspace --lib --bins --features failpoints -- -D warnings "${PROD_FORBID_LINTS[@]}"
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p omni-cua-harness-tests --features failpoints --all-targets -- -D warnings
cargo clippy -p omni-cua-harness-tests --features live-device --tests -- -D warnings
cargo clippy -p omni-cua-harness-tests --features live-device,live-model --tests -- -D warnings
cargo clippy -p omni-cua-harness-tests --features user-e2e --tests -- -D warnings
if [[ "$(uname -s)" == Darwin ]]; then
  swiftc -typecheck tests/acceptance/ActionCanvas.swift
  swiftc -typecheck tests/acceptance/ObserveApp.swift
fi
cargo clippy -p omni-cua-harness-tests --features live-model --tests -- -D warnings
cargo clippy -p omni-cua-harness-tests --features live-model --example probe_tools -- -D warnings
cargo test -p omni-cua-harness-tests --features live-model --example probe_tools

echo "=== [3/11] Architectural dependency boundaries, affected-crates & unified anti-bloat guard ==="
python3 scripts/check-arch-deps.py
python3 scripts/affected-crates.py --self-test
python3 scripts/test_gate_base.py
python3 scripts/test_e2e_attribution.py
python3 scripts/test_managed_trace.py
python3 scripts/check-anti-bloat.py --self-test
python3 scripts/check-anti-bloat.py --base "$BASE_REF"

echo "=== [4/11] Dependency & license policy check (cargo-deny) ==="
if ! command -v cargo-deny >/dev/null 2>&1; then
  echo "[FAIL] cargo-deny is not installed. Install via 'brew install cargo-deny' or 'cargo install --locked cargo-deny'." >&2
  exit 1
fi
cargo deny --all-features check bans sources licenses

echo "=== [5/11] Unit tests (lib + bins) & compile_fail doctests ==="
cargo test --workspace --lib --bins
cargo test --workspace --doc

echo "=== [6/11] Build real workspace binaries for black-box acceptance ==="
cargo build -p omni-cua-runtime -p omni-cua-node-server

echo "=== [7/11] Protected invariants, golden contracts, default failpoints & black-box acceptance ==="
cargo test -p omni-cua-harness-tests --no-run
cargo test -p omni-cua-harness-tests --test invariants
cargo test -p omni-cua-harness-tests --test contracts
cargo test -p omni-cua-harness-tests --test failpoints
cargo test -p omni-cua-harness-tests --test acceptance_blackbox

echo "=== [8/11] Deterministic Failpoints injection suite (--features failpoints) & macro-expanded zero-#[ignore] lock ==="
cargo test -p omni-cua-harness-tests --features failpoints --test failpoints -- --test-threads=1
for feat_args in "" "--features failpoints"; do
  ignored_tests="$(cargo test --workspace --all-targets ${feat_args} -- --ignored --list | grep -E ': test$' || true)"
  if [[ -n "${ignored_tests}" ]]; then
    echo "[FAIL] Macro-expanded #[ignore] tests detected (${feat_args:-default}):" >&2
    echo "${ignored_tests}" >&2
    exit 1
  fi
done

echo "=== [9/11] Default Release build (zero failpoints overhead) ==="
cargo build --release -p omni-cua-runtime -p omni-cua-node-server

echo "=== [10/11] Upgraded Anti-cheat & static guardrail scan (self-test + working tree + branch diff) ==="
bash scripts/check-anti-cheat.sh --self-test
bash scripts/check-anti-cheat.sh "$BASE_REF"
bash scripts/check-anti-cheat.sh

echo "=== [11/11] Knowledge layer governance gate (K0-K4 metadata & cross-layer co-change guard) ==="
bash scripts/check-knowledge-layers.sh "$BASE_REF"
bash scripts/check-knowledge-layers.sh

echo "=== ALL T2 HARNESS GATES PASSED ==="
