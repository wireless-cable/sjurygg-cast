#!/bin/sh
# Makes sjurygg-<version>-<arch>.tar.gz (REQ-PKG-004) from the binaries in $1 (default target/release) and the
# integration files. Run it from the repository root after "cargo build --release".
# For a published tarball, build without the paths of your home folder in the binaries (crate sources, cxx-qt headers):
#   RUSTFLAGS="--remap-path-prefix=$HOME=~" CFLAGS="-ffile-prefix-map=$HOME=~" CXXFLAGS="-ffile-prefix-map=$HOME=~" \
#       cargo build --release
# Then this must print nothing: cd target/release && grep -lF "$HOME" sjuryggd sjurygg sjurygg-gtk sjurygg-qt
set -eu
bins="${1:-target/release}"
version=$(sh packaging/version.sh)
name="sjurygg-$version-$(uname -m)"
out="${2:-.}"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/$name/bin"
for b in sjuryggd sjurygg sjurygg-gtk sjurygg-qt; do
    cp "$bins/$b" "$stage/$name/bin/"
done
cp packaging/install.sh LICENSE COPYRIGHT THIRD-PARTY-LICENSES "$stage/$name/"
sh packaging/share.sh "$stage/$name/share"
# GNU tar: no user or group names of this machine in the tarball.
tar -C "$stage" --owner=0 --group=0 --numeric-owner -czf "$out/$name.tar.gz" "$name"
echo "$out/$name.tar.gz"
