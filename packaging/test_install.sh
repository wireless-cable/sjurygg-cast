#!/bin/sh
# Test of install.sh (REQ-PKG-004) and of D-Bus activation with the installed files (REQ-ARC-002). It uses only a
# temporary HOME and a private bus in a network namespace with only loopback. Run it from the repository root:
#   sh packaging/test_install.sh [BINDIR] [SHELL...]
# BINDIR has sjuryggd, sjurygg, sjurygg-gtk and sjurygg-qt (default target/debug). Each SHELL runs install.sh (default
# "bash --posix" and "zsh --emulate sh"). Without user namespaces, `ip` or `dbus-daemon`, the activation part prints
# SKIP and the rest runs.
set -eu
bins="${1:-target/debug}"
[ $# -gt 0 ] && shift
t=$(mktemp -d)
trap 'rm -rf "$t"' EXIT
fail() {
    echo "FAIL: $*" >&2
    exit 1
}
tar=$(sh packaging/tarball.sh "$bins" "$t")
mkdir "$t/x"
tar -C "$t/x" -xzf "$tar"
pkg=$(echo "$t"/x/sjurygg-*)
# REQ-FMI-001: the Thunar action has the names of po/, with the POSIX language names of Thunar.
for lang in de zh_TW; do
    grep -Fq "<name xml:lang=\"$lang\">" "$pkg/share/sjurygg.uca.xml" || fail "no $lang name in sjurygg.uca.xml"
    grep -Fq "<description xml:lang=\"$lang\">" "$pkg/share/sjurygg.uca.xml" || fail "no $lang description in sjurygg.uca.xml"
done
grep -Fq '<name xml:lang="de">Auf Ger&#xE4;t streamen</name>' "$pkg/share/sjurygg.uca.xml" || fail "wrong de name in sjurygg.uca.xml"
id=io.github.wireless_cable.Sjurygg
for f in LICENSE COPYRIGHT THIRD-PARTY-LICENSES; do
    cmp -s "$f" "$pkg/$f" || fail "$f is not in the tarball root"
done

# The tools of the activation part, or the reason to skip it.
skip=
ip=$(PATH=$PATH:/usr/sbin:/sbin command -v ip || true)
if ! command -v unshare > /dev/null; then
    skip="no unshare"
elif ! unshare -rn true 2> /dev/null; then
    skip="unprivileged user namespaces are off (unshare -rn true failed)"
elif [ -z "$ip" ]; then
    skip="no ip"
elif ! command -v dbus-daemon > /dev/null; then
    skip="no dbus-daemon"
fi

run() { # SHELL HOME ARGS...: install.sh in a clean environment
    sh_="$1"
    h="$2"
    shift 2
    env -i PATH=/usr/bin:/bin HOME="$h" $sh_ "$pkg/install.sh" "$@"
}

# REQ-ARC-002 with the installed files: no daemon runs, "sjurygg devices" starts it.
activation() { # SHELL HOME DATA
    if [ -n "$skip" ]; then
        echo "SKIP $1: activation: $skip"
        return
    fi
    cat > "$t/bus.conf" << CONF
<busconfig><type>session</type><listen>unix:path=$t/bus</listen><servicedir>$3/dbus-1/services</servicedir>
<policy context="default"><allow send_destination="*" eavesdrop="true"/><allow eavesdrop="true"/><allow own="*"/></policy></busconfig>
CONF
    mkdir -p "$t/run"
    chmod 700 "$t/run"
    rm -f "$t/act.out"
    unshare -rn sh -c '"$0" link set lo up && exec unshare -U --map-user="$1" --map-group="$2" sh -c "$3"' \
        "$ip" "$(id -u)" "$(id -g)" "
        env -i PATH=/usr/bin:/bin HOME='$2' XDG_RUNTIME_DIR='$t/run' DBUS_SESSION_BUS_ADDRESS=unix:path=$t/bus \
            DBUS_SYSTEM_BUS_ADDRESS=unix:path=$t/bus dbus-daemon --config-file='$t/bus.conf' --nofork 2>/dev/null &
        bus=\$!
        for i in 1 2 3 4 5 6 7 8 9 10; do [ -S '$t/bus' ] && break; sleep 0.2; done
        DBUS_SESSION_BUS_ADDRESS=unix:path=$t/bus timeout 30 '$2/.local/bin/sjurygg' devices > '$t/devices.out'; rc=\$?
        owner() { dbus-send --bus=unix:path=$t/bus --print-reply --dest=org.freedesktop.DBus / \\
            org.freedesktop.DBus.GetConnectionUnixProcessID string:$id 2>/dev/null | sed -n 's/^ *uint32 //p'; }
        pid=\$(owner)
        echo \"devices rc=\$rc daemon=\$(readlink /proc/\$pid/exe 2>/dev/null)\" > '$t/act.out'
        # restartd: an install over the running daemon, which casts nothing, stops it.
        env -i PATH=/usr/bin:/bin HOME='$2' DBUS_SESSION_BUS_ADDRESS=unix:path=$t/bus sh '$pkg/install.sh' > '$t/again.out' 2>&1
        for i in 1 2 3 4 5 6 7 8 9 10; do kill -0 \$pid 2>/dev/null || break; sleep 0.2; done
        kill -0 \$pid 2>/dev/null && echo \"old daemon still runs\" >> '$t/act.out' && kill \$pid
        kill \$bus
    "
    grep -qx "devices rc=0 daemon=$2/.local/bin/sjuryggd" "$t/act.out" || fail "$1: activation: $(cat "$t/act.out")"
    echo "$1: sjurygg devices started ~/.local/bin/sjuryggd (rc 0)"
    # The daemon can also exit by itself at its next step (it sees the replaced program), before install.sh asks.
    ! grep -q 'old daemon still runs' "$t/act.out" || fail "$1: install over a running daemon: $(cat "$t/again.out")"
    if grep -Eqx 'sjuryggd \([0-9]+\) ran the old program and cast nothing: it is stopped\.' "$t/again.out"; then
        echo "$1: an install over the running sjuryggd stopped it"
    else
        echo "$1: the old sjuryggd stopped by itself before install.sh asked"
    fi
}

shells="bash --posix
zsh --emulate sh"
[ $# -gt 0 ] && shells=$(printf '%s\n' "$@")
echo "$shells" | while IFS= read -r sh_; do
    h="$t/home-$(echo "$sh_" | tr -c 'a-z\n' _)"
    mkdir -p "$h"
    run "$sh_" "$h" > "$t/out" || fail "$sh_: install"
    # This computer has the Qt libraries and Kirigami (kde-frameworks/kirigami).
    ! grep -q 'sjurygg-qt skipped' "$t/out" || fail "$sh_: $(grep 'sjurygg-qt skipped' "$t/out")"
    run "$sh_" "$h" > /dev/null || fail "$sh_: install again"
    d="$h/.local/share"
    n=$(wc -l < "$d/sjurygg/install-manifest")
    [ "$n" -eq 11 ] || fail "$sh_: $n files in the manifest, not 11"
    for lang in de zh_TW; do
        [ -f "$d/locale/$lang/LC_MESSAGES/sjurygg.mo" ] || fail "$sh_: no $lang translation"
    done
    grep -Fqx 'Name[de]=Auf Gerät streamen' "$d/applications/$id.Picker.desktop" || fail "$sh_: no German name in the .desktop file"
    for b in sjuryggd sjurygg sjurygg-gtk sjurygg-qt; do
        [ -x "$h/.local/bin/$b" ] || fail "$sh_: no $b"
    done
    grep -qx "Exec=$h/.local/bin/sjuryggd" "$d/dbus-1/services/$id.service" || fail "$sh_: service Exec"
    grep -qx "Exec=$h/.local/bin/sjurygg-gtk --picker %U" "$d/applications/$id.Picker.desktop" || fail "$sh_: desktop Exec"
    grep -qx "TryExec=$h/.local/bin/sjurygg-gtk" "$d/applications/$id.Picker.desktop" || fail "$sh_: TryExec"
    for fm in nautilus nemo caja; do
        [ -f "$d/$fm-python/extensions/sjurygg.py" ] || fail "$sh_: no $fm extension"
    done
    echo "$sh_: installed:"
    sed "s|^$h|  ~|" "$d/sjurygg/install-manifest"

    activation "$sh_" "$h" "$d"

    # The manifest is not trusted: a path outside the install folders stays.
    echo keep > "$t/victim"
    mkdir -p "$h/.local/other"
    echo keep > "$h/.local/other/victim"
    printf '%s\n' "$t/victim" "$h/.local/bin/../other/victim" "relative" >> "$d/sjurygg/install-manifest"
    # The daemon's Dolphin menu goes; another file of that name stays.
    mkdir -p "$d/kio/servicemenus"
    printf '#!/bin/false\n[Desktop Entry]\nX-KDE-Submenu=Auf Gerät streamen\n[Desktop Action device0]\nExec=sjurygg cast --device "cast:1" %%F\n' > "$d/kio/servicemenus/sjurygg.desktop"
    # Another program's translation stays, and so does its folder.
    mkdir -p "$d/locale/fr/LC_MESSAGES"
    echo other > "$d/locale/fr/LC_MESSAGES/other.mo"
    run "$sh_" "$h" --uninstall > /dev/null 2> "$t/err" || fail "$sh_: uninstall"
    [ "$(grep -c 'skipped' "$t/err")" -eq 3 ] || fail "$sh_: no warning for the foreign manifest lines: $(cat "$t/err")"
    [ -f "$t/victim" ] && [ -f "$h/.local/other/victim" ] || fail "$sh_: uninstall removed a file outside the install"
    rm -r "$h/.local/other"
    [ ! -d "$d/locale/de" ] && [ ! -d "$d/locale/zh_TW" ] || fail "$sh_: empty locale folders left"
    [ -f "$d/locale/fr/LC_MESSAGES/other.mo" ] || fail "$sh_: uninstall removed another program's translation"
    rm -r "$d/locale"
    left=$(find "$h" -type f)
    [ -z "$left" ] || fail "$sh_: files left: $left"
    if run "$sh_" "$h" --uninstall 2> /dev/null; then fail "$sh_: second uninstall"; fi
    run "$sh_" "$h" > /dev/null
    echo other > "$d/kio/servicemenus/sjurygg.desktop"
    run "$sh_" "$h" --uninstall > /dev/null
    [ "$(cat "$d/kio/servicemenus/sjurygg.desktop")" = other ] || fail "$sh_: removed a foreign Dolphin menu"
    rm -r "$d/kio"

    # A file of another program, also a broken link, stops the install before any write.
    mkdir -p "$h/.local/bin"
    echo other > "$h/.local/bin/sjurygg"
    if run "$sh_" "$h" 2> /dev/null; then fail "$sh_: install over another file"; fi
    [ "$(cat "$h/.local/bin/sjurygg")" = other ] || fail "$sh_: other file changed"
    [ ! -e "$h/.local/bin/sjuryggd" ] || fail "$sh_: a conflict wrote files"
    rm "$h/.local/bin/sjurygg"
    ln -s "$t/nothing" "$h/.local/bin/sjurygg"
    if run "$sh_" "$h" 2> /dev/null; then fail "$sh_: install over a broken link"; fi
    rm "$h/.local/bin/sjurygg"

    # A failed install (a file blocks a folder) can be uninstalled and tried again.
    rm -rf "$d/dbus-1"
    echo block > "$d/dbus-1"
    if run "$sh_" "$h" > /dev/null 2>&1; then fail "$sh_: install with a blocked folder"; fi
    [ -x "$h/.local/bin/sjuryggd" ] || fail "$sh_: the failed install did not start"
    run "$sh_" "$h" --uninstall > /dev/null || fail "$sh_: uninstall after a failed install"
    [ "$(find "$h" -type f)" = "$d/dbus-1" ] || fail "$sh_: files left after a failed install: $(find "$h" -type f)"
    run "$sh_" "$h" > /dev/null 2>&1 || true
    rm "$d/dbus-1"
    run "$sh_" "$h" > /dev/null || fail "$sh_: retry after a failed install"
    run "$sh_" "$h" --uninstall > /dev/null
    [ -z "$(find "$h" -type f)" ] || fail "$sh_: files left after the retry"
    ! find "$h" -name '*.tmp' | grep -q . || fail "$sh_: a .tmp file stays"

    # Bad paths: empty or relative HOME stops; a relative XDG_DATA_HOME does not count; a space is refused.
    for bad in "" "rel/home"; do
        if env -i PATH=/usr/bin:/bin HOME="$bad" $sh_ "$pkg/install.sh" 2> /dev/null; then fail "$sh_: HOME='$bad'"; fi
    done
    (cd "$t" && env -i PATH=/usr/bin:/bin HOME="$h" XDG_DATA_HOME=reldata $sh_ "$pkg/install.sh" > /dev/null) || fail "$sh_: relative XDG_DATA_HOME"
    [ -f "$d/sjurygg/install-manifest" ] && [ ! -e "$t/reldata" ] || fail "$sh_: relative XDG_DATA_HOME was used"
    run "$sh_" "$h" --uninstall > /dev/null
    odd="$t/odd&|\\data"
    env -i PATH=/usr/bin:/bin HOME="$h" XDG_DATA_HOME="$odd" $sh_ "$pkg/install.sh" > /dev/null || fail "$sh_: data path with & | \\"
    [ "$(wc -l < "$odd/sjurygg/install-manifest")" -eq 11 ] || fail "$sh_: odd data path"
    env -i PATH=/usr/bin:/bin HOME="$h" XDG_DATA_HOME="$odd" $sh_ "$pkg/install.sh" --uninstall > /dev/null
    [ -z "$(find "$h" "$odd" -type f)" ] || fail "$sh_: files left with the odd data path"
    sp="$t/with space"
    mkdir -p "$sp"
    if run "$sh_" "$sp" 2> "$t/err"; then fail "$sh_: HOME with a space"; fi
    grep -q 'Exec line' "$t/err" || fail "$sh_: no clear message for a space: $(cat "$t/err")"
    [ -z "$(find "$sp" -type f)" ] || fail "$sh_: refused install wrote files"
    echo "$sh_: ok (uninstall, conflicts, failed install, manifest checks, paths)"
done

# sjurygg-qt with a missing library: install.sh skips it and says so, and a later install removes an installed one.
# The fixture is a program that needs a library that is gone (cc), so that ldd prints "not found".
cp -R "$pkg" "$t/noqt"
printf 'int f(void) { return 0; }\n' > "$t/m.c"
printf 'int f(void);\nint main(void) { return f(); }\n' > "$t/p.c"
cc -shared -o "$t/libsjurygggone.so" "$t/m.c"
cc -o "$t/noqt/bin/sjurygg-qt" "$t/p.c" -L"$t" -lsjurygggone
rm "$t/libsjurygggone.so"
# Control: the fixture has a missing library, and the real binary has none.
ldd "$t/noqt/bin/sjurygg-qt" | grep -q 'libsjurygggone.so => not found' || fail "fixture: no missing library"
! ldd "$pkg/bin/sjurygg-qt" | grep -q 'not found' || fail "the real sjurygg-qt misses a library"
h="$t/home-noqt"
mkdir -p "$h"
run "bash --posix" "$h" > /dev/null || fail "noqt: install with sjurygg-qt"
[ -x "$h/.local/bin/sjurygg-qt" ] || fail "noqt: sjurygg-qt not installed first"
env -i PATH=/usr/bin:/bin HOME="$h" bash --posix "$t/noqt/install.sh" > "$t/out" || fail "noqt: install"
[ "$(grep -c '^sjurygg-qt skipped: Qt libraries missing$' "$t/out")" -eq 1 ] || fail "noqt: no skip line: $(cat "$t/out")"
[ ! -e "$h/.local/bin/sjurygg-qt" ] || fail "noqt: the old sjurygg-qt stays"
[ -x "$h/.local/bin/sjurygg-gtk" ] || fail "noqt: no sjurygg-gtk"
[ "$(wc -l < "$h/.local/share/sjurygg/install-manifest")" -eq 10 ] || fail "noqt: manifest"
env -i PATH=/usr/bin:/bin HOME="$h" bash --posix "$t/noqt/install.sh" --uninstall > /dev/null || fail "noqt: uninstall"
[ -z "$(find "$h" -type f)" ] || fail "noqt: files left: $(find "$h" -type f)"
echo "sjurygg-qt with a missing library: skipped with one line; an earlier sjurygg-qt removed"

# The Python extension loaders: a file manager without its loader gets one warning, and the install goes on. The
# fixture has fake file managers on PATH and a fake library tree (SJURYGG_TEST_ROOT). The other tools come from
# links to /usr/bin and /bin without the real file managers, so that the result does not depend on this computer.
fm="$t/fm"
mkdir -p "$fm/bin" "$fm/tools" "$fm/root/usr/lib64/nautilus/extensions-4" "$fm/root/usr/lib/x86_64-linux-gnu/caja/extensions-2.0"
for f in /bin/* /usr/bin/*; do
    case "${f##*/}" in nautilus | nemo | caja) ;; *) [ -x "$f" ] && ln -sf "$f" "$fm/tools/" ;; esac
done
for b in nautilus nemo caja; do
    printf '#!/bin/sh\n' > "$fm/bin/$b"
    chmod 755 "$fm/bin/$b"
done
h="$t/home-fm"
mkdir -p "$h"
loaders() { # PATH: the warnings of an install with the fixture, one word per file manager
    env -i PATH="$1" HOME="$h" SJURYGG_TEST_ROOT="$fm/root" bash --posix "$pkg/install.sh" > /dev/null 2> "$t/err" ||
        fail "loaders: install: $(cat "$t/err")"
    sed -n 's/^install.sh: warning: \([a-z]*\) shows no "Send to TV" menu.*/\1/p' "$t/err" | tr '\n' ' '
}
# Control: no loader in the tree, all three file managers on PATH: three warnings.
[ "$(loaders "$fm/bin:$fm/tools")" = "nautilus nemo caja " ] || fail "loaders: missing: $(cat "$t/err")"
grep -q 'Install dev-python/nautilus-python (Gentoo), python3-nautilus' "$t/err" || fail "loaders: no package names"
# Control: without the fake file managers, no loader, the tools give no warning.
[ -z "$(loaders "$fm/tools")" ] || fail "loaders: the tools have a file manager: $(cat "$t/err")"
# The loaders in the Gentoo and the Debian folder.
: > "$fm/root/usr/lib64/nautilus/extensions-4/libnautilus-python.so"
: > "$fm/root/usr/lib/x86_64-linux-gnu/caja/extensions-2.0/libcaja-python.so"
[ "$(loaders "$fm/bin:$fm/tools")" = "nemo " ] || fail "loaders: present: $(cat "$t/err")"
# A file manager that is not installed gets no warning.
rm "$fm/bin/nemo"
[ -z "$(loaders "$fm/bin:$fm/tools")" ] || fail "loaders: no nemo: $(cat "$t/err")"
env -i PATH=/usr/bin:/bin HOME="$h" bash --posix "$pkg/install.sh" --uninstall > /dev/null || fail "loaders: uninstall"
echo "extension loaders: one warning for each file manager without its loader"
# This computer, for the log only: the result depends on what is installed.
env -i PATH=/usr/bin:/bin HOME="$h" bash --posix "$pkg/install.sh" 2>&1 > /dev/null | sed 's/^/  this computer: /'
env -i PATH=/usr/bin:/bin HOME="$h" bash --posix "$pkg/install.sh" --uninstall > /dev/null

# sjurygg-qt without the Kirigami QML module: skipped with one line; with it (the Arch folder): installed.
kr="$t/kirigami"
mkdir -p "$kr/usr/lib"
h="$t/home-kirigami"
mkdir -p "$h"
kinstall() {
    env -i PATH=/usr/bin:/bin HOME="$h" SJURYGG_TEST_ROOT="$kr" bash --posix "$pkg/install.sh" > "$t/out" 2>/dev/null ||
        fail "kirigami: install"
}
kinstall
[ "$(grep -c '^sjurygg-qt skipped: the Kirigami QML module is missing$' "$t/out")" -eq 1 ] ||
    fail "kirigami: no skip line: $(cat "$t/out")"
[ ! -e "$h/.local/bin/sjurygg-qt" ] && [ -x "$h/.local/bin/sjurygg-gtk" ] || fail "kirigami: sjurygg-qt installed without Kirigami"
mkdir -p "$kr/usr/lib/qt6/qml/org/kde/kirigami"
: > "$kr/usr/lib/qt6/qml/org/kde/kirigami/qmldir"
kinstall
! grep -q 'sjurygg-qt skipped' "$t/out" || fail "kirigami: skipped with Kirigami: $(cat "$t/out")"
[ -x "$h/.local/bin/sjurygg-qt" ] || fail "kirigami: no sjurygg-qt with Kirigami"
# Kirigami removed later: the next install removes the installed sjurygg-qt.
rm -r "$kr/usr/lib/qt6"
kinstall
[ "$(grep -c '^sjurygg-qt skipped: the Kirigami QML module is missing$' "$t/out")" -eq 1 ] ||
    fail "kirigami: no skip line after the removal: $(cat "$t/out")"
[ ! -e "$h/.local/bin/sjurygg-qt" ] || fail "kirigami: the old sjurygg-qt stays"
! grep -q 'sjurygg-qt' "$h/.local/share/sjurygg/install-manifest" || fail "kirigami: sjurygg-qt stays in the manifest"
env -i PATH=/usr/bin:/bin HOME="$h" bash --posix "$pkg/install.sh" --uninstall > /dev/null || fail "kirigami: uninstall"
[ -z "$(find "$h" -type f)" ] || fail "kirigami: files left: $(find "$h" -type f)"
echo "sjurygg-qt: skipped without the Kirigami QML module, installed with it, removed when it goes"

# restartd: a sjuryggd that runs the replaced or removed program. It is a copy of sleep that runs as
# ~/.local/bin/sjuryggd. A fake dbus-send gives its PID as the owner of the name, and a Session1 object when
# $t/old/casts exists (the reply format of dbus-send --print-reply).
o="$t/old"
mkdir -p "$o/fake"
cat > "$o/fake/dbus-send" << 'FAKE'
#!/bin/sh
case "$*" in
    *GetConnectionUnixProcessID*)
        [ -s "$OLD/pid" ] || { echo "Error org.freedesktop.DBus.Error.NameHasNoOwner: no such name" >&2; exit 1; }
        echo "method return time=1 sender=org.freedesktop.DBus -> destination=:1.2 serial=3 reply_serial=2"
        echo "   uint32 $(cat "$OLD/pid")"
        ;;
    *GetManagedObjects*)
        [ ! -f "$OLD/fails" ] || { echo "Error org.freedesktop.DBus.Error.NoReply: no reply" >&2; exit 1; }
        echo "method return time=1 sender=:1.1 -> destination=:1.2 serial=4 reply_serial=2"
        echo "   array ["
        if [ -f "$OLD/casts" ]; then
            echo "      dict entry("
            echo "         object path \"/io/github/wireless_cable/Sjurygg/session/1\""
            echo "         array ["
            echo "            dict entry("
            echo "               string \"io.github.wireless_cable.Sjurygg.Session1\""
        fi
        ;;
