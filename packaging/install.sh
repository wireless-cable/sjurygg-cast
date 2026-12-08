#!/bin/sh
# Installs sjurygg from this tarball into ~/.local (REQ-PKG-004). "install.sh --uninstall" removes each file that
# install.sh installed. The settings in ~/.config/sjurygg stay.
set -eu

die() {
    echo "install.sh: $*" >&2
    exit 1
}

case "${HOME:-}" in
    /*) ;;
    *) die "HOME must be an absolute path." ;;
esac
# XDG Base Directory: a relative XDG_DATA_HOME is invalid, so it does not count.
case "${XDG_DATA_HOME:-}" in
    /*) data=$XDG_DATA_HOME ;;
    *) data=$HOME/.local/share ;;
esac
bin=$HOME/.local/bin
# The bin folder goes into the Exec lines of the .desktop and D-Bus service files. These characters need no quotes
# there (Desktop Entry Specification, D-Bus service files).
case "$bin" in
    *[!A-Za-z0-9/._+@-]*) die "$bin has a character that install.sh cannot write in an Exec line (for example a space). Use a home folder path with only letters, digits and / . _ + @ -." ;;
esac
case "$data" in
    *'
'*) die "the data folder path has a line break." ;;
esac
here=$(cd "$(dirname "$0")" && pwd)
manifest=$data/sjurygg/install-manifest
id=io.github.wireless_cable.Sjurygg
tmpd=
pending=
trap 'rm -rf "$tmpd"; [ -z "$pending" ] || rm -f "$pending"' EXIT
trap 'exit 1' HUP INT TERM

# True when $1 is in the manifest: install.sh installed it.
listed() {
    [ -f "$manifest" ] && grep -Fqx -- "$1" "$manifest"
}

# True when the manifest line $1 is a path that install.sh can write: in the bin or data folder, no "." or "..".
# The manifest is a file in the user's home: never trust it for rm.
ours() {
    case "$1" in
        "$bin"/* | "$data"/*) ;;
        *) return 1 ;;
    esac
    case "/$1/" in
        */../* | */./*) return 1 ;;
    esac
}

# Removes the manifest line $1, or warns when it is not a path of install.sh.
remove() {
    if ours "$1"; then
        rm -f "$1" || echo "install.sh: could not remove $1." >&2
    else
        echo "install.sh: skipped $1 in the manifest: not a path that install.sh writes." >&2
    fi
}

# The sjuryggd of the session bus, when it runs the program of the bin folder that install.sh just replaced or
# removed ("(deleted)" in /proc). Without sessions it stops now; D-Bus starts the new one at the next call. With a
# session it stays, and the user gets the command to stop it later. A sjuryggd on another bus is not asked.
old_daemon() {
    addr=${DBUS_SESSION_BUS_ADDRESS:-}
    if [ -z "$addr" ] && [ -S "${XDG_RUNTIME_DIR:-/nonexistent}/bus" ]; then
        addr=unix:path=$XDG_RUNTIME_DIR/bus
    fi
    [ -n "$addr" ] || return 0
    if ! command -v dbus-send > /dev/null 2>&1; then
        for pid in $(pidof sjuryggd 2> /dev/null); do
            [ "$(readlink "/proc/$pid/exe" 2> /dev/null)" = "$bin/sjuryggd (deleted)" ] &&
                echo "install.sh: dbus-send is missing: sjuryggd ($pid) still runs the old program. When it casts nothing, stop it: kill $pid"
        done
        return 0
    fi
    # The owner of the name. This does not start a daemon.
    pid=$(dbus-send --bus="$addr" --print-reply --dest=org.freedesktop.DBus / \
        org.freedesktop.DBus.GetConnectionUnixProcessID string:"$id" 2> /dev/null | sed -n 's/^ *uint32 //p')
    [ -n "$pid" ] || return 0
    # Only the replaced or removed file. A sjuryggd that runs "$bin/sjuryggd" already has the new program.
    [ "$(readlink "/proc/$pid/exe" 2> /dev/null)" = "$bin/sjuryggd (deleted)" ] || return 0
    # Fail closed: only a good reply without a Session1 object lets install.sh stop the daemon.
    if ! reply=$(dbus-send --bus="$addr" --print-reply --reply-timeout=5000 --dest="$id" \
        /io/github/wireless_cable/Sjurygg org.freedesktop.DBus.ObjectManager.GetManagedObjects 2> /dev/null) ||
        [ "${reply#method return }" = "$reply" ]; then
        echo "sjuryggd ($pid) still runs the old program, and install.sh could not ask it about casts. When it casts nothing, stop it: kill $pid"
    elif printf '%s\n' "$reply" | grep -Fq "\"$id.Session1\""; then
        echo "sjuryggd ($pid) still runs the old program because it casts now. Stop it after the cast: kill $pid"
    elif kill "$pid" 2> /dev/null; then
        echo "sjuryggd ($pid) ran the old program and cast nothing: it is stopped."
    fi
}

uninstall() {
    [ -f "$manifest" ] || die "sjurygg is not installed in $data (no $manifest)."
    while IFS= read -r f; do
        remove "$f"
    done < "$manifest"
    # The language folders of the .mo files, when they are empty now. Another program's translations stay.
    for f in "$data"/locale/*/LC_MESSAGES; do
        rmdir "$f" "${f%/LC_MESSAGES}" 2>/dev/null || true
    done
    rmdir "$data/locale" 2>/dev/null || true
    # The Dolphin service menu that the daemon writes (ARCHITECTURE.md section 8.4). Only the daemon's file: it starts
    # with "#!/bin/false" and runs "sjurygg cast". The daemon translates the submenu name (REQ-L10N-001).
    m=$data/kio/servicemenus/sjurygg.desktop
    if [ -f "$m" ] && [ ! -L "$m" ] && [ "$(head -n 1 "$m")" = '#!/bin/false' ] &&
        grep -q '^Exec=sjurygg cast ' "$m"; then
        rm -f "$m"
    fi
    rm -f "$manifest"
    rmdir "$data/sjurygg" 2>/dev/null || true
    echo "sjurygg is removed."
    old_daemon
}

