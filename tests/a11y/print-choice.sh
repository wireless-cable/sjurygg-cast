#!/bin/sh
# MV-WEB-060 tool (REQ-WEB-060): "sjurygg-gtk --ask-queue --device ID --print-choice" on Xvfb. It is not in the
# gate. Run it from the repository root after "cargo build -p sjurygg-gtk":
#   sh tests/a11y/print-choice.sh [BIN] [DISPLAY-NUMBER]
# BIN is sjurygg-gtk (default target/debug/sjurygg-gtk), DISPLAY-NUMBER the Xvfb display (default 118). It uses a
# temporary HOME and a private session bus with session.conf, as run.sh. The fake daemon (fake.py) owns the daemon
# name. Each check prints "ok" or "FAIL"; the exit status is 1 when one check fails.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
bin=$(cd "$(dirname "${1:-target/debug/sjurygg-gtk}")" && pwd)/$(basename "${1:-target/debug/sjurygg-gtk}")
n=${2:-118}
t=$(mktemp -d)
Xvfb ":$n" -screen 0 1024x900x24 -nolisten tcp 2> /dev/null &
v=$!
trap 'kill $v; rm -rf "$t"' EXIT
sleep 1
mkdir -m 700 "$t/run"
mkdir "$t/home"
env -i PATH=/usr/bin:/bin HOME="$t/home" XDG_RUNTIME_DIR="$t/run" DISPLAY=":$n" GDK_BACKEND=x11 \
    ADW_DISABLE_PORTAL=1 GDK_DEBUG=no-portals GTK_A11Y=none LANG=en_US.UTF-8 \
    dbus-run-session --config-file="$here/session.conf" -- sh "$here/print-choice-inner.sh" "$bin" "$t" 2> "$t/err" ||
    { cat "$t/err" >&2; exit 1; }