esac
FAKE
chmod 755 "$o/fake/dbus-send"
h="$t/home-old"
mkdir -p "$h"
b="$h/.local/bin/sjuryggd"
oinstall() { # ARGS...: install.sh with the fake dbus-send
    env -i PATH="$o/fake:/usr/bin:/bin" HOME="$h" OLD="$o" DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent \
        sh "$pkg/install.sh" "$@" > "$t/out" 2>&1 || fail "old daemon: install.sh $*: $(cat "$t/out")"
}
odaemon() { # starts a sjuryggd that runs the installed file; install.sh replaces or removes the file after this
    cp "$(command -v sleep)" "$b.new"
    mv "$b.new" "$b"
    "$b" 300 &
    echo $! > "$o/pid"
}
oinstall
odaemon
pid=$(cat "$o/pid")
# It casts: it stays, with the command to stop it.
touch "$o/casts"
oinstall
grep -Fqx "sjuryggd ($pid) still runs the old program because it casts now. Stop it after the cast: kill $pid" "$t/out" ||
    fail "old daemon: casts: $(cat "$t/out")"
kill -0 "$pid" || fail "old daemon: stopped while it casts"
[ "$(readlink "/proc/$pid/exe")" = "$b (deleted)" ] || fail "old daemon: fixture: $(readlink "/proc/$pid/exe")"
# The question about casts fails: it stays, with the command (fail closed).
rm "$o/casts"
touch "$o/fails"
oinstall
grep -Fqx "sjuryggd ($pid) still runs the old program, and install.sh could not ask it about casts. When it casts nothing, stop it: kill $pid" "$t/out" ||
    fail "old daemon: failed question: $(cat "$t/out")"
