#!/bin/sh
# Makes the screenshots of the README in docs/images. It is not in the gate. Run it from the repository root after
# "cargo build -p sjurygg-gtk -p sjurygg-qt":
#   sh tests/shots/run.sh [OUT-FOLDER] [DISPLAY-NUMBER]
# OUT-FOLDER defaults to docs/images, DISPLAY-NUMBER (the Xvfb display) to 118. The windows talk to the fake daemon of
# tests/a11y/fake.py on a private bus (tests/a11y/session.conf): three test devices and one playing queue, no real
# daemon and no receiver. It uses a temporary HOME. It needs Xvfb, dbus-run-session, python3-gobject and ImageMagick
# (import, convert). The menu shot also needs nautilus with nautilus-python, and bwrap.
set -eu
if [ "${1:-}" = --inner ]; then
    # Part 2: in dbus-run-session on the Xvfb display. Each window is alone on a black screen with no window manager;
    # "-trim" cuts the black border off.
    out=$2
    python3 -I tests/a11y/fake.py "$HOME/log" &
    f=$!
    sleep 1
    shot() { # NAME SECONDS PROGRAM ARGS...
        name=$1
        wait_s=$2
        shift 2
        "$@" &
        p=$!
        sleep "$wait_s"
        import -window root "$HOME/$name.png"
        kill $p
        wait $p 2> /dev/null || true
        convert "$HOME/$name.png" -trim +repage -strip "$out/$name.png"
    }
    g=target/debug/sjurygg-gtk
    shot picker 4 $g --picker /m/ep02.mkv
    shot player-gtk 4 $g --player cast:1
    ADW_DEBUG_COLOR_SCHEME=prefer-dark shot player-gtk-dark 4 $g --player cast:1
    shot preferences-gtk 4 $g --preferences
    shot queue-dialog 4 $g --ask-queue --device cast:1 -- /m/ep02.mkv
    QT_QPA_PLATFORM=xcb shot player-qt 6 target/debug/sjurygg-qt --player cast:1
    # The menu of Nautilus. The tmpfs folders hide the installed extensions and programs ("Open With"), and the crop
    # cuts off the side bar with the mounts of the computer. The files are sparse, with a Matroska header.
    e=$HOME/.local/share/nautilus-python/extensions
    mkdir -p "$HOME/Videos" "$e"
    cp integrations/nautilus/sjurygg.py "$e/"
    for i in 1 2 3; do
        printf '\032\105\337\243' > "$HOME/Videos/Holiday 0$i.mkv"
        truncate -s 700M "$HOME/Videos/Holiday 0$i.mkv"
    done
    bwrap --dev-bind / / --tmpfs /usr/share/nautilus-python/extensions --tmpfs /usr/share/applications -- \
        nautilus --new-window "$HOME/Videos" 2> /dev/null &
    p=$!
    sleep 6
    python3 -I tests/a11y/keys.py Right Menu Up Up Right
    sleep 2
    import -window root "$HOME/menu.png"
    kill $p
    convert "$HOME/menu.png" -trim +repage -crop +185+0 +repage -strip "$out/nautilus-menu.png"
    kill $f
    exit 0
fi
out=$(cd "${1:-docs/images}" && pwd)
n=${2:-118}
t=$(mktemp -d)
Xvfb ":$n" -screen 0 1280x1000x24 -br -nolisten tcp 2> /dev/null &
v=$!
trap 'kill $v; rm -rf "$t"' EXIT
sleep 1
mkdir -m 700 "$t/run"
mkdir "$t/home"
env -i PATH=/usr/bin:/bin HOME="$t/home" XDG_RUNTIME_DIR="$t/run" DISPLAY=":$n" GDK_BACKEND=x11 \
    ADW_DISABLE_PORTAL=1 GDK_DEBUG=no-portals LANG=en_US.UTF-8 \
    dbus-run-session --config-file=tests/a11y/session.conf -- sh "$0" --inner "$out" 2> "$t/err" ||
    { cat "$t/err" >&2; exit 1; }
