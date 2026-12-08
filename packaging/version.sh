#!/bin/sh
# Prints the version of [workspace.package] in Cargo.toml, not of another table. Run it from the repository root.
# Usage: sh packaging/version.sh [deb|rpm|arch]
# With no argument, it prints the Cargo version, for example 0.1.0-pre.1. With an argument, it prints the version in the
# form of that package format. A pre-release must sort before its release (0.1.0) in each format:
#   deb, rpm  0.1.0~pre.1  (dpkg --compare-versions, rpm.vercmp: "~" sorts before the end of the string)
#   arch      0.1.0pre1    (vercmp: a letter after a number sorts before the end; pkgver cannot hold "-" or "~")
# A release (no "-") is the same in all formats.
set -eu
v=$(awk '/^\[/ { t = $0 } t == "[workspace.package]" && /^version *=/ { gsub(/.*= *"|".*/, ""); print; exit }' Cargo.toml)
[ -n "$v" ] || { echo "version.sh: no version in [workspace.package] of Cargo.toml" >&2; exit 1; }
base=${v%%-*}
pre=$(printf '%s' "${v#"$base"}" | sed 's/^-//')
case "${1:-}" in
    '') echo "$v" ;;
    deb | rpm) echo "$base${pre:+~$pre}" ;;
    arch) echo "$base$(printf '%s' "$pre" | tr -d '.')" ;;
    *) echo "version.sh: unknown format $1" >&2; exit 2 ;;
esac
