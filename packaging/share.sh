#!/bin/sh
# Writes the data files of sjurygg into the folder $1: the D-Bus service, the .desktop files, the file-manager
# extension, the Thunar action and the translations. packaging/tarball.sh and the Gentoo ebuild use it. Run it from the
# repository root. It needs the gettext tools (msgfmt).
set -eu
share="${1:?usage: share.sh FOLDER}"
mkdir -p "$share"
cp integrations/desktop/*.service integrations/nautilus/sjurygg.py "$share/"
# REQ-L10N-001: the translations of po/ (gettext tools). The fuzzy ones too: until a translator checks them, a
# translation that may be imperfect is better than English. The .desktop file gets its Name[de]= lines from po/.
for d in integrations/desktop/*.desktop; do
    msgfmt --desktop --use-fuzzy -d po --template="$d" -o "$share/${d##*/}"
done
# REQ-FMI-001: the Thunar custom action gets <name xml:lang="de"> and the other languages from po/ (ITS rules in
# po/its/). msgfmt writes BCP 47 tags (zh-Hant-TW), but Thunar compares xml:lang with the POSIX locale
# (xfce_locale_match): zh_TW.
GETTEXTDATADIRS=po msgfmt --xml --use-fuzzy -d po --template=integrations/thunar/sjurygg.uca.xml -o - |
    sed -E 's/xml:lang="([a-z]+)(-[A-Z][a-z]{3})?-([A-Z]{2})"/xml:lang="\1_\3"/' > "$share/sjurygg.uca.xml"
grep -v '^#' po/LINGUAS | while read -r lang; do
    [ -n "$lang" ] || continue
    mkdir -p "$share/locale/$lang/LC_MESSAGES"
    msgfmt --check --use-fuzzy -o "$share/locale/$lang/LC_MESSAGES/sjurygg.mo" "po/$lang.po"
done
