# Developing sjurygg

This page is for people who build, run, debug or test sjurygg. For the design, read
[ARCHITECTURE.md](ARCHITECTURE.md). For what sjurygg must do, read [REQUIREMENTS.md](REQUIREMENTS.md).

<!-- TOC -->
- [Prerequisites](#prerequisites)
- [Build](#build)
- [Run the daemon on a private bus](#run-the-daemon-on-a-private-bus)
- [Debugging](#debugging)
  - [The log](#the-log)
  - [busctl on the private bus](#busctl-on-the-private-bus)
  - [Environment variables](#environment-variables)
  - [Fake receivers](#fake-receivers)
- [Test levels](#test-levels)
  - [The gate](#the-gate)
  - [The Windows build](#the-windows-build)
- [Off-screen GUI runs](#off-screen-gui-runs)
- [Project layout](#project-layout)
- [Requirement and test IDs](#requirement-and-test-ids)
  - [Document checks](#document-checks)
- [Translations](#translations)
- [Packaging](#packaging)
- [Regenerate the screenshots](#regenerate-the-screenshots)
<!-- /TOC -->

Run each command in the root folder of the repository. The commands are for a POSIX shell, and also work in zsh.

## Prerequisites

| Part | Needs |
|---|---|
| All crates | Rust 1.99 or later (`rust-version` in `Cargo.toml`) |
| `sjurygg-gtk` | The development files of GTK 4 (4.12 or later), libadwaita (1.5 or later) and gettext |
| `sjurygg-qt` | Qt 6 (`qtbase` and `qtdeclarative`, with `qmake6` in `PATH` or `QMAKE` set to its path), a C++ compiler, and `lld`, `mold` or `ld.gold` in `PATH` (GNU `ld.bfd` cannot link it). To run it: Kirigami 6 and the Qt Quick style `org.kde.desktop` (qqc2-desktop-style). |
| Integration tests (`--features it`) | `dbus-daemon`, `playerctl`, `bwrap` with `--ro-bind-fd` (0.10 or later, or 0.9.0-1ubuntu0.1 or later of Ubuntu 24.04), `prlimit`, `ffmpeg` and `ffprobe` with `libx264` |
| Test of the Nautilus extension | `dbus-run-session`, `python3` with PyGObject |
| `qmllint` | The `qmllint` of Qt 6 |
| `packaging/test_install.sh` | `cc`, `ldd`. Its D-Bus activation part needs `unshare -rn`, else it prints SKIP. |
| Off-screen GUI runs and screenshots | `Xvfb`, ImageMagick (`import`, `convert`), at-spi2-core and `libXtst` for the accessibility check |
| Translations | gettext (`xgettext`, `msgmerge`, `msgfmt`) |
| Packages | Docker |
| `cargo deny check licenses` | cargo-deny (`cargo install --locked cargo-deny --version 0.22.3`) |
| `THIRD-PARTY-LICENSES` | cargo-about 0.9.3 (`cargo install --locked cargo-about --version 0.9.3 --features cli`) and the network. Without cargo-about, the check prints a notice and passes. |

## Build

```sh
cargo build --workspace
```

The binaries go into `target/debug`: `sjuryggd` (the daemon), `sjurygg` (the command line), `sjurygg-gtk` and
`sjurygg-qt` (the windows).

A worktree of git needs its own target folder. Two worktrees that share `CARGO_TARGET_DIR` can run a test binary of the
other worktree.

## Run the daemon on a private bus

Do not use the session bus of your desktop: an installed `sjuryggd` can own the name there, and D-Bus activation can
start it. `tests/a11y/session.conf` makes a bus with no service folders, so no call starts a daemon. Use a temporary
`HOME` too: the daemon writes its settings and the Dolphin menu into it.

1. Start a shell on a private bus:

   ```sh
   HOME=$(mktemp -d) dbus-run-session --config-file=tests/a11y/session.conf -- sh
   ```

2. In that shell, start the daemon without discovery, and use the command line:

   ```sh
   SJURYGG_NO_DISCOVERY=1 target/debug/sjuryggd &
   target/debug/sjurygg devices
   ```

3. Start a fake Google Cast receiver in a second terminal, and add it as a device in the first one:

   ```sh
   cargo run -p fake-cast --example fake_cast_server -- 127.0.0.1:18009 30
   ```

   ```sh
   target/debug/sjurygg add-device cast://127.0.0.1:18009
   target/debug/sjurygg cast --device manual:127.0.0.1:18009 --wait sample.mp4
   ```

   `add-device` prints the device ID. `sample.mp4` is a video file of your own.

   The fake receiver accepts one client. It fetches each file once and reports `PLAYING`, and 30 seconds later
   `IDLE FINISHED`.

4. Type `exit`. The bus and the daemon stop.

## Debugging

### The log

`sjuryggd` writes its log to the journal, at level INFO. Without a journal, the log goes nowhere.

```sh
journalctl --user -t sjuryggd -f
```

### busctl on the private bus

In the shell of the private bus, give `busctl` the address of that bus:

```sh
busctl --address="$DBUS_SESSION_BUS_ADDRESS" tree io.github.wireless_cable.Sjurygg
busctl --address="$DBUS_SESSION_BUS_ADDRESS" call io.github.wireless_cable.Sjurygg /io/github/wireless_cable/Sjurygg io.github.wireless_cable.Sjurygg.Daemon1 ListDevices
```

### Environment variables

| Variable | Read by | What it does |
|---|---|---|
| `SJURYGG_NO_DISCOVERY=1` | `sjuryggd` | Starts no mDNS browser. Only manual devices are available. |
| `SJURYGG_CAST_TRACE=1` | `sjuryggd` | Logs each `MEDIA_STATUS`, `RECEIVER_STATUS` and `CLOSE` of a Google Cast receiver at INFO |
| `SJURYGG_DEBUG_PLAYLIST=1` | `sjuryggd` | Logs each request of the receiver, and the first HLS playlist of each conversion |
| `SJURYGG_SLIDESHOW_AUDIO=1` | `sjuryggd` | Adds a silent AAC track to each slideshow, for a receiver that does not play a video without audio |
| `SJURYGG_BUILD_COMMIT` | the build of `sjurygg-dbus` | The commit that `--version` shows: 7 hex digits (lower case), optionally with `-dirty`. The build ignores other values. Without a valid value, the build reads the commit with git, or shows `unknown`. `packaging/ci/packages.sh` sets it from the checkout. |
| `SJURYGG_LOCALEDIR` | the build of `sjurygg-dbus` | The folder of the `.mo` files when no folder next to the program has them (for distribution builds) |
| `SJURYGG_IT_FCAST_FP` | ignored `it` tests | The key fingerprint of the FCast desktop receiver for the tests against it |
| `SJURYGG_TEST_FFMPEG`, `SJURYGG_TEST_REMOTE_URL`, `SJURYGG_WIN_ALLOC`, `SJURYGG_WIN_ROLE` | Windows tests | The ffmpeg of the sandbox tests, a remote URL that the sandbox must block, and the helper roles of the job tests |
| `SJURYGG_TEST_ROOT` | `packaging/install.sh` | A root folder for the library checks. Only for `packaging/test_install.sh`. |

The build sets `SJURYGG_COMMIT` itself from `SJURYGG_BUILD_COMMIT` or git: the commit that `--version` shows.

### Fake receivers

| Fake | Where | Use |
|---|---|---|
| Google Cast receiver | crate `fake-cast` | The integration tests of `castv2` and `sjuryggd`. Its example `fake_cast_server` runs as a program (see [Run the daemon on a private bus](#run-the-daemon-on-a-private-bus)). |
| FCast receivers (v2, v3, v4) | the tests in `crates/sjuryggd/src/backend.rs` and `sessions.rs` | The `it` tests |
| sjuryggd | `tests/a11y/fake.py` | A fake daemon with three test devices and one playing queue, for the windows (accessibility check and screenshots) |
| sjuryggd | `crates/sjurygg-qt/tests/self_check.rs` | A fake daemon for the self-check of the Qt windows |

## Test levels

| Level | Prefix of the test ID | Command | In the gate |
|---|---|---|---|
| Unit tests | `UT-` | `cargo test --workspace` | yes |
| Integration tests against fake receivers, on localhost | `IT-` | `cargo test --workspace --features it` | yes |
| Device tests on a real receiver | `DT-` | `cargo test -p sjuryggd --features it -- --ignored <name>` | no |
| Manual checks | `MV-` | see the requirement | no |

### The gate

Each command must pass before a commit lands on `main`. Run each one alone and check its exit code.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --all-targets --features it -- -D warnings
cargo test --workspace
cargo test --workspace --features it
env -u DISPLAY -u WAYLAND_DISPLAY dbus-run-session --config-file=tests/a11y/session.conf -- python3 -I integrations/nautilus/test_sjurygg.py
sh tools/check-comments.sh
cargo deny check licenses
sh tools/third-party-licenses.sh --check
cargo build --workspace
sh packaging/test_install.sh
"${QMLLINT:-$(qmake6 -query QT_HOST_BINS)/qmllint}" --max-warnings 0 -I "${CARGO_TARGET_DIR:-target}/cxxqt/qml_modules" crates/sjurygg-qt/qml/*.qml
python3 -I po/extract.py --check
```

`qmllint` runs after `cargo build`, which writes the QML module types that it reads. Set `QMLLINT` to use another
`qmllint`.

CI does not run on GitHub. The only workflow of the repository is the release (`.github/workflows/release.yml`).
Run the gate on your machine before each push. `packaging/ci/gate.sh` runs the same gate in a `debian:forky`
container, as a user that is not root. It does not run the STE100 lint of the documents. Run the container:

```sh
docker run --rm --security-opt seccomp=unconfined --security-opt apparmor=unconfined \
    --security-opt systempaths=unconfined -v "$PWD:/src" -w /src debian:forky sh packaging/ci/gate.sh
```

The sandbox tests need these options: bwrap makes user namespaces and mounts `/proc`. Run it in a clone of the
repository, not in a `git worktree`, because the container must see the `.git` folder.

A test that needs a real receiver has `#[ignore]`, and is not in the gate. A cast to a real device makes the device
play. Run it only on your own device.

### The Windows build

The Windows build is not in the gate. It leaves out the Linux windows: *(untested)*

```sh
cargo build --target x86_64-pc-windows-gnu --workspace --exclude sjurygg-gtk --exclude sjurygg-qt
```

## Off-screen GUI runs

Run the windows on Xvfb, with a temporary `HOME` and a private bus. Never run them on the screen of your desktop for a
test.

- The Qt windows have a self-check without a screen (`QT_QPA_PLATFORM=offscreen`). It is part of
  `cargo test --workspace --features it`.
- The accessibility check prints the accessible names and the Tab order of the GTK windows against the fake daemon. It
  is not in the gate. Read the output: each `NONAME` line of a control is a gap.

  ```sh
  cargo build -p sjurygg-gtk
  sh tests/a11y/run.sh target/debug/sjurygg-gtk 117
  ```

- The screenshots: see [Regenerate the screenshots](#regenerate-the-screenshots).

## Project layout

| Path | Content |
|---|---|
| `crates/castv2/` | Google Cast client (library) |
| `crates/fake-cast/` | Fake Google Cast receiver for the tests |
| `crates/sjurygg-core/` | Queue, session states, media plan, settings (library, no I/O) |
| `crates/sjurygg-dbus/` | D-Bus interface types and the client proxy (library) |
| `crates/sjuryggd/` | The daemon |
| `crates/sjurygg/` | The command line |
| `crates/sjurygg-gtk/` | GTK 4 and libadwaita windows: the device picker, the player window, the preferences, the queue dialog |
| `crates/sjurygg-qt/` | Qt 6 and Kirigami windows for KDE Plasma: the player window, the preferences, the queue dialog |
| `crates/sjurygg-ui-model/` | The logic that `sjurygg-gtk` and `sjurygg-qt` share (library) |
| `crates/sjurygg-win/` | Windows parts: file checks and the ffmpeg sandbox (library) |
| `integrations/` | The Nautilus, Nemo and Caja extension (Python), the Thunar action, the `.desktop` and D-Bus service files |
| `packaging/` | `install.sh`, `tarball.sh`, the Debian, RPM and Arch files, the container builds |
| `po/` | Translations (German, Traditional Chinese) |
| `tests/a11y/` | The accessibility check and the fake daemon of the windows |
| `tests/shots/` | The screenshot script |
| `tests/windows/` | The Windows test runs |
| `tools/` | Checks and generators for the repository |
| `docs/design/` | UI mockups |
| `docs/images/` | The screenshots of the README |

## Requirement and test IDs

Each requirement in `REQUIREMENTS.md` has a stable ID `REQ-<AREA>-<NNN>`. An ID is never renumbered or used again.
Each requirement names its tests. A test has the ID of its level (`UT-`, `IT-`, `DT-`, `MV-`) or the name of the test
function, for example `it_cst_022_error_of_the_item_before_is_ignored`. The function name starts with the ID in lower
case. Search for a requirement in the code:

```sh
git grep -n REQ-NET-002
```

### Document checks

- `sh tools/check-comments.sh` fails when the source, the tests or the documents have a process label, for example
  the name of a review role or an issue number. Write the technical reason in a comment.
- The headings of `REQUIREMENTS.md` and `ARCHITECTURE.md` have numbers that a renumber script makes from placeholders
  (`## 1.`, `### 1.1`). Run it after you add or move a heading:

  ```sh
  gawk -f tools/renumber.awk REQUIREMENTS.md > REQUIREMENTS.md.tmp && mv REQUIREMENTS.md.tmp REQUIREMENTS.md
  ```

- The contents list of this page comes from `tools/toc.awk`. Run it after you change a heading:

  ```sh
  gawk -f tools/toc.awk DEVELOPING.md > DEVELOPING.md.tmp && mv DEVELOPING.md.tmp DEVELOPING.md
  ```

## Translations

All programs use the gettext domain `sjurygg`. `po/LINGUAS` lists the languages, `po/POTFILES` the files with
translatable text. After you change a text, make the template and merge it into each `.po` file:

```sh
python3 -I po/extract.py
```

Then translate the new entries in `po/de.po` and `po/zh_TW.po`. `zh_TW` uses Traditional Chinese with Taiwan usage. The
gate runs `python3 -I po/extract.py --check`: it fails when the code has a text that `po/sjurygg.pot` does not have,
or when a `.po` file has no translation for it.

## Packaging

| Package | Command | Output |
|---|---|---|
| Tarball for `~/.local` | `cargo build --release` then `sh packaging/tarball.sh` | `sjurygg-<version>-<arch>.tar.gz` |
| Debian, Fedora, Arch Linux | `sh packaging/ci/packages.sh deb` (or `rpm`, `arch`) *(untested)* | `packaging-out/<kind>/` |
| Gentoo | the overlay [`wireless`](https://github.com/wireless-cable/wireless-overlay), a separate project | see its README |

A tag `v<version>` starts `.github/workflows/release.yml`. The tag must be `v` and the version in `Cargo.toml`. The
workflow builds the tarball (`sh packaging/ci/gate.sh tarball` in a `debian:13` container) and the three packages
(`packaging/ci/packages.sh`), writes `SHA256SUMS`, attests the build provenance of each file and makes the GitHub
release. A tag with `-` (`v0.1.0-pre.1`) makes a pre-release. Check a file with
`gh attestation verify <file> -R wireless-cable/sjurygg-cast`. *(untested)*

`packaging/test_install.sh` makes a tarball from `target/debug`, installs it into a temporary `HOME` and checks the
files and the D-Bus activation.

For a published tarball, build without the paths of your home folder in the binaries: *(untested)*

```sh
RUSTFLAGS="--remap-path-prefix=$HOME=~" CFLAGS="-ffile-prefix-map=$HOME=~" CXXFLAGS="-ffile-prefix-map=$HOME=~" cargo build --release
```

## Regenerate the screenshots

The screenshots in `docs/images/` come from `tests/shots/run.sh`. It is not in the gate. It starts Xvfb, a private bus
and the fake daemon `tests/a11y/fake.py` with three test devices, and uses a temporary `HOME`. The Nautilus menu also
needs `nautilus` with nautilus-python, and `bwrap`.

```sh
cargo build -p sjurygg-gtk -p sjurygg-qt
sh tests/shots/run.sh docs/images 118
```

The second argument is the number of a free X server. Look at each image before you commit it: it must show no path, user
name, host name or real device name.
