#!/bin/sh
# Writes THIRD-PARTY-LICENSES with cargo-about 0.9.3, from about.toml and about.hbs. It needs the network: some
# licence texts come from the repositories of the crates (about.toml).
#   sh tools/third-party-licenses.sh            write the file
#   sh tools/third-party-licenses.sh --check    fail when the file is not the same as a new output
# Without cargo-about, --check prints a notice and passes. Install it with:
#   cargo install --locked cargo-about --version 0.9.3 --features cli
set -eu
cd "$(dirname "$0")/.."
if ! cargo about --version > /dev/null 2>&1; then
    [ "${1:-}" = --check ] || { echo "third-party-licenses: cargo-about is not installed" >&2; exit 1; }
    echo "::notice::THIRD-PARTY-LICENSES check skipped: cargo-about is not installed"
    exit 0
fi
out=THIRD-PARTY-LICENSES
if [ "${1:-}" = --check ]; then
    out=$(mktemp)
    trap 'rm -f "$out"' EXIT
fi
cargo about generate --locked --workspace --fail -o "$out" about.hbs
if [ "$out" != THIRD-PARTY-LICENSES ] && ! diff -u THIRD-PARTY-LICENSES "$out"; then
    echo "third-party-licenses: THIRD-PARTY-LICENSES is old. Run: sh tools/third-party-licenses.sh" >&2
    exit 1
fi
