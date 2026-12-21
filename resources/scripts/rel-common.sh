# Shared helpers for release scripts. Sourced by bump-version.sh and release.sh.

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "${SCRIPT_DIR}/../.." && pwd)"
MANIFEST_PATH="${REPO_ROOT}/Cargo.toml"

if [[ -t 2 ]] && command -v tput &>/dev/null; then
  TEXT_RESET="$(tput sgr0 2>/dev/null || true)"
  COLOR_RED="$(tput setaf 1 2>/dev/null || true)"
else
  TEXT_RESET=""
  COLOR_RED=""
fi

die() {
  >&2 printf '%s%s%s\n' "${COLOR_RED}" "$1" "${TEXT_RESET}"
  exit 1
}

die_with_usage() {
  >&2 printf '%s%s%s\n' "${COLOR_RED}" "$1" "${TEXT_RESET}"
  usage >&2
  exit 1
}

require_cargo_release() {
  command -v cargo &>/dev/null || die "cargo is required but was not found on PATH."
  cargo release --version &>/dev/null || die "cargo-release is required. Install it with: cargo install cargo-release"
  local refstorage
  refstorage="$(git -C "${REPO_ROOT}" config --get extensions.refstorage 2>/dev/null || true)"
  if [[ "${refstorage}" == "reftable" ]]; then
    die "cargo-release does not support Git reftable refs (extensions.refstorage=reftable). Run 'git refs migrate --ref-format=files' in ${REPO_ROOT} first."
  fi
}

# Prints all workspace/root package names defined in MANIFEST_PATH, one per line.
list_workspace_crates() {
  [[ -f "${MANIFEST_PATH}" ]] || die "Cargo.toml not found at ${MANIFEST_PATH}"
  local meta
  meta="$(cargo metadata --no-deps --format-version 1 --manifest-path "${MANIFEST_PATH}")"
  if command -v jq &>/dev/null; then
    printf '%s' "${meta}" | jq -r '.packages[].name'
  elif command -v python3 &>/dev/null; then
    printf '%s' "${meta}" | python3 -c 'import json, sys; print("\n".join(p["name"] for p in json.load(sys.stdin)["packages"]))'
  else
    die "Either jq or python3 is required to parse cargo metadata."
  fi
}

validate_crates() {
  local crates_output
  crates_output="$(list_workspace_crates)"
  local available=()
  local line
  while IFS= read -r line; do
    [[ -n "${line}" ]] && available+=("${line}")
  done <<< "${crates_output}"

  (( ${#available[@]} > 0 )) || die "No Cargo packages found in ${MANIFEST_PATH}"

  local crate known found
  for crate in "$@"; do
    found=0
    for known in "${available[@]}"; do
      if [[ "${crate}" == "${known}" ]]; then
        found=1
        break
      fi
    done
    if (( found == 0 )); then
      die_with_usage "Invalid crate: ${crate}. Available crate(s): ${available[*]}"
    fi
  done
}
