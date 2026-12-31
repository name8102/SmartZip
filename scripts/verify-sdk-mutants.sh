#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
# Let cargo-mutants use its temporary checkout's target. Reusing the direnv
# target would make later cargo tests run mutated objects after a cache hit.
unset CARGO_TARGET_DIR CARGO_BUILD_BUILD_DIR
out=target/quality/sdk
cargo mutants --package smartzip-sdk --features client \
    --file 'crates/smartzip-sdk/src/{selection,client/control}.rs' \
    --re 'replace Archive::verify_selection .* with Ok|replace == with != in Session::acknowledge' \
    --cargo-test-arg=--lib --output "$out"
# A renamed function or an unbuildable mutant is not evidence of detection.
test "$(wc -l < "$out/mutants.out/caught.txt")" -eq 2
