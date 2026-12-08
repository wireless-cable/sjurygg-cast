#!/bin/sh
# The gate of DEVELOPING.md in a debian:forky container, for a local run. The STE100 lint is not in it: it
# is a local tool. Debian 13 has ffmpeg 7.1, and the it tests need a newer ffmpeg (HEIC grids). Run it from the
# repository root:
#   docker run --rm --security-opt seccomp=unconfined --security-opt apparmor=unconfined \
#       --security-opt systempaths=unconfined -v "$PWD:/src" -w /src debian:forky sh packaging/ci/gate.sh [tarball]
# With "tarball", it does not run the gate. It builds the release binaries and writes the tarball (REQ-PKG-004) into
# target/ci/out, for .github/workflows/release.yml.
# As root, it installs the packages and makes the user b with the user ID of the checkout owner. Then it runs the gate
# as b, because the sandbox tests need unprivileged user namespaces (bwrap, unshare -rn). The docker seccomp profile
# blocks them, thus seccomp=unconfined. The masked /proc paths of docker stop the proc mount of bwrap, thus
# systempaths=unconfined. On Ubuntu hosts, also set kernel.apparmor_restrict_unprivileged_userns=0.
# CARGO_HOME and RUSTUP_HOME are in target/ci, in the checkout, so that the CI can cache them.
set -eu
if [ "$(id -u)" = 0 ]; then
    echo "::group::packages"
    apt-get update -qq
    DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
        build-essential ca-certificates git pkg-config rustup gettext gawk zsh iproute2 python3 python3-gi \
        dbus-daemon dbus-bin playerctl bubblewrap util-linux ffmpeg libgtk-4-dev libadwaita-1-dev \
        qt6-base-dev qmake6 qt6-declarative-dev qt6-declarative-dev-tools \
        qml6-module-org-kde-kirigami qml6-module-org-kde-desktop > /dev/null
    echo "::endgroup::"
    useradd -m -o -u "$(stat -c %u .)" b
    # The daemon keeps its temporary files in XDG_RUNTIME_DIR. The container has no login session that makes it.
    install -d -m 700 -o b -g b /run/user/b
    exec setpriv --reuid=b --regid=b --init-groups env HOME=/home/b XDG_RUNTIME_DIR=/run/user/b sh "$0" "$@"
fi

export CARGO_HOME="$PWD/target/ci/cargo" RUSTUP_HOME="$PWD/target/ci/rustup" CARGO_TERM_COLOR=always
step() {
    echo "::group::$*"
    "$@"
    echo "::endgroup::"
}
step rustup -q default stable
if [ "${1:-}" = tarball ]; then
    step cargo build --release --locked -p sjuryggd -p sjurygg -p sjurygg-gtk -p sjurygg-qt
    mkdir -p target/ci/out
    exec sh packaging/tarball.sh target/release target/ci/out
fi
step cargo fmt --all --check
step cargo clippy --workspace --all-targets -- -D warnings
step cargo clippy --workspace --all-targets --features it -- -D warnings
step cargo test --workspace
step cargo test --workspace --features it
step env -u DISPLAY -u WAYLAND_DISPLAY dbus-run-session --config-file=tests/a11y/session.conf -- \
    python3 -I integrations/nautilus/test_sjurygg.py
step sh tools/check-comments.sh
step python3 -I po/extract.py --check
# The renumber script is not in the repository yet. Without it, the check does not run.
if [ -f tools/renumber.awk ]; then
    for f in REQUIREMENTS.md ARCHITECTURE.md; do
        step sh -c "gawk -f tools/renumber.awk $f | diff - $f"
    done
else
    echo "::notice::renumber check skipped: tools/renumber.awk is not in the repository"
fi
# The licence checks: every crate has a licence of deny.toml, and THIRD-PARTY-LICENSES is the output of cargo-about.
# The binaries are in CARGO_HOME/bin, in the CI cache.
cargo deny --version > /dev/null 2>&1 || step cargo install -q --locked cargo-deny --version 0.22.3
cargo about --version > /dev/null 2>&1 || step cargo install -q --locked cargo-about --version 0.9.3 --features cli
step cargo deny check licenses
step sh tools/third-party-licenses.sh --check
step cargo build --workspace
step sh packaging/test_install.sh
step "$(qmake6 -query QT_HOST_BINS)/qmllint" --max-warnings 0 -I target/cxxqt/qml_modules crates/sjurygg-qt/qml/*.qml
# The public guard is a private tool: the public export does not have it.
if [ -f tools/public-guard.py ]; then
    step python3 -I tools/public-guard.py
else
    echo "::notice::public guard skipped: tools/public-guard.py is not in the repository"
fi
