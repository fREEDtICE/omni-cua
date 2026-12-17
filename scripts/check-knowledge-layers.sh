#!/usr/bin/env bash
set -euo pipefail

# Knowledge Layer Governance Gate (K0-K4) for omni-cua
# Enforces docs/00-knowledge-governance.md:
#   1. Every Markdown file under docs/ (any depth) must declare valid closed YAML frontmatter:
#      layer: K0..K4 and authority: constitution|architecture|contract|implementation|reference
#      with exact layer<->authority pairing and canonical layer locks on core docs.
#   2. Prevent silent cross-layer co-modification (K0/K1/K2 + K3 in the same PR/change),
#      including downgrade-escape attempts (e.g. changing layer: K2 -> K3 in the same PR),
#      unless explicitly authorized via ALLOW_LAYER_COCHANGE=1 (or CI label allow-layer-cochange).

BASE_REF="${1:-}"

if [ -n "$BASE_REF" ]; then
  if ! git rev-parse --verify "${BASE_REF}^{commit}" >/dev/null 2>&1; then
    echo "[FAIL] Invalid or unfetched base ref: '$BASE_REF' (refusing fail-open)." >&2
    exit 1
  fi
fi

parse_frontmatter() {
  awk '
    { sub(/\r$/, "") }
    NR == 1 {
      if ($0 != "---") { bad_start = 1; exit 1 }
      in_fm = 1
      next
    }
    in_fm && $0 == "---" {
      closed = 1
      exit 0
    }
    in_fm && /^layer:[[:space:]]*/ {
      val = $0
      sub(/^layer:[[:space:]]*/, "", val)
      sub(/[[:space:]]*$/, "", val)
      layer = val
      layer_cnt++
      next
    }
    in_fm && /^authority:[[:space:]]*/ {
      val = $0
      sub(/^authority:[[:space:]]*/, "", val)
      sub(/[[:space:]]*$/, "", val)
      auth = val
      auth_cnt++
      next
    }
    END {
      if (bad_start || !in_fm) exit 1
      if (!closed) exit 2
      if (layer_cnt != 1 || auth_cnt != 1) exit 3
      print layer "|" auth
    }
  '
}

expected_authority_for_layer() {
  case "$1" in
    K0) echo "constitution" ;;
    K1) echo "architecture" ;;
    K2) echo "contract" ;;
    K3) echo "implementation" ;;
    K4) echo "reference" ;;
    *) echo "" ;;
  esac
}

canonical_layer_for_doc() {
  case "$1" in
    docs/00-*.md) echo "K0" ;;
    docs/01-*.md|docs/03-*.md) echo "K1" ;;
    docs/02-*.md) echo "K2" ;;
    docs/BACKLOG.md) echo "K4" ;;
    *) echo "" ;;
  esac
}

layer_rank() {
  case "$1" in
    K0) echo 0 ;;
    K1) echo 1 ;;
    K2) echo 2 ;;
    K3) echo 3 ;;
    K4) echo 4 ;;
    *) echo 9 ;;
  esac
}

pick_stronger_layer() {
  local a="$1"
  local b="$2"
  if [ -z "$a" ]; then echo "$b"; return; fi
  if [ -z "$b" ]; then echo "$a"; return; fi
  if [ "$(layer_rank "$a")" -le "$(layer_rank "$b")" ]; then
    echo "$a"
  else
    echo "$b"
  fi
}

# --- 1. Validate frontmatter across ALL Markdown files under docs/ ---
missing_frontmatter=0
while IFS= read -r doc; do
  [ -z "$doc" ] && continue
  if ! parsed="$(parse_frontmatter < "$doc")"; then
    echo "[FAIL] Invalid or unclosed YAML frontmatter in $doc (expected leading/closing '---' with unique 'layer' and 'authority')." >&2
    missing_frontmatter=1
    continue
  fi
  layer_val="${parsed%%|*}"
  auth_val="${parsed#*|}"
  expected_auth="$(expected_authority_for_layer "$layer_val")"
  if [ -z "$expected_auth" ]; then
    echo "[FAIL] Invalid 'layer: $layer_val' in $doc (expected K0..K4)." >&2
    missing_frontmatter=1
    continue
  fi
  if [ "$auth_val" != "$expected_auth" ]; then
    echo "[FAIL] Mismatched 'authority: $auth_val' for 'layer: $layer_val' in $doc (expected '$expected_auth')." >&2
    missing_frontmatter=1
    continue
  fi
  canonical="$(canonical_layer_for_doc "$doc")"
  if [ -n "$canonical" ] && [ "$layer_val" != "$canonical" ]; then
    echo "[FAIL] Canonical layer mismatch in $doc: declared '$layer_val', required '$canonical' per docs/00-knowledge-governance.md." >&2
    missing_frontmatter=1
  fi
done < <(find docs -type f -name '*.md' | sort)

if [ "$missing_frontmatter" -ne 0 ]; then
  echo "[FAIL] Knowledge layer metadata check failed. See docs/00-knowledge-governance.md." >&2
  exit 1
