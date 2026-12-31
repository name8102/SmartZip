# Build, package and install the native CLI and GUI (Linux/macOS).
[positional-arguments]
install profile="release" destination="":
    python3 scripts/install_desktop.py --profile "$1" --destination "$2"

# Install only the native GUI, using the platform's default application directory.
[positional-arguments]
install-gui profile="release" destination="":
    python3 scripts/install_desktop.py --gui-only --profile "$1" --destination "$2"

# Bundle existing native binaries and verify the runtime without installing.
[positional-arguments]
package-macos profile="release":
    python3 scripts/package-macos.py --profile "$1"

# Write the internal library dependency graph as DOT.
[positional-arguments]
modules package="smartzip-engine":
    mkdir -p target/quality
    cargo modules dependencies --lib --no-externs --no-sysroot -p "$1" > "target/quality/$1.dot"

# Rank by complexity only, without collecting coverage.
quick:
    scripts/crap-scan.sh --quick

# Collect LCOV and rank the selected package (use nix develop .#coverage).
[positional-arguments]
coverage package="smartzip-engine" suite="lib":
    scripts/crap-scan.sh --package "$1" --suite "$2"

# Preview mutations, or run a focused campaign with --re REGEX.
[positional-arguments]
mutants file="crates/smartzip-engine/src/payload/ranges.rs" *args="--list":
    file="$1"; shift; unset CARGO_TARGET_DIR CARGO_BUILD_BUILD_DIR; cargo mutants --file "$file" --output target/quality "$@"

# Run a bounded nightly fuzz session. Arguments after the target go to libFuzzer.
[positional-arguments]
fuzz target="zip" *args="-runs=1000":
    scripts/fuzz.sh "$@"

# Verify the same interval kernel used in production.
verify-ranges:
    verus --edition=2024 --crate-type=lib --no-cheating crates/smartzip-engine/src/payload/ranges.rs

# Build matching CLI/worker binaries and run native and SDK client contracts.
verify-native:
    scripts/verify-native.sh

# Run SDK contracts against an already packaged CLI and its own worker.
[positional-arguments]
verify-sdk binaries:
    scripts/verify-native.sh "$1"

# Require both deliberate SDK contract violations to fail their tests.
verify-sdk-mutants:
    scripts/verify-sdk-mutants.sh