kill -0 "$pid" || fail "old daemon: stopped after a failed question"
rm "$o/fails"
# No dbus-send: it stays, with the command. The tools come from links without dbus-send.
mkdir "$o/nodbus"
for f in /bin/* /usr/bin/*; do
    [ "${f##*/}" = dbus-send ] || ln -sf "$f" "$o/nodbus/"
done
env -i PATH="$o/nodbus" HOME="$h" DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent sh "$pkg/install.sh" > "$t/out" 2>&1 ||
    fail "old daemon: no dbus-send: $(cat "$t/out")"
grep -Fqx "install.sh: dbus-send is missing: sjuryggd ($pid) still runs the old program. When it casts nothing, stop it: kill $pid" "$t/out" ||
    fail "old daemon: no dbus-send: $(cat "$t/out")"
kill -0 "$pid" || fail "old daemon: stopped without dbus-send"
# It casts nothing: it stops.
oinstall
grep -Fqx "sjuryggd ($pid) ran the old program and cast nothing: it is stopped." "$t/out" || fail "old daemon: idle: $(cat "$t/out")"
wait "$pid" 2> /dev/null || true
! kill -0 "$pid" 2> /dev/null || fail "old daemon: still runs"
# Control: the name owner runs another program: no line, and it stays.
cp "$(command -v sleep)" "$o/other"
"$o/other" 300 &
echo $! > "$o/pid"
oinstall
! grep -q '^sjuryggd (' "$t/out" || fail "old daemon: another program: $(cat "$t/out")"
kill -0 "$(cat "$o/pid")" || fail "old daemon: another program was stopped"
kill "$(cat "$o/pid")"
# --uninstall removes the file: an idle daemon that runs it stops.
odaemon
pid=$(cat "$o/pid")
oinstall --uninstall
grep -Fqx "sjuryggd ($pid) ran the old program and cast nothing: it is stopped." "$t/out" || fail "old daemon: uninstall: $(cat "$t/out")"
wait "$pid" 2> /dev/null || true
! kill -0 "$pid" 2> /dev/null || fail "old daemon: still runs after the uninstall"
[ -z "$(find "$h" -type f)" ] || fail "old daemon: files left: $(find "$h" -type f)"
# No session bus: no check and no line.
env -i PATH="$o/fake:/usr/bin:/bin" HOME="$h" OLD="$o" sh "$pkg/install.sh" > "$t/out" 2>&1 || fail "old daemon: no bus"
! grep -q '^sjuryggd (' "$t/out" || fail "old daemon: no bus: $(cat "$t/out")"
env -i PATH=/usr/bin:/bin HOME="$h" sh "$pkg/install.sh" --uninstall > /dev/null
echo "old sjuryggd: stopped when it casts nothing, kept with the kill command when it casts, also on --uninstall"
