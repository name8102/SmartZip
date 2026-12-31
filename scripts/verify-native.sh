#!/usr/bin/env bash
# Check a prepared release against the SDK, or build and exercise all native targets.
set -euo pipefail
cd "$(dirname "$0")/.."
if (( $# )); then
    # The package must resolve its own worker and library without the dev shell.
    unset SMARTZIP_7Z_LIBRARY SMARTZIP_SEVENZIP_LIBRARY SMARTZIP_ARCHIVE_WORKER SMARTZIP_STREAM
    bin=$(cd "$1" && pwd -P)
    export SMARTZIP="$bin/smartzip"
    test -x "$SMARTZIP"
else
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
fi
cargo test --locked -p smartzip-sdk --all-features --tests -- --include-ignored
