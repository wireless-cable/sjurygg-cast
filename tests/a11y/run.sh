#!/bin/sh
# MV-L10N-010 tool (REQ-L10N-010): the accessible names and the Tab order of the picker, the queue dialog, the
# player window and the preferences window (MV-SET-001). It is not in the gate. Run it from the repository root
# after "cargo build -p sjurygg-gtk":
#   sh tests/a11y/run.sh [BIN] [DISPLAY-NUMBER]
# BIN is sjurygg-gtk (default target/debug/sjurygg-gtk), DISPLAY-NUMBER the Xvfb display (default 117). With
# SHOTS=<folder>, each window also goes to <folder>/<window>.png (ImageMagick import).
# It needs Xvfb, dbus-run-session, at-spi2-core, python3-gobject with Atspi 2.0, libXtst. It uses a temporary HOME
# and a private session bus with session.conf: no service folders, so nothing on it can be D-Bus activated, also
# not an installed sjuryggd. The fake daemon (fake.py) owns the daemon name. inner.sh starts the AT-SPI bus
# launcher itself. Read the output: each "NONAME" line of a control is a gap, and the Tab lines must follow the
# visual order.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
bin=$(cd "$(dirname "${1:-target/debug/sjurygg-gtk}")" && pwd)/$(basename "${1:-target/debug/sjurygg-gtk}")
n=${2:-117}
t=$(mktemp -d)
Xvfb ":$n" -screen 0 1024x900x24 -nolisten tcp 2> /dev/null &
v=$!
trap 'kill $v; rm -rf "$t"' EXIT
sleep 1
mkdir -m 700 "$t/run"
mkdir "$t/home"
env -i PATH=/usr/bin:/bin HOME="$t/home" XDG_RUNTIME_DIR="$t/run" DISPLAY=":$n" GDK_BACKEND=x11 \
    ADW_DISABLE_PORTAL=1 GDK_DEBUG=no-portals LANG=en_US.UTF-8 SHOTS="${SHOTS:-}" \
    dbus-run-session --config-file="$here/session.conf" -- sh "$here/inner.sh" "$bin" "$t" 2> "$t/err" ||
    { cat "$t/err" >&2; exit 1; }
