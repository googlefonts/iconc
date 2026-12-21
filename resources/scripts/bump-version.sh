#!/usr/bin/env bash
# See usage() for usage.

source "$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)/rel-common.sh"

usage() {
  cat <<'EOF'
Usage:
  # In a single-crate repo, the crate name may be omitted:
  ./resources/scripts/bump-version.sh [-n|--dry-run] <bump>

  # Or specify one or more crate names explicitly:
  ./resources/scripts/bump-version.sh [-n|--dry-run] <crate1> [crate2 ...] <bump>
  ./resources/scripts/bump-version.sh iconc patch

bump is as defined by cargo release: major, minor, or patch.
EOF
}

dry_run=0
while (( $# > 0 )); do
  case "$1" in
    -n|--dry-run) dry_run=1; shift ;;
    -h|--help) usage; exit 0 ;;
    --) shift; break ;;
    -*) die_with_usage "Unknown option: $1" ;;
    *) break ;;
  esac
done

(( $# > 0 )) || die_with_usage "No arguments provided; specify a bump (major, minor, or patch)."

bump="${!#}"
[[ "${bump}" =~ ^(major|minor|patch)$ ]] || die_with_usage "Invalid bump '${bump}': must be major, minor, or patch."

require_cargo_release

crates=()
if (( $# == 1 )); then
  crates_output="$(list_workspace_crates)"
  while IFS= read -r line; do
    [[ -n "${line}" ]] && crates+=("${line}")
  done <<< "${crates_output}"
  if (( ${#crates[@]} == 0 )); then
    die "No Cargo packages found in ${MANIFEST_PATH}"
  elif (( ${#crates[@]} > 1 )); then
    die_with_usage "Multiple crates found (${crates[*]}): specify crate name(s) explicitly."
  fi
else
  crates=("${@:1:$(($# - 1))}")
  validate_crates "${crates[@]}"
fi

cd "${REPO_ROOT}"

exec_args=()
if (( dry_run == 0 )); then
  exec_args=(-x)
fi

for crate in "${crates[@]}"; do
  cargo release version "${bump}" -p "${crate}" --manifest-path "${MANIFEST_PATH}" --allow-branch '*' ${exec_args[@]+"${exec_args[@]}"}
done

if (( dry_run == 0 )); then
  echo
  echo "NEXT STEPS"
  echo "Commit these changes to a new branch, get the PR approved and merged, and switch to the up-to-date main branch before running release.sh."
fi
