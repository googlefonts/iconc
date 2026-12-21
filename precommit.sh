#!/usr/bin/env bash
# Run local formatting, tests, lints, and doc generation.
# Extra arguments (e.g. --ignore-rust-version) are forwarded to cargo
# test, clippy, and doc.

set -euo pipefail

REPO_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
cd "${REPO_ROOT}"

cargo fmt --all
cargo test --all-targets --all-features "$@"
cargo test --all-targets --no-default-features "$@"
cargo test --doc --all-features "$@"
cargo clippy --all-features --all-targets "$@" -- -D warnings
cargo clippy --all-targets --no-default-features "$@" -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --all-features --document-private-items --no-deps "$@"
