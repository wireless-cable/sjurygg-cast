# Copyright (C) The sjurygg authors
# The .rpm packages sjurygg and sjurygg-kde (REQ-PKG-003), for Fedora 45 and later. Build it in the repository root:
#   rpmbuild -bb --build-in-place --define "ver $(sh packaging/version.sh rpm)" --define "_rpmdir $PWD/out" packaging/rpm/sjurygg.spec
# packaging/ci/packages.sh runs it in a container.
# The Rust binaries have no debug information, so there is no debuginfo package.
%global debug_package %{nil}
# The C and C++ objects (ring, cxx-qt) must not be GCC LTO objects: rustc links them, and the link fails.
%global _lto_cflags %{nil}

Name:           sjurygg
Version:        %{ver}
Release:        1%{?dist}
Summary:        Cast local files to Google Cast and FCast devices
# The licenses of the crates for Linux, as in the Gentoo ebuild.
License:        GPL-3.0-or-later AND Apache-2.0 AND (Apache-2.0 WITH LLVM-exception) AND BSD-3-Clause AND ISC AND MIT AND Unicode-3.0 AND Zlib
URL:            https://github.com/wireless-cable/sjurygg-cast

BuildRequires:  cargo >= 1.99
BuildRequires:  rust >= 1.99
BuildRequires:  gcc-c++
# cxx-qt-build links the Qt object files with lld, mold or gold. GNU ld fails. The Fedora 45 image has none of them.
BuildRequires:  lld
BuildRequires:  gettext
BuildRequires:  pkgconfig(gtk4) >= 4.12
BuildRequires:  pkgconfig(libadwaita-1) >= 1.5
BuildRequires:  qt6-qtbase-devel
BuildRequires:  qt6-qtdeclarative-devel
Requires:       dbus
# bwrap is the sandbox of ffmpeg and ffprobe (REQ-ARC-007, MUST).
Requires:       bubblewrap
# ffmpeg converts the files that the receiver cannot play: ffmpeg-free of Fedora, or ffmpeg of RPM Fusion. Fedora 45
# ships ffmpeg-free 9.0.2, which fixes CVE-2026-70632 (CFHD) and CVE-2026-125244 (VVC).
Recommends:     (ffmpeg-free >= 9.0.2 or ffmpeg >= 9.0.2)
# The extension loaders of Nautilus, Nemo and Caja (Fedora 45: python3-caja 1.26.0).
Suggests:       nautilus-python
Suggests:       nemo-python
Suggests:       python3-caja

%description
sjurygg adds "Cast to Device" to Nautilus, Nemo, Caja, Dolphin and Thunar.

%package kde
Summary:        KDE Plasma windows of sjurygg
Requires:       %{name} = %{version}-%{release}
Requires:       kf6-kirigami
Requires:       kf6-qqc2-desktop-style

%description kde
The player window, the preferences and the queue dialog of sjurygg, with Qt 6 and Kirigami.

%build
cargo build --release --locked -p sjuryggd -p sjurygg -p sjurygg-gtk -p sjurygg-qt

%install
sh packaging/stage.sh %{buildroot} target/release

%files
%license LICENSE COPYRIGHT THIRD-PARTY-LICENSES
%{_bindir}/sjuryggd
%{_bindir}/sjurygg
%{_bindir}/sjurygg-gtk
%{_datadir}/dbus-1/services/io.github.wireless_cable.Sjurygg.service
%{_datadir}/applications/io.github.wireless_cable.Sjurygg.Picker.desktop
%{_datadir}/nautilus-python/extensions/sjurygg.py
%{_datadir}/nemo-python/extensions/sjurygg.py
%{_datadir}/caja-python/extensions/sjurygg.py
%{_datadir}/sjurygg/
%{_datadir}/locale/*/LC_MESSAGES/sjurygg.mo

%files kde
%{_bindir}/sjurygg-qt