# Writes $1 with the Exec and TryExec lines changed to the bin folder: "/usr/bin/x" and "x" become "$bin/x".
with_bin() {
    while IFS= read -r line; do
        case "$line" in
            Exec=* | TryExec=*)
                key=${line%%=*}
                value=${line#*=}
                printf '%s=%s/%s\n' "$key" "$bin" "${value#/usr/bin/}"
                ;;
            *) printf '%s\n' "$line" ;;
        esac
    done < "$1"
}

# True when the library $1 (a path below a library folder) is installed. Debian has /usr/lib/<triplet>, Arch
# /usr/lib, Gentoo and Fedora /usr/lib64. SJURYGG_TEST_ROOT is for packaging/test_install.sh only.
installed_lib() {
    for f in "${SJURYGG_TEST_ROOT:-}"/usr/lib64/"$1" "${SJURYGG_TEST_ROOT:-}"/usr/lib/"$1" \
        "${SJURYGG_TEST_ROOT:-}"/usr/lib/*/"$1"; do
        [ -f "$f" ] && return 0
    done
    return 1
}

# Warns when the file manager $1 is installed but cannot load the Python extension: its loader $2 is missing. $3
# names the packages that have the loader. The install goes on: the user can add the package later.
loader() {
    command -v "$1" > /dev/null 2>&1 || return 0
    installed_lib "$2" && return 0
    echo "install.sh: warning: $1 shows no \"Send to TV\" menu: the Python extension loader ${2##*/} is missing. Install $3, then restart $1." >&2
}

