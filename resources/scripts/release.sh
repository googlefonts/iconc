#!/usr/bin/env bash
# See usage() for usage.

source "$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)/rel-common.sh"

usage() {
  cat <<'EOF'
Usage:
  # Release all changed workspace/root crates:
  ./resources/scripts/release.sh [-n|--dry-run]

  # Release one specific crate:
  ./resources/scripts/release.sh [-n|--dry-run] iconc

With -n/--dry-run, dry-runs 'cargo release publish' only and skips tag/push.
Must be run from an up-to-date main branch after bump-version.sh.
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

(( $# <= 1 )) || die_with_usage "Specify 0 (all) or 1 crate."

require_cargo_release

crate_args=(--workspace)
if (( $# == 1 )); then
  validate_crates "$1"
  crate_args=(-p "$1")
fi

cd "${REPO_ROOT}"

echo "Dry run (publish)..."
cargo release publish --allow-branch main --manifest-path "${MANIFEST_PATH}" "${crate_args[@]}"

if (( dry_run == 1 )); then
  echo "Dry run complete; skipped:"
  echo "  cargo release tag -x --allow-branch main --manifest-path \"${MANIFEST_PATH}\" ${crate_args[*]}"
  echo "  cargo release push -x --allow-branch main --manifest-path \"${MANIFEST_PATH}\" ${crate_args[*]}"
  exit 0
fi

>&2 echo "Doing the thing; ${COLOR_RED}PRESS CTRL+C if anything looks suspicious${TEXT_RESET}"

echo "Publish to crates.io"
cargo release publish -x --allow-branch main --manifest-path "${MANIFEST_PATH}" "${crate_args[@]}"
echo "Generate tags"
cargo release tag -x --allow-branch main --manifest-path "${MANIFEST_PATH}" "${crate_args[@]}"
echo "Pushing tag to remote"
cargo release push -x --allow-branch main --manifest-path "${MANIFEST_PATH}" "${crate_args[@]}"

echo
echo "NEXT STEPS"
echo "Create a release on GitHub for the pushed tag."
