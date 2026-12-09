# Copyright 2026 Gentoo Authors
# Distributed under the terms of the GNU General Public License v3

EAPI=8

RUST_MIN_VER="1.99.0"

inherit cargo git-r3 xdg

DESCRIPTION="Cast local files from the file manager to Google Cast and FCast devices"
HOMEPAGE="https://github.com/wireless-cable/sjurygg-cast"
EGIT_REPO_URI="https://github.com/wireless-cable/sjurygg-cast.git"

LICENSE="GPL-3+"
# The licenses of the crates for Linux (from cargo metadata).
LICENSE+=" Apache-2.0 Apache-2.0-with-LLVM-exceptions BSD ISC MIT Unicode-3.0 ZLIB"
SLOT="0"
# sjurygg-gtk is always built: it has the device picker, also for KDE Plasma and sjurygg-qt.
IUSE="kde nautilus"
# The tests need loopback servers, a fake receiver and ffmpeg with lame and x265. The project gate runs them.
RESTRICT="test"

DEPEND="
	>=gui-libs/gtk-4.12:4
	>=gui-libs/libadwaita-1.5:1
	kde? (
		dev-qt/qtbase:6[gui,widgets]
		dev-qt/qtdeclarative:6
	)
"
# ffmpeg converts the files that the receiver cannot play: with x264, or with VAAPI on the GPU.
# bwrap is the sandbox of ffmpeg and ffprobe (REQ-ARC-007, MUST).
RDEPEND="${DEPEND}
	sys-apps/bubblewrap
	sys-apps/dbus
	|| (
		media-video/ffmpeg[x264]
		media-video/ffmpeg[vaapi]
	)
	kde? (
		kde-frameworks/kirigami:6
		kde-frameworks/qqc2-desktop-style:6
	)
	nautilus? ( dev-python/nautilus-python )
"
BDEPEND="
	sys-devel/gettext
	virtual/pkgconfig
"

src_unpack() {
	git-r3_src_unpack
	# cargo_live_src_unpack runs cargo fetch in the current folder, so start it in the source tree.
	pushd "${S}" >/dev/null || die
	cargo_live_src_unpack
	popd >/dev/null || die
}

src_compile() {
	local pkgs=( -p sjuryggd -p sjurygg -p sjurygg-gtk )
	use kde && pkgs+=( -p sjurygg-qt )
	cargo_src_compile "${pkgs[@]}"
}

src_install() {
	# packaging/stage.sh is the one list of the system install (also for the .deb, the .rpm and the PKGBUILD).
	sh packaging/stage.sh "${ED}" "$(cargo_target_dir)" || die
	einstalldocs
}

pkg_postinst() {
	xdg_pkg_postinst
	elog "Restart the file managers (nautilus -q) to load the \"Cast to Device\" menu."
	elog "A sjuryggd of the old version exits when it casts nothing. The next call starts the new one."
	elog "Dolphin: sjuryggd writes its service menu into ~/.local/share/kio/servicemenus when it finds a device."
	elog "Thunar: put the <action> element of ${EPREFIX}/usr/share/${PN}/sjurygg.uca.xml into the <actions>"
	elog "element of ~/.config/Thunar/uca.xml."
	if ! use nautilus; then
		elog "Nautilus shows the menu only with dev-python/nautilus-python (USE=nautilus)."
	fi
}
