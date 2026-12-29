#!/usr/bin/env bash
# T0/T1 Fast Incremental Verification Loop (Dependency-Graph Impact Regression).
# Computes directly + transitively affected crates from git diff + cargo metadata,
# running fast fmt, targeted Clippy & unit tests, plus invariants/contracts and static gates.
set -euo pipefail

export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:$PATH"
export RUSTFLAGS="-D warnings"
export RUSTDOCFLAGS="-D warnings"

resolved=$(bash scripts/resolve-gate-base.sh --with-target "$@")
BASE_REF=${resolved%% *}
export GATE_TARGET="${resolved#* }"

echo "=== [Fast 1/5] Documentation and formatting checks ==="
python3 scripts/check_docs.py
cargo fmt --all -- --check

echo "=== [Fast 2/5] Dependency-graph affected crates ==="
AFFECTED=()
affected_crates=$(python3 scripts/affected-crates.py "$BASE_REF")
while IFS= read -r crate; do
  [[ -n "$crate" ]] && AFFECTED+=("$crate")
done <<< "$affected_crates"

if [[ "${#AFFECTED[@]}" -gt 0 ]]; then
  echo "Affected crates: ${AFFECTED[*]}"
  PKG_FLAGS=()
  for c in "${AFFECTED[@]}"; do
    PKG_FLAGS+=(-p "$c")
  done
  cargo clippy "${PKG_FLAGS[@]}" --all-targets -- -D warnings
  cargo test "${PKG_FLAGS[@]}" --lib --bins
else
  echo "No Rust production crates affected; skipping targeted crate clippy/unit tests."
fi

echo "=== [Fast 3/5] Protected invariants & golden contract locks ==="
cargo test -p omni-cua-harness-tests --test invariants
cargo test -p omni-cua-harness-tests --test contracts

echo "=== [Fast 4/5] Architectural boundaries & unified anti-bloat guard ==="
python3 scripts/check-arch-deps.py
python3 scripts/check-anti-bloat.py --base "$BASE_REF"

echo "=== [Fast 5/5] Anti-cheat & K0-K4 knowledge governance ==="
bash scripts/check-anti-cheat.sh
bash scripts/check-anti-cheat.sh "$BASE_REF"
bash scripts/check-knowledge-layers.sh
bash scripts/check-knowledge-layers.sh "$BASE_REF"

echo "=== FAST T0/T1 VERIFICATION PASSED ==="
