#!/bin/sh
# Installs sjurygg into the system folders below the folder $1, for a distribution package: $1/usr/bin and
# $1/usr/share. The binaries come from the folder $2 (default target/release). sjurygg-qt is installed only when it is
# in $2. The Gentoo ebuild, the .deb (packaging/deb), the .rpm (packaging/rpm) and the PKGBUILD (packaging/arch) use
# this file: it is the only list of the system install. packaging/install.sh has the list for ~/.local. Run it from
# the repository root. It needs the gettext tools (msgfmt).
set -eu
dest="${1:?usage: stage.sh DESTDIR [BINDIR]}"
bins="${2:-target/release}"
id=io.github.wireless_cable.Sjurygg
share=$(mktemp -d)
trap 'rm -rf "$share"' EXIT
sh packaging/share.sh "$share"

for b in sjuryggd sjurygg sjurygg-gtk sjurygg-qt; do
    if [ "$b" = sjurygg-qt ] && [ ! -f "$bins/$b" ]; then continue; fi
    install -Dm755 "$bins/$b" "$dest/usr/bin/$b"
done
install -Dm644 "$share/$id.service" "$dest/usr/share/dbus-1/services/$id.service"
install -Dm644 "$share/$id.Picker.desktop" "$dest/usr/share/applications/$id.Picker.desktop"
# One extension file for Nautilus, Nemo and Caja. The loaders are nautilus-python, nemo-python and caja-python.
for fm in nautilus nemo caja; do
    install -Dm644 "$share/sjurygg.py" "$dest/usr/share/$fm-python/extensions/sjurygg.py"
done
# Thunar reads custom actions only from ~/.config/Thunar/uca.xml. The user copies the <action> element.
install -Dm644 "$share/sjurygg.uca.xml" "$dest/usr/share/sjurygg/sjurygg-cast.uca.xml"
for m in "$share"/locale/*/LC_MESSAGES/sjurygg.mo; do
    install -Dm644 "$m" "$dest/usr/share/locale/${m#"$share"/locale/}"
done
