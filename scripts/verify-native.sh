#!/usr/bin/env bash
# Requires the official library, but never an installed SmartZip or a GUI session.
set -euo pipefail
cd "$(dirname "$0")/.."
: "${SMARTZIP_7Z_LIBRARY:?set SMARTZIP_7Z_LIBRARY to the native 7-Zip library}"
test -f "$SMARTZIP_7Z_LIBRARY"
export SMARTZIP_SEVENZIP_LIBRARY="$SMARTZIP_7Z_LIBRARY"

cargo build --locked -p smartzip-cli -p smartzip-archive --bins
bin=$(cd "${CARGO_TARGET_DIR:-target}/debug" && pwd -P)
export SMARTZIP="$bin/smartzip"
export SMARTZIP_ARCHIVE_WORKER="$bin/smartzip-archive-worker"
export SMARTZIP_STREAM="$bin/smartzip-stream"

cargo test --locked -p smartzip-sevenzip --test native official_library_contract -- --ignored
cargo test --locked -p smartzip-archive --test member_read --test name_catalog --test authorized_parts -- --ignored
cargo test --locked -p smartzip-engine --test planning -- --ignored
cargo test --locked -p smartzip-cli --tests -- --ignored
cargo test --locked -p smartzip-sdk --all-features --tests -- --include-ignored
