#!/bin/sh
# Makes the .deb packages sjurygg and sjurygg-kde (REQ-PKG-003) in the folder $1 (default .), from the binaries in
# target/release. Run it from the repository root on Debian 13 or later, after "cargo build --release". It needs
# dpkg-dev and the gettext tools. packaging/ci/packages.sh runs it in a container.
# sjurygg-kde has sjurygg-qt: so a desktop without KDE gets no Qt and no Kirigami.
set -eu
# The folders and files of the packages: 755 and 644, also with another umask of the caller.
umask 022
out="${1:-.}"
version=$(sh packaging/version.sh deb)
arch=$(dpkg --print-architecture)
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
sh packaging/stage.sh "$stage/sjurygg" target/release
install -Dm644 packaging/deb/copyright "$stage/sjurygg/usr/share/doc/sjurygg/copyright"
install -m644 LICENSE COPYRIGHT THIRD-PARTY-LICENSES "$stage/sjurygg/usr/share/doc/sjurygg/"
install -Dm644 packaging/deb/copyright "$stage/sjurygg-kde/usr/share/doc/sjurygg-kde/copyright"
mkdir -p "$stage/sjurygg-kde/usr/bin"
mv "$stage/sjurygg/usr/bin/sjurygg-qt" "$stage/sjurygg-kde/usr/bin/"

# The library packages of the binaries come from dpkg-shlibdeps. It needs a debian/control file.
mkdir -p "$stage/src/debian"
printf 'Source: sjurygg\n\nPackage: sjurygg\nArchitecture: any\n' > "$stage/src/debian/control"
shlibs() { # BINARY...: the Depends value of the libraries
    (cd "$stage/src" && dpkg-shlibdeps -O "$@") | sed -n 's/^shlibs:Depends=//p'
}
deps=$(shlibs "$stage"/sjurygg/usr/bin/*)
kdeps=$(shlibs "$stage/sjurygg-kde/usr/bin/sjurygg-qt")
[ -n "$deps" ] && [ -n "$kdeps" ] || { echo "deb/build.sh: dpkg-shlibdeps found no libraries" >&2; exit 1; }

control() { # PACKAGE DEPENDS [FIELD...]
    p=$1
    mkdir -p "$stage/$p/DEBIAN"
    {
        echo "Package: $p"
        echo "Version: $version"
        echo "Architecture: $arch"
        echo "Maintainer: The sjurygg authors <noreply@users.noreply.github.com>"
        echo "Section: video"
        echo "Priority: optional"
        echo "Homepage: https://github.com/wireless-cable/sjurygg-cast"
        echo "Installed-Size: $(du -sk "$stage/$p" | cut -f1)"
        echo "Depends: $2"
        shift 2
        for f in "$@"; do echo "$f"; done
    } > "$stage/$p/DEBIAN/control"
    dpkg-deb --root-owner-group --build "$stage/$p" "$out/${p}_${version}_$arch.deb" > /dev/null
    echo "$out/${p}_${version}_$arch.deb"
}
# ffmpeg converts the files that the receiver cannot play. The python3-* packages are the extension loaders of
# Nautilus, Caja and Nemo.
# bwrap is the sandbox of ffmpeg and ffprobe (REQ-ARC-007, MUST). The minimum versions of GTK and libadwaita (DEVELOPING.md)
# hold also when dpkg-shlibdeps finds lower ones. No bubblewrap minimum: Ubuntu 24.04 has 0.9.0.
# CVE-2026-87766 (before 0.12.0) is about symbolic links in a bound folder that an attacker controls: bwrap follows them
# when it makes a file there. sjurygg binds the system folders, its own transcode folder and, read-only, one regular media
# file. A regular file holds no link, so we infer from the public description that the CVE does not apply; no test of it.
# A bwrap without --ro-bind-fd (before 0.10; the update 0.9.0-1ubuntu0.1 has it) still gives the sandbox, but then ffmpeg
# can write to the media file that it reads and change its mode. ffmpeg 7:7.1.5 is in Debian 13;
# 7:7.1.6 of trixie-security also fixes CVE-2026-70632 (CFHD).
control sjurygg "$deps, libgtk-4-1 (>= 4.12), libadwaita-1-0 (>= 1.5), bubblewrap, dbus-user-session | dbus-x11" \
    "Recommends: ffmpeg (>= 7:7.1.5)" \
    "Suggests: python3-nautilus, python3-caja, nemo-python" \
    "Description: cast local files to Google Cast and FCast devices" \
    " sjurygg adds \"Cast to Device\" to Nautilus, Nemo, Caja, Dolphin and Thunar."
control sjurygg-kde "sjurygg (= $version), $kdeps, qml6-module-org-kde-kirigami, qml6-module-org-kde-desktop" \
    "Description: KDE Plasma windows of sjurygg" \
    " The player window, the preferences and the queue dialog of sjurygg, with Qt 6 and Kirigami."