fi

# --- 2. Collect changed files (committed branch diff + staged + unstaged + untracked) ---
changed_files=""
if [ -n "$BASE_REF" ]; then
  changed_files="$(
    {
      git -c core.quotepath=false diff --no-renames --name-only "$BASE_REF"...HEAD
      git -c core.quotepath=false diff --no-renames --cached --name-only
      git -c core.quotepath=false diff --no-renames --name-only
      git -c core.quotepath=false ls-files --others --exclude-standard
    } | sort -u
  )"
  PRE_REF="$BASE_REF"
else
  changed_files="$(
    {
      git -c core.quotepath=false diff --no-renames --name-only HEAD
      git -c core.quotepath=false diff --no-renames --cached --name-only
      git -c core.quotepath=false ls-files --others --exclude-standard
    } | sort -u
  )"
  PRE_REF="HEAD"
fi

if [ -z "$changed_files" ]; then
  echo "[OK] Knowledge layer gate passed (no local/branch changes detected)."
  exit 0
fi

# --- 3. Classify changed files into K0-K4 (checking canonical, pre-change, and current layers) ---
classify_file() {
  local f="$1"
  case "$f" in
    AGENTS.md|CLAUDE.md)
      echo "K0"
      return
      ;;
    crates/omni-cua-protocol/*|contracts/*)
      echo "K2"
      return
      ;;
    docs/*.md|docs/*/*.md)
      local resolved=""
      local canonical
      canonical="$(canonical_layer_for_doc "$f")"
      resolved="$(pick_stronger_layer "$resolved" "$canonical")"

      if git cat-file -e "${PRE_REF}:${f}" 2>/dev/null; then
        local pre_parsed pre_lv
        if pre_parsed="$(git show "${PRE_REF}:${f}" | parse_frontmatter 2>/dev/null)"; then
          pre_lv="${pre_parsed%%|*}"
          if [ -n "$(expected_authority_for_layer "$pre_lv")" ]; then
            resolved="$(pick_stronger_layer "$resolved" "$pre_lv")"
          fi
        fi
      fi

      if [ -f "$f" ]; then
        local cur_parsed cur_lv
        if cur_parsed="$(parse_frontmatter < "$f" 2>/dev/null)"; then
          cur_lv="${cur_parsed%%|*}"
          if [ -n "$(expected_authority_for_layer "$cur_lv")" ]; then
            resolved="$(pick_stronger_layer "$resolved" "$cur_lv")"
          fi
        fi
      fi

      if [ -n "$resolved" ]; then
        echo "$resolved"
      else
        echo "K2"
      fi
      return
      ;;
    crates/*|tests/*|scripts/*|.agents/*|.github/*|.githooks/*|.cargo/*|Cargo.toml|Cargo.lock|clippy.toml|deny.toml|rust-toolchain.toml)
      echo "K3"
      return
      ;;
    *)
      echo "OTHER"
      return
      ;;
  esac
}

low_layer_files=()
impl_layer_files=()

while IFS= read -r f; do
  [ -z "$f" ] && continue
  layer="$(classify_file "$f")"
  case "$layer" in
    K0|K1|K2)
      low_layer_files+=("[$layer] $f")
      ;;
    K3)
      impl_layer_files+=("[$layer] $f")
      ;;
  esac
done <<< "$changed_files"

# --- 4. Enforce cross-layer governance ---
if [ "${#low_layer_files[@]}" -gt 0 ] && [ "${#impl_layer_files[@]}" -gt 0 ]; then
  if [ "${ALLOW_LAYER_COCHANGE:-0}" = "1" ]; then
    echo "[WARN] Cross-layer co-change explicitly authorized via ALLOW_LAYER_COCHANGE=1."
    exit 0
  fi

  echo "[FAIL] Cross-layer co-modification detected (K0/K1/K2 mixed with K3)!" >&2
  echo "       Per docs/00-knowledge-governance.md, K3 implementation changes must NOT" >&2
  echo "       silently mutate lower-layer specifications/contracts (K0-K2)." >&2
  echo "" >&2
  echo "  Lower-layer files (K0-K2):" >&2
  for item in "${low_layer_files[@]}"; do
    echo "    - $item" >&2
  done
  echo "  Implementation-layer files (K3):" >&2
  for item in "${impl_layer_files[@]}"; do
    echo "    - $item" >&2
  done
  echo "" >&2
  echo "  Resolution:" >&2
  echo "    1. Split into a dedicated lower-layer PR (merge K0-K2 first), then open the K3 PR; OR" >&2
  echo "    2. For maintainer-approved coordinated evolution, set ALLOW_LAYER_COCHANGE=1 (CI label: allow-layer-cochange)." >&2
  exit 1
fi

if [ "${#low_layer_files[@]}" -gt 0 ]; then
  echo "[OK] Pure lower-layer knowledge change detected (${#low_layer_files[@]} file(s))."
else
  echo "[OK] Knowledge layer gate passed (no K0-K2 reverse-mutation detected)."
fi