# Calls $1 SOURCE TARGET MODE for each file of the install.
each() {
    for b in sjuryggd sjurygg sjurygg-gtk $qt; do
        "$1" "$here/bin/$b" "$bin/$b" 755
    done
    "$1" "$tmpd/$id.service" "$data/dbus-1/services/$id.service" 644
    "$1" "$tmpd/$id.Picker.desktop" "$data/applications/$id.Picker.desktop" 644
    for m in "$here"/share/*.metainfo.xml; do
        if [ -f "$m" ]; then "$1" "$m" "$data/metainfo/${m##*/}" 644; fi
    done
    # The translations (REQ-L10N-001). sjuryggd, sjurygg-gtk and the extension find them in <data>/locale.
    for m in "$here"/share/locale/*/LC_MESSAGES/sjurygg.mo; do
        if [ -f "$m" ]; then
            lang=${m#"$here"/share/locale/}
            "$1" "$m" "$data/locale/$lang" 644
        fi
    done
    # One extension file for Nautilus, Nemo and Caja.
    for fm in nautilus nemo caja; do
        "$1" "$here/share/sjurygg.py" "$data/$fm-python/extensions/sjurygg.py" 644
    done
}

# A file (also a broken symbolic link) that install.sh did not install: a conflict.
check() {
    [ -f "$1" ] || die "$1 is missing from the tarball."
    if { [ -e "$2" ] || [ -L "$2" ]; } && ! listed "$2"; then
        echo "install.sh: $2 exists and install.sh did not install it. Remove it, then try again." >&2
        conflicts=1
    fi
}

# Installs one file. The manifest gets the entry before the file is in place, so that a failed install can be
# uninstalled or tried again.
copy() {
    mkdir -p "$(dirname "$2")"
    pending=$2.tmp
    cp "$1" "$pending"
    chmod "$3" "$pending"
    listed "$2" || printf '%s\n' "$2" >> "$manifest"
    mv "$pending" "$2"
    pending=
    printf '%s\n' "$2" >> "$tmpd/new"
}

case "${1:-}" in
    --uninstall)
        uninstall
        exit 0
        ;;
    "") ;;
    *)
        echo "Usage: install.sh [--uninstall]" >&2
        exit 2
        ;;
esac

tmpd=$(mktemp -d)
with_bin "$here/share/$id.service" > "$tmpd/$id.service"
with_bin "$here/share/$id.Picker.desktop" > "$tmpd/$id.Picker.desktop"
# sjurygg-qt, the window of KDE Plasma (REQ-UI-011), only when ldd finds all its libraries and the Kirigami QML
# module is installed: the window imports org.kde.kirigami at its start, and stops without it. Without sjurygg-qt,
# sjurygg opens the GTK window (REQ-UI-012). An install without it also removes the sjurygg-qt of an earlier install.
# The qmldir paths: Debian qml6-module-org-kde-kirigami, Arch kirigami, Gentoo kde-frameworks/kirigami.
# ponytail: a Kirigami in QML_IMPORT_PATH only (not in a system folder) is not seen.
qt=sjurygg-qt
if ! command -v ldd > /dev/null 2>&1; then
    qt=
    echo "sjurygg-qt skipped: ldd is missing"
elif ! ldd "$here/bin/sjurygg-qt" > "$tmpd/ldd" 2>&1 || grep -q 'not found' "$tmpd/ldd"; then
    qt=
    echo "sjurygg-qt skipped: Qt libraries missing"
elif ! installed_lib qt6/qml/org/kde/kirigami/qmldir; then
    qt=
    echo "sjurygg-qt skipped: the Kirigami QML module is missing"
fi
# All checks first: a conflict stops the install before it writes a file.
conflicts=0
each check
[ "$conflicts" = 0 ] || exit 1
mkdir -p "$data/sjurygg"
: > "$tmpd/new"
each copy
# A file of the last install that this one does not have: remove it.
while IFS= read -r f; do
    grep -Fqx -- "$f" "$tmpd/new" || remove "$f"
done < "$manifest"
cp "$tmpd/new" "$manifest.tmp"
pending=$manifest.tmp
mv "$manifest.tmp" "$manifest"
pending=
# Only package names found in the package lists of Debian trixie, Fedora and Arch, and in
# Gentoo. Not named because not found: Ubuntu, Fedora caja, Arch nemo, Gentoo nemo and caja.
loader nautilus nautilus/extensions-4/libnautilus-python.so \
    "dev-python/nautilus-python (Gentoo), python3-nautilus (Debian) or nautilus-python (Fedora, Arch)"
loader nemo nemo/extensions-3.0/libnemo-python.so "nemo-python (Debian, Fedora)"
loader caja caja/extensions-2.0/libcaja-python.so "python3-caja (Debian) or python-caja (Arch)"
echo "sjurygg is installed in $bin. Restart the file managers (nautilus -q) to load the extension."
old_daemon
case ":$PATH:" in
    *":$bin:"*) ;;
    *) echo "Add $bin to PATH to use the sjurygg command." ;;
esac
