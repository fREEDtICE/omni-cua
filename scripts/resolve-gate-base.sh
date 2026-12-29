#!/usr/bin/env bash
# Print the merge base for the target branch. Diagnostics go to stderr.
set -euo pipefail

fail() {
  echo "[GATE BASE] $*" >&2
  exit 1
}

with_target=false
if [[ "${1:-}" == --with-target ]]; then
  with_target=true
  shift
fi
[[ $# -le 1 ]] || fail "Expected at most one target ref."
if [[ -n "${GITHUB_BASE_REF:-}" ]]; then
  # The event SHA pins the target even if the branch advances during checkout.
  target="refs/remotes/origin/$GITHUB_BASE_REF"
  git check-ref-format "$target" || fail "Invalid PR target: $GITHUB_BASE_REF"
  ref="${PR_BASE_SHA:-$target}"
elif [[ "${GITHUB_EVENT_NAME:-}" == pull_request* ]]; then
  fail "Missing GITHUB_BASE_REF for a pull request."
elif [[ $# -eq 1 || -n "${BASE_REF:-}" ]]; then
  # Preserve explicit Git refs and commit IDs accepted by verify-fast.sh.
  ref="${1-${BASE_REF:-}}"
  if [[ "$ref" == origin/* ]]; then
    ref="refs/remotes/$ref"
  fi
  target="$ref"
else
  # A topic's upstream is usually its own push destination, not its PR base.
  branch=$(git branch --show-current)
  name=""
  if [[ -n "$branch" ]]; then
    name=$(git config --get "branch.$branch.gh-merge-base") || [[ $? == 1 ]]
  fi
  target="refs/remotes/origin/${name:-main}"
  git check-ref-format "$target" || fail "Invalid configured target: $name"
  ref="$target"
fi

[[ -n "$ref" && "$ref" != -* ]] || fail "Expected a non-empty Git ref."
if [[ "$ref" == refs/remotes/* ]]; then
  # Git's short-name lookup prefers a local branch named e.g. 'origin/main'.
  tip=$(git show-ref --verify --hash "$ref" 2>/dev/null) ||
    fail "Cannot resolve $ref. Fetch the target or specify BASE_REF=origin/<target>."
else
  tip=$(git rev-parse --verify --quiet --end-of-options "$ref^{commit}") ||
    fail "Cannot resolve $ref to a commit."
fi
base=$(git merge-base "$tip" HEAD) ||
  fail "No common ancestor with $target. Check the target and fetch full history."
echo "[GATE BASE] ${target#refs/remotes/} at $tip, merge base $base" >&2
if [[ "$with_target" == true ]]; then
  echo "$base $target"
else
  echo "$base"
fi
