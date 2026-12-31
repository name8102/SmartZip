#!/usr/bin/env bash

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

MODE="coverage"
TOP="20"
OUT_DIR="${OUT_DIR:-$ROOT_DIR/target/crap}"
PACKAGE=""
SUITE="all"

usage() {
    cat <<'EOF'
Usage: scripts/crap-scan.sh [--quick] [--package NAME] [--suite lib|all|native:NAME] [--top N] [--out-dir DIR]

Runs cargo-crap with a workflow tuned for SmartZip investigation.

Defaults:
  - analyzes production code across the workspace
  - collects LLVM coverage first; any test failure stops the scan
  - writes LCOV to target/crap/smartzip-all.lcov

Options:
  --quick         Skip coverage collection and rank by complexity only
  --package NAME  Limit tests and analysis to a workspace member
  --suite SUITE   Run library tests, all tests or a named native test (including ignored)
  --top N         Show top N functions (default: 20)
  --out-dir DIR   Override output directory for LCOV/report artifacts
  -h, --help      Show this help

Examples:
  scripts/crap-scan.sh
  scripts/crap-scan.sh --quick --top 10
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --quick)
            MODE="quick"
            shift
            ;;
        --package)
            PACKAGE="${2:?missing value for --package}"
            shift 2
            ;;
        --suite)
            SUITE="${2:?missing value for --suite}"
            shift 2
            ;;
        --top)
            TOP="${2:?missing value for --top}"
            shift 2
            ;;
        --out-dir)
            OUT_DIR="${2:?missing value for --out-dir}"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "unknown argument: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

scope=(--workspace)
if [[ -n "$PACKAGE" ]]; then
    scope=(-p "$PACKAGE")
fi
test_args=()
case "$SUITE" in
    lib) tests=(--lib) ;;
    all) tests=() ;;
    native:?*)
        tests=(--test "${SUITE#native:}")
        test_args=(-- --include-ignored)
        ;;
    *) echo "unknown test suite: $SUITE" >&2; exit 2 ;;
esac

common_crap_args=(
    "${scope[@]}"
    --top "$TOP"
    --format human
)

echo "== SmartZip CRAP scan =="
echo "mode: $MODE"
echo "top:  $TOP"

if [[ "$MODE" == "quick" ]]; then
    cargo crap "${common_crap_args[@]}"
    exit 0
fi

if [[ "$SUITE" == native:* ]]; then
    : "${SMARTZIP_7Z_LIBRARY:?use the coverage shell with native 7-Zip}"
    cargo build --locked -p smartzip-archive --bin smartzip-archive-worker
    export SMARTZIP_ARCHIVE_WORKER="${CARGO_TARGET_DIR:-$PWD/target}/debug/smartzip-archive-worker"
fi

mkdir -p "$OUT_DIR"
LCOV_PATH="$OUT_DIR/${PACKAGE:-smartzip}-${SUITE/:/-}.lcov"
echo "== Collecting $SUITE coverage: $LCOV_PATH =="
sandbox=$(mktemp -d)
trap 'rm -rf "$sandbox"' EXIT
XDG_DATA_HOME="$sandbox/data" \
XDG_CONFIG_HOME="$sandbox/config" \
XDG_CACHE_HOME="$sandbox/cache" \
cargo llvm-cov "${scope[@]}" "${tests[@]}" --lcov --output-path "$LCOV_PATH" "${test_args[@]}"

cargo crap "${common_crap_args[@]}" --lcov "$LCOV_PATH"
