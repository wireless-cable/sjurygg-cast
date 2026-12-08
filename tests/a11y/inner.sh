# Part of run.sh: runs in dbus-run-session on the Xvfb display. Usage: sh inner.sh BIN TMPDIR
here=$(dirname "$0")
g=$1
# The bus has no service folders (session.conf): start the AT-SPI bus launcher of the system service file here.
launcher=$(sed -n 's/^Exec=//p' /usr/share/dbus-1/services/org.a11y.Bus.service)
$launcher --launch-immediately &
a=$!
python3 -I "$here/fake.py" "$2/log" &
f=$!
sleep 1
step() { # TITLE TABS ARGS...: start sjurygg-gtk with ARGS, print the tree and the Tab order, stop it
    title=$1
    tabs=$2
    shift 2
    "$g" "$@" &
    p=$!
    sleep 4
    echo "== $title: tree"
    python3 -I "$here/walk.py"
    # SHOTS (optional): a folder for a screenshot of each window (ImageMagick import).
    if [ -n "${SHOTS:-}" ]; then import -window root "$SHOTS/$title.png"; fi
    echo "== $title: Tab"
    python3 -I "$here/focus.py" "$tabs"
    kill $p 2> /dev/null
    wait $p 2> /dev/null
}
step picker 4 --picker /m/ep02.mkv
step "queue dialog" 6 --ask-queue --device cast:1 -- /m/ep02.mkv
step player 12 --player cast:1
step preferences 16 --preferences
kill $f $a
