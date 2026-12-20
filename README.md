# sjurygg

sjurygg casts local video, audio and image files from the Linux desktop to Google Cast and FCast receivers.

## What sjurygg does

You select files in the file manager, open the context menu, and select "Cast to Device" and a device. The computer
serves the files and the receiver plays them.

- A "Cast to Device" menu in Nautilus, Nemo, Caja, Dolphin and Thunar
  ([screenshot](#the-cast-to-device-menu-in-nautilus)).
- A device picker that shows the receivers on the network, and adds a receiver by IP address, host name or `fcast://`
  link ([screenshot](#the-device-picker)).
- A player window with the position, play and pause, next and previous, volume, subtitles and the queue
  ([screenshot](#the-player-window)). It follows the light or dark style of the desktop
  ([screenshot](#the-player-window-in-the-dark-style)).
- A Qt 6 and Kirigami player window for KDE Plasma ([screenshot](#the-player-window-on-kde-plasma)).
- When the receiver already plays a queue, a dialog asks: add the new files to the queue, or play them now
  ([screenshot](#the-queue-dialog)).
- Preferences for playback, conversion, devices and the network port ([screenshot](#the-preferences)).
- Google Cast receivers and FCast receivers (protocol v2, v3 and v4). Discovery on the local network, and devices
  that you add by hand.
- Direct play when the receiver can play the file. Else sjurygg converts the file to HLS with `ffmpeg` (VAAPI or
  `libx264`), in a `bwrap` sandbox.
- Images (JPEG, PNG, GIF, WebP, TIFF, HEIF, AVIF) that advance after some seconds, with a transition: fade, fade through
  black, slide or wipe.
- Text subtitles (embedded and side-car files), and burn-in of picture subtitles.
- MPRIS media controls, so the media keys and the desktop control playback. The computer does not suspend while a
  file plays.
- The `sjurygg` command line: `sjurygg devices`, `sjurygg cast`, `sjurygg status`, `sjurygg pause` and more
  (`sjurygg --help`).
- A message with the commands that open the port in the firewall, and "Open port…" with firewalld.

## Screenshots

The screenshots show test devices and test files.

### The "Cast to Device" menu in Nautilus

![The Cast to Device menu in Nautilus, with three devices](docs/images/nautilus-menu.png)

### The device picker

![The device picker with three devices and the field for an address](docs/images/picker.png)

### The player window

![The GTK player window while it plays the first file of a queue](docs/images/player-gtk.png)

### The player window in the dark style

![The GTK player window in the dark style](docs/images/player-gtk-dark.png)

### The player window on KDE Plasma

![The Qt and Kirigami player window](docs/images/player-qt.png)

### The queue dialog

![The dialog that asks to add the file to the queue or to play it now](docs/images/queue-dialog.png)

### The preferences

![The preferences window with the groups Playback, Conversion and Devices](docs/images/preferences-gtk.png)

## Who made sjurygg

sjurygg is written entirely by Claude (Anthropic's AI model), directed by the project owner.

Designers are welcome to suggest other logos and designs. Open an issue with your proposal.

## Requirements

| Kind | Support |
|---|---|
| Receivers | Google Cast, FCast (protocol v2, v3 and v4) |
| File managers | Nautilus, Nemo, Caja, Dolphin, Thunar |
| Desktops | GNOME 50 and later, KDE Plasma 6. Cinnamon, MATE and Xfce get the file-manager menu and the GTK windows. |
| Computer | Linux on x86_64 |
| Programs | `bubblewrap` (the sandbox of ffmpeg). `ffmpeg` and `ffprobe` to convert files (see [How to install ffmpeg](#how-to-install-ffmpeg)). |

On KDE Plasma, sjurygg opens the Qt windows when you installed `sjurygg-qt`. Else it opens the GTK windows. KDE Plasma
uses the GTK device picker.

## Install

Download the tarball or a package of your distribution from the
[releases](https://github.com/wireless-cable/sjurygg-cast/releases), or build sjurygg from the source. The build needs the
programs in [DEVELOPING.md](DEVELOPING.md#prerequisites).

A tag `v<version>` makes a GitHub release with the tarball, the deb, rpm and Arch packages, a `SHA256SUMS` file and
a build provenance attestation for each file. To check a downloaded file, put it in a folder with `SHA256SUMS`. Then,
in that folder, check the checksum and that the file comes from the release workflow of this repository:

```sh
sha256sum -c --ignore-missing SHA256SUMS
gh attestation verify <file> -R wireless-cable/sjurygg-cast
```

### Install into ~/.local

```sh
cargo build --release
sh packaging/tarball.sh
tar -xzf sjurygg-*.tar.gz
sh sjurygg-*/install.sh
```

`tarball.sh` writes `sjurygg-<version>-<arch>.tar.gz`. `install.sh` copies the files into `~/.local/bin` and
`~/.local/share` (or `$XDG_DATA_HOME` when it is an absolute path). Add `~/.local/bin` to `PATH` to use the `sjurygg`
command. Restart the file manager (for example `nautilus -q`) to load the menu.

`install.sh` gives a warning when a part cannot work, and goes on:

- Nautilus, Nemo, Caja: the Python extension loader of the file manager is missing (for example
  `dev-python/nautilus-python` on Gentoo). Then the file manager shows no "Cast to Device" menu.
- `sjurygg-qt`: a Qt library or the Kirigami QML module is missing. Then `install.sh` does not install `sjurygg-qt`,
  and sjurygg uses the GTK windows.

To remove sjurygg, run `sh sjurygg-*/install.sh --uninstall`. The settings in `~/.config/sjurygg` stay.

The first call starts the daemon `sjuryggd`. It stops 10 minutes after the last session and the last call.

### Install on Debian, Fedora or Arch Linux

Build the packages in a container of the distribution. Each command needs Docker.

```sh
sh packaging/ci/packages.sh deb
sh packaging/ci/packages.sh rpm
sh packaging/ci/packages.sh arch
```

The packages go into `packaging-out/deb`, `packaging-out/rpm` or `packaging-out/arch`. Run the install command in
that folder. On KDE Plasma, use the last column: it also installs the package `sjurygg-kde` with `sjurygg-qt`, which
needs Kirigami and the Qt Quick style `org.kde.desktop`.

| Distribution | Install | Install on KDE Plasma |
|---|---|---|
| Debian 13 | `sudo apt install ./sjurygg_*.deb` | `sudo apt install ./sjurygg_*.deb ./sjurygg-kde_*.deb` |
| Fedora 45 | `sudo dnf install ./x86_64/sjurygg-[0-9]*.rpm` | `sudo dnf install ./x86_64/sjurygg-*.rpm` |
| Arch Linux | `sudo pacman -U sjurygg-git-[0-9]*.pkg.tar.zst` | `sudo pacman -U sjurygg-*.pkg.tar.zst` |

The package `sjurygg` needs `bubblewrap` and recommends ffmpeg. For the menu of Nautilus, Nemo or Caja, install the
Python extension loader:

| Distribution | Nautilus | Nemo | Caja |
|---|---|---|---|
| Debian 13 | `python3-nautilus` | `nemo-python` | `python3-caja` |
| Fedora 45 | `nautilus-python` | `nemo-python` | `python3-caja` |
| Arch Linux | `nautilus-python` | `nemo-python` | `python-caja` |

Ubuntu 24.04 has no Kirigami for Qt 6, so there is no `sjurygg-kde` for it.

### Install on Gentoo

The overlay in `packaging/gentoo` has the live ebuild `media-video/sjurygg-9999`, which builds the `main` branch. As
root, in the root folder of the repository:

```sh
mkdir -p /etc/portage/repos.conf
printf '[sjurygg]\nlocation = %s/packaging/gentoo\n' "$PWD" > /etc/portage/repos.conf/sjurygg.conf
echo 'media-video/sjurygg **' >> /etc/portage/package.accept_keywords/sjurygg
emerge --ask media-video/sjurygg
```

| USE flag | Default | What it does |
|---|---|---|
| `kde` | off | Builds `sjurygg-qt`, the Kirigami windows for KDE Plasma |
| `nautilus` | off | Pulls in `dev-python/nautilus-python`. Without it, Nautilus shows no "Cast to Device" menu. |

For Thunar, put the `<action>` element of `/usr/share/sjurygg/sjurygg-cast.uca.xml` into `~/.config/Thunar/uca.xml`. Then
restart the file manager.

### How to install ffmpeg

sjurygg uses `ffmpeg` and `ffprobe` to convert files that the receiver cannot play. Without them, sjurygg still plays
the files that need no conversion. Install the ffmpeg package of your distribution, then cast the file again. You do
not have to restart sjurygg.

To convert video, ffmpeg must have an H.264 encoder: `h264_vaapi` (with a VAAPI driver for your GPU), `libx264`, or
`h264_nvenc` (not tested). It must also have a decoder for the video in the file, for example H.264 or HEVC.

| Distribution | Command | H.264 decoder | HEVC decoder | `libx264` | `h264_vaapi` |
|---|---|---|---|---|---|
| Debian 13 | `sudo apt install ffmpeg` | yes | yes | yes | yes |
| Ubuntu 24.04 | `sudo apt install ffmpeg` | yes | yes | yes | yes |
| Arch Linux | `sudo pacman -S ffmpeg` | yes | yes | yes | yes |
| Fedora 43, package `ffmpeg-free` | `sudo dnf install ffmpeg-free` | only `libopenh264` | no | no | yes |
| Fedora 43, RPM Fusion package `ffmpeg` | see below | yes | yes | yes | yes |
| Gentoo | `sudo emerge --ask media-video/ffmpeg` | yes | yes | with USE `x264` | with USE `vaapi` |

Each package in the table includes `ffprobe`.

Fedora: `ffmpeg-free` cannot convert HEVC files, and it converts other video only with VAAPI. Enable RPM Fusion as
[rpmfusion.org/Configuration](https://rpmfusion.org/Configuration) tells you, then replace the package:

```sh
sudo dnf swap ffmpeg-free ffmpeg --allowerasing
```

Gentoo: the desktop profiles turn on the USE flag `x264`. The USE flag `vaapi` is off by default. Turn it on for
`media-video/ffmpeg` to convert with the GPU.

### When the sandbox of ffmpeg does not work

sjurygg runs `ffmpeg` and `ffprobe` only in the `bwrap` sandbox. When `bwrap` is not installed or does not work,
sjurygg does not run them. Files that the receiver plays as they are still play. For each other file, the cast fails,
and the message tells the cause.

1. Install the `bubblewrap` package of your distribution, for example `sudo apt install bubblewrap`.
2. Ubuntu 24.04 and later: AppArmor can block the user namespace of `bwrap`. The message then shows a text such as
   "setting up uid map: Permission denied". Give `bwrap` an AppArmor profile that permits user namespaces:

   ```sh
   printf 'abi <abi/4.0>,\ninclude <tunables/global>\n\nprofile bwrap /usr/bin/bwrap flags=(unconfined) {\n  userns,\n\n  include if exists <local/bwrap>\n}\n' | sudo tee /etc/apparmor.d/bwrap
   sudo apparmor_parser -r /etc/apparmor.d/bwrap
   ```

3. Cast the file again. You do not have to restart sjurygg.

### Firewall

The receiver gets the files from the HTTP server of `sjuryggd`, on TCP port 47800. You can change the port in the
preferences. When the receiver does not connect within 10 seconds after a load, sjurygg shows a message with the port.
The message also shows the commands for firewalld, ufw and nftables that open and close the port. When firewalld runs, the player window also
offers "Open port…": sjurygg opens the port through firewalld, and polkit asks for the password.

## Privacy and network

sjurygg sends no telemetry. While a queue exists, the daemon runs an HTTP server on TCP port 47800, on the LAN address
that routes to the receiver. It answers only the receivers that have a queue, and each file has a URL with a random
token. Other network traffic goes only to the receivers and to mDNS for discovery. There are two exceptions. The first
is a web video address that a program sends with the D-Bus method `CastUrl`. The second is the D-Bus method
`CastYouTube`. It sends the video ID and the start position to `youtube.com`. It also sends the screen ID of the
Google Cast device and the lounge token that `youtube.com` gave for that screen. Last, it sends a random client ID, the
client name `sjurygg` and a fixed app string. It uses no Google account. Google also sees the IP address of the computer.

## Licence

Copyright (C) The sjurygg authors. GPL-3.0-or-later. See [COPYRIGHT](COPYRIGHT) and [LICENSE](LICENSE).

Google Cast is a trademark of Google LLC. sjurygg is not affiliated with Google, and Google does not endorse it. FCast
is a protocol of FUTO. sjurygg uses the FCast sender SDK, which has the MIT licence. The licences of the third-party
crates are in [THIRD-PARTY-LICENSES](THIRD-PARTY-LICENSES).
