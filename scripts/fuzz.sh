#!/usr/bin/env bash
set -euo pipefail

# Nix puts stable cargo and rustc ahead of the rustup proxies, including in
# cargo-fuzz's child processes. Select the actual matching nightly binaries.
cargo=$(rustup which --toolchain nightly-2026-10-20 cargo)
export PATH="${cargo%/*}:$PATH"
export CARGO_TARGET_DIR="$PWD/fuzz/target"
target=$1
shift
features=()
case "$target" in
    volumes) features=(--features smartzip-archive) ;;
    zip) python3 fuzz/seed_zip.py ;;
esac
exec cargo fuzz run --dev "${features[@]}" "$target" -- "$@"
