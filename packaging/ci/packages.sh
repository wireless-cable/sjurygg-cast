#!/bin/sh
# Builds and checks the distribution packages (REQ-PKG-003, CI-PKG-003) in containers, from the files of this checkout.
# Usage, from the repository root:  sh packaging/ci/packages.sh deb|rpm|arch [OUT]
# 1. A container of the distribution builds the packages into OUT (default packaging-out/KIND).
# 2. A clean container of the same distribution installs them with its package manager. Then sjurygg --version and
#    sjuryggd --version must run, ldd must find every library of the four programs, and the Kirigami QML module of
#    sjurygg-qt must be installed.
# It needs docker. The containers are removed (--rm). The build trees have no git history of this checkout. Thus the
# build gets the commit of this checkout in SJURYGG_BUILD_COMMIT (for --version) and, for arch, SJURYGG_REV (for the
# package name).
set -eu
kind="${1:?usage: packages.sh deb|rpm|arch [OUT]}"
out="${2:-packaging-out/$kind}"
# The commit of this checkout for --version (a57db6b) and the Arch pkgver (r412.ga57db6b). "dirty" at the end: the files
# are not the files of that commit. Read it before mkdir: OUT can be in the checkout.
commit=$(git rev-parse --short=7 HEAD)
rev="r$(git rev-list --count HEAD).g$commit"
[ -z "$(git status --porcelain)" ] || { rev="$rev.dirty"; commit="$commit-dirty"; }
mkdir -p "$out"
out=$(cd "$out" && pwd)
bins="-p sjuryggd -p sjurygg -p sjurygg-gtk -p sjurygg-qt"
# The checked command of step 2, for each distribution.
check='for b in sjuryggd sjurygg sjurygg-gtk sjurygg-qt; do ! ldd /usr/bin/$b | grep "not found" || exit 1; done
find /usr/lib /usr/lib64 -path "*/qt6/qml/org/kde/kirigami/qmldir" 2> /dev/null | grep -q . || exit 1
sjurygg --version && sjuryggd --version'

case "$kind" in
    deb)
        image=debian:13
        build="apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
            build-essential ca-certificates dpkg-dev gettext pkg-config rustup libgtk-4-dev libadwaita-1-dev \
            qt6-base-dev qt6-declarative-dev > /dev/null && rustup -q default stable && \
            cargo build -q --release --locked $bins && sh packaging/deb/build.sh /out"
        install="apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq /out/*.deb > /dev/null"
        ;;
    rpm)
        image=fedora:45
        build="dnf -q -y install rpm-build 'dnf-command(builddep)' > /dev/null && \
            dnf -q -y builddep -D \"ver 0\" packaging/rpm/sjurygg.spec > /dev/null && \
            rpmbuild -bb --build-in-place --define \"ver \$(sh packaging/version.sh rpm)\" --define '_rpmdir /out' \
            packaging/rpm/sjurygg.spec > /dev/null"
        install="dnf -q -y install /out/*/*.rpm > /dev/null"
        ;;
    arch)
        image=archlinux:latest
        # makepkg does not run as root. The user b may run only pacman as root (makepkg -s installs the build needs).
        # The PKGBUILD clones a git copy of these files, not GitHub.
        build="pacman -Syu --noconfirm --needed -q base-devel git > /dev/null && useradd -m b && \
            git config --global init.defaultBranch main && git init -q && git add -A && \
            git -c user.name=b -c user.email=b@localhost commit -q -m build && mkdir /pkg && \
            sed 's|^source=.*|source=(\"sjurygg::git+file:///build\")|' packaging/arch/PKGBUILD > /pkg/PKGBUILD && \
            chown -R b /pkg /out && echo 'b ALL=(root) NOPASSWD: /usr/bin/pacman' > /etc/sudoers.d/b && \
            cd /pkg && su b -c 'git config --global --add safe.directory /build/.git && \
            SJURYGG_REV=$rev SJURYGG_BUILD_COMMIT=$commit PKGDEST=/out makepkg -s --noconfirm > /pkg/log 2>&1' || \
            { tail -40 /pkg/log; exit 1; }"
        # -Syu: a partial upgrade of the image breaks libraries (libcrypto.so.4 not found).
        install="pacman -Syu --noconfirm -q > /dev/null && pacman -U --noconfirm /out/*.pkg.tar.zst > /dev/null"
        ;;
    *)
        echo "packages.sh: unknown kind $kind" >&2
        exit 2
        ;;
esac

# Step 1. The files of the checkout without the ignored ones (target/), as a tar stream. A tracked file that is deleted
# in the work tree is not in it.
git ls-files -z -c -o --exclude-standard |
    xargs -0 -r sh -c 'for f do { [ -e "$f" ] || [ -h "$f" ]; } && printf "%s\0" "$f"; done; :' sh |
    tar --null -T - -cf - |
    docker run --rm -i -e SJURYGG_BUILD_COMMIT="$commit" -v "$out:/out" "$image" sh -c "mkdir /build && cd /build && \
        tar -xf - && $build; rc=\$?; chown -R $(id -u):$(id -g) /out; exit \$rc"
ls "$out"
# Step 2.
docker run --rm -v "$out:/out:ro" "$image" sh -c "$install && $check"
echo "$kind: installed in a clean $image container, --version runs"
