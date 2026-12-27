# sjurygg — Architecture

This document states the parts of sjurygg, how they connect, and the rules that keep them apart. It implements
[REQUIREMENTS.md](REQUIREMENTS.md). A requirement identifier in this text (`REQ-…`) names the requirement that a part
satisfies.

| | |
|---|---|
| **Diagrams** | Mermaid. GitHub shows them. A pandoc export shows them as code blocks. |

## Contents

<!-- TOC -->
- [1. Context](#1-context)
- [2. Repository and build units](#2-repository-and-build-units)
  - [2.1 Crates and what they may use](#21-crates-and-what-they-may-use)
  - [2.2 Windows](#22-windows)
- [3. Daemon internals](#3-daemon-internals)
  - [3.1 Modules](#31-modules)
  - [3.2 Concurrency](#32-concurrency)
  - [3.3 Backend interface](#33-backend-interface)
  - [3.4 Google Cast client (`castv2`)](#34-google-cast-client-castv2)
  - [3.5 FCast backend](#35-fcast-backend)
  - [3.6 Session states](#36-session-states)
  - [3.7 Content sources and the relay seam](#37-content-sources-and-the-relay-seam)
  - [3.8 Images and subtitles](#38-images-and-subtitles)
- [4. D-Bus interface](#4-d-bus-interface)
  - [4.1 `…Sjurygg.Daemon1` at `/io/github/wireless_cable/Sjurygg`](#41-sjuryggdaemon1-at-iogithubwireless_cablesjurygg)
  - [4.2 `…Sjurygg.Session1` at `/io/github/wireless_cable/Sjurygg/session/<n>`](#42-sjuryggsession1-at-iogithubwireless_cablesjuryggsessionn)
- [5. Cast flow](#5-cast-flow)
- [6. Front-ends](#6-front-ends)
- [7. Trust boundaries](#7-trust-boundaries)
- [8. Cross-cutting rules](#8-cross-cutting-rules)
  - [8.1 Errors](#81-errors)
  - [8.2 Logging](#82-logging)
  - [8.3 Settings](#83-settings)
  - [8.4 Installed files](#84-installed-files)
  - [8.5 Environment of the activated daemon](#85-environment-of-the-activated-daemon)
  - [8.6 Translations](#86-translations)
- [9. Test architecture](#9-test-architecture)
- [10. Decisions](#10-decisions)
<!-- /TOC -->

## 1. Context

sjurygg has one daemon and several thin clients. Only the daemon talks to the network, to `ffmpeg` and to the system
services.

```mermaid
flowchart LR
  subgraph Desktop["User session"]
    FM["File managers<br/>Nautilus, Nemo, Caja,<br/>Dolphin, Thunar"]
    UI["Player window and preferences<br/>GTK4 or Qt 6"]
    CLI["sjurygg CLI"]
    SHELL["Desktop media control<br/>GNOME Shell, Plasma, KDE Connect"]
    D["sjuryggd<br/>daemon"]
  end
  subgraph System["System services"]
    FW["firewalld"]
    PORTAL["xdg-desktop-portal<br/>notifications, inhibit"]
  end
  FF["ffmpeg / ffprobe<br/>child processes"]
  subgraph LAN["Local network (untrusted)"]
    CC["Google Cast devices"]
    FC["FCast receivers"]
  end
  FM -- "D-Bus" --> D
  UI -- "D-Bus" --> D
  CLI -- "D-Bus" --> D
  SHELL -- "MPRIS" --> D
  D -- "D-Bus, polkit" --> FW
  D -- "D-Bus" --> PORTAL
  D --> FF
  D -- "mDNS, TLS :8009" --> CC
  D -- "mDNS, TCP/TLS :46899" --> FC
  CC -- "HTTP GET :47800" --> D
  FC -- "HTTP GET or FCompanion" --> D
```

| Rule | Requirement |
|---|---|
| Only `sjuryggd` opens network connections, runs `ffmpeg` and calls system services. | REQ-ARC-001, REQ-FMI-040 |
| The D-Bus session bus starts `sjuryggd` on the first call. | REQ-ARC-002 |
| `sjuryggd` exits 10 minutes after the last session and the last call (`dbus_api::idle_exit`). A client holds the daemon with its calls. A client that only listens to signals does not hold it. A call of the daemon to itself (the Dolphin menu, after each device change) does not count. | REQ-ARC-003 |

## 2. Repository and build units

One Cargo workspace holds all Rust code. The Python and Thunar files are plain data files that the build installs. The daemon writes the Dolphin menu itself.

```
sjurygg/
  Cargo.toml                  workspace
  crates/
    castv2/                   own Google Cast client (library)
    fake-cast/                fake Google Cast receiver for integration tests (test only)
    sjurygg-core/             queue, session states, media plan, settings (library, no I/O)
    sjurygg-dbus/             D-Bus interface types and the client proxy (library)
    sjurygg-win/              the Windows calls that need `unsafe` (library, Windows only), sjurygg-sandbox.exe
    sjuryggd/                 the daemon (binary)
    sjurygg/                  the CLI (binary)
    sjurygg-ui-model/         the logic of the player window, without a toolkit (library)
    sjurygg-gtk/              GTK4 + libadwaita windows (one binary with modes)
    sjurygg-qt/               Qt 6 + Kirigami player window through cxx-qt (library, small binary, QML)
  integrations/
    nautilus/sjurygg.py       one extension file for Nautilus, Nemo and Caja
    nautilus/test_sjurygg.py  test of the extension, in the gate
    thunar/sjurygg.uca.xml    custom action snippet
    desktop/                  picker .desktop file (io.github.wireless_cable.Sjurygg.Picker.desktop),
                              D-Bus service file (io.github.wireless_cable.Sjurygg.service), metainfo (not yet)
  po/                         one gettext domain "sjurygg": en, de, zh_TW (§8.6)
  packaging/                  install.sh, tarball.sh, test_install.sh (the ~/.local install); share.sh (the data
                              files); stage.sh (the one list of the system install, for deb/, rpm/, arch/ and the
                              ebuild in the overlay `wireless`); ci/packages.sh (builds and checks deb, rpm, arch in containers); flatpak
                              (not yet)
  docs/design/                mockups
```

### 2.1 Crates and what they may use

```mermaid
flowchart TB
  core["sjurygg-core<br/>no I/O"]
  castv2["castv2"]
  dbus["sjurygg-dbus"]
  d["sjuryggd"]
  cli["sjurygg"]
  gtk["sjurygg-gtk"]
  qt["sjurygg-qt"]
  model["sjurygg-ui-model"]
  sdk[["fcast-sender-sdk<br/>(external)"]]
  d --> core
  d --> castv2
  d --> dbus
  d --> sdk
  d --> win["sjurygg-win<br/>Windows only"]
  dbus --> win
  cli --> dbus
  gtk --> dbus
  qt --> dbus
  gtk --> model
  qt --> model
  model --> dbus
  dbus --> core
```

| Crate | Responsibility | Main external crates |
|---|---|---|
| `sjurygg-core` | Queue, session state machine, media plan (direct play or transcode), capability table, settings model, `device` module (name sanitising, address preference of REQ-DSC-003). Pure logic. | `serde`, `toml`, `thiserror` |
| `castv2` | CASTV2 client: TLS, framing, heartbeat, receiver and media namespaces, text tracks. | `tokio`, `tokio-rustls`, `prost`, `serde_json`, `thiserror`, `tracing` |
| `fake-cast` | Scripted Google Cast receiver on localhost. Test only (`publish = false`). A dev-dependency of `castv2`. | `castv2`, `tokio-rustls`, `prost`, `serde_json`, `tokio` |
| `sjurygg-dbus` | Interface definitions, value types, client proxy, and the user texts of the `Session1.Error` codes (`error_text`, REQ-UI-030), so that all clients show the same texts. The only contract between the daemon and the clients. `peer` and `connect()`: the peer transport (Windows pipe). | `zbus` (`p2p`), `tokio`, `async-trait`, `sjurygg-win` (Windows) |
| `sjuryggd` | Discovery, sessions, HTTP server, transcoder, MPRIS, notifications, inhibit, firewall, settings file. | `tokio`, `fcast-sender-sdk`, `mdns-sd`, `axum`, `tower-http`, `mpris-server`, `tracing-journald`, `if-addrs` |
| `sjurygg-win` | Windows only, empty on Unix. The one crate with hand-written `unsafe`. It reads the user SID and the SID at the other end of a pipe. It makes the named pipe with an access list for that SID. It gives the path of an open file (`GetFinalPathNameByHandleW`). The module `sandbox` is the launcher `sjurygg-sandbox.exe` (a `[[bin]]`). On Unix the launcher only exits with 125. Each `unsafe` block has a `SAFETY` comment (clippy `undocumented_unsafe_blocks`). | `windows-sys`, `tokio` |
| `sjurygg` | CLI of REQ-CLI-001. | `clap` |
| `sjurygg-gtk` | One binary with modes: `--picker` (device picker), `--player [DEVICE-ID]` (player window), `--ask-queue --device <ID> -- <files>` (the dialog of mockup 3 alone, REQ-CST-021), `--ask-queue --device <ID> --print-choice` (the dialog with no cast, REQ-WEB-060) and `--preferences` (preferences window, REQ-SET-001). On GNOME and other non-KDE desktops. zbus runs on one tokio thread, GTK on the main thread. | `gtk4`, `libadwaita`, `tokio`, `futures-util`, `gettext-rs` |
| `sjurygg-ui-model` | The logic of the player window without a toolkit. It gives the controls for a session status, the time text and the queue rows. It also gives the subtitle choices, the position count and the status from `GetAll`. The module `follow` has the D-Bus tasks of the window: the session list and the watch of one session. They send `Event`s to the window. `follow::pick` chooses the session to show, `follow::wanted_after_down` keeps the device when the daemon leaves, and `subtitle_update` keeps the chosen track. The crate also has the texts of both windows (`explain`, `NOT_RUNNING`, `NOTHING_CASTING`, `CAST_HINT`, `CONVERTING`). The module `firewall` has the action of the error `FetchBlocked` (REQ-NET-010, REQ-NET-011): `Blocked::of_error` checks the port and the zone. `why` and `commands` give the dialog text. `open` calls `Session1.OpenFirewallPort` on its own connection with a limit of 2 minutes. `result` gives the banner after the call. The module `prefs` has the values of the preferences window, their ranges and texts. The module `queue` has the dialog of mockup 3: its text, the device and item for it, the cast with the choice and the `--ask-queue` argument check. The GTK and the Qt windows use it. Its unit tests need no screen. | `tokio`, `futures-util` (and `sjurygg-dbus`) |
| `sjurygg-qt` | Linux only. The windows with Kirigami on KDE Plasma, with the command lines of `sjurygg-gtk`: `--player [[--] DEVICE-ID]` (mockup 7), `--preferences` (mockup 8, part B) and `--ask-queue` (mockup 3). `bridge.rs` has the cxx-qt objects `Player`, `Prefs` and `QueueDialog`. Their code is in `player.rs`, `prefs.rs` and `queue.rs`, and the windows are `qml/Main.qml`, `qml/PrefsWindow.qml` and `qml/QueueWindow.qml`. A library with a small `main.rs`, so that the `it` test links the cxx-qt code. The Windows build excludes it. | `cxx-qt`, `cxx-qt-lib`, `zbus` (and `sjurygg-dbus`, `sjurygg-ui-model`) |

`castv2` has its own `CastMessage` type with the derive macro of `prost`. The build generates no protobuf code.

Dependency rules:

1. `sjurygg-core` has no dependency on `tokio`, `zbus` or any network crate. Unit tests of the logic need no runtime.
2. Clients (`sjurygg`, `sjurygg-gtk`, `sjurygg-qt`, the Python extension) depend only on `sjurygg-dbus` or on the
   D-Bus interface. The windows also use `sjurygg-ui-model`, which depends only on `sjurygg-dbus`. They never depend on `sjuryggd`, `castv2` or the SDK.
3. Only `sjuryggd` depends on `fcast-sender-sdk`. The SDK is used with `default-features = false` and the features
   `fcast` and `discovery`. sjurygg does not use the SDK feature `chromecast` (REQ-ARC-004).
4. Only `sjuryggd` depends on `mdns-sd`. It browses `_googlecast._tcp` with this crate directly. It uses the same crate
   and version as the SDK, because the SDK browses `_googlecast._tcp` only with its `chromecast` feature, which stays
   off (REQ-ARC-004).
5. The daemon makes one `CastContext` for all FCast devices. No other runtime is in the build
   (REQ-ARC-004).
6. Hand-written unsafe code is only in `sjurygg-win`. `sjurygg-qt` allows unsafe only in `mod bridge`, for the code that the cxx-qt macro makes. That module has no hand-written unsafe block. The workspace sets `unsafe_code = "forbid"` for all other crates. `sjurygg-qt` sets `unsafe_code = "deny"`, and the test `only_the_bridge_macro_has_unsafe` keeps the rule true.

### 2.2 Windows

`sjurygg`, `sjuryggd` and the libraries build for `x86_64-pc-windows-gnu` (a cross-build with rustup
and MinGW, not in the gate). The unit tests of `sjurygg-win`, `sjurygg-dbus` and
`sjuryggd` (without `it`) run under wine. The `sjuryggd` tests that need Unix links, file modes or sysfs are
`cfg(unix)`. `sjurygg-gtk` and `sjurygg-qt` are not part of the Windows build: the build command has
`--exclude sjurygg-gtk --exclude sjurygg-qt`.
On Windows, the daemon has no `bus`, `inhibit`, `mpris`, `notify` and `servicemenu` modules (`cfg(unix)`). The
settings are in `%APPDATA%\sjurygg\`, the run folder is `%LOCALAPPDATA%\sjurygg\run\`, and the log goes to
`%LOCALAPPDATA%\sjurygg\sjuryggd.log` ([Logging](#82-logging)). A `file://` URI must name a drive path (`file:///C:/…`): the daemon refuses every other form
(`windows_drive_path`).

Open files on Windows (B1, B2, B5). `sjurygg_win::open_checked` opens a file and compares the path of the open
handle (`GetFinalPathNameByHandleW`) with the canonical folder and the name. So a link as the last part fails, as with
`O_NOFOLLOW`. `sources::open_media` then compares the path of the open handle with the checked canonical path, as on
Unix, and that finds a link in a folder part. sjurygg does not use `FILE_FLAG_OPEN_REPARSE_POINT`, because OneDrive
files are reparse points too. While the daemon has a queue item open, other programs can only read it: nobody can
change, rename or remove it. The HTTP server has the same lock on an HLS segment, but only from its check until
`ServeFile` opens the segment again. At other times ffmpeg can remove old segments. When ffmpeg tries to remove
a segment during the lock, the segment stays until the item ends.
`platform::fd_path` is the path of the open handle, and the HTTP server opens it again. `platform::read_at` puts the
file offset back after `seek_read`.

ffmpeg on Windows (B5). The input is `-fd 0 -i fd:` with `-protocol_whitelist fd`. The open file is standard input,
and the `fd` protocol can seek in it, so an MP4 with the index at the end plays. `pipe:0` cannot seek. There is
no `bwrap`. Each tool runs through the launcher `sjurygg-sandbox.exe`
(`sjurygg_win::sandbox`). The daemon finds the launcher next to `sjuryggd.exe`, never in `PATH`.
The launcher starts the tool in the AppContainer `sjurygg.ffmpeg` with no capabilities, and in a job of its own. The
B5 row "Sandbox on Windows" gives the details. The sandbox fails closed. Before the first run of a tool, the daemon
runs `tool -version` through the launcher. When the launcher is missing or the test run fails, the tool does not run,
and the error names the cause. The daemon keeps only a passed test run. `planner::spawn_confined` also puts each
launcher into an outer job (`sjurygg_win::Job`, one for each memory limit of `planner::Job::limits`). When the
daemon ends, this job ends the launcher, and the job of the launcher ends the tool. Wine does not apply the memory
limit of a job. The VM tests T1 to T10 (`t_win_*` in `planner.rs`) test the launcher.

Release rule: no Windows release before the sandbox passes T1 to T10 in a Windows test VM.

The run folder and the settings folder get the access list of `%LOCALAPPDATA%` and `%APPDATA%`: SYSTEM,
Administrators and the user only, inherited. This is the same as mode 0700 with root on Unix, so sjurygg sets no
access list of its own. The daemon does not accept UNC paths.

## 3. Daemon internals

### 3.1 Modules

```mermaid
flowchart LR
  subgraph sjuryggd
    API["dbus_api<br/>Daemon1, Session1"]
    MPRIS["mpris<br/>one player per session"]
    REG["devices<br/>registry"]
    DISC["discovery<br/>SDK mDNS + mdns-sd"]
    MGR["manager<br/>device to session"]
    SM["sessions<br/>one actor per device"]
    PLAN["planner<br/>ffprobe + capability table"]
    TX["transcoder<br/>ffmpeg to HLS"]
    SRC["sources<br/>open, plan, publish"]
    IMG["image<br/>probe, convert"]
    SUBS["subs<br/>text tracks, WebVTT"]
    HTTP["http<br/>token + IP filter"]
    COMP["companion<br/>FCompanion"]
    CB["backend: castv2"]
    FB["backend: fcast"]
    SYS["system<br/>firewall"]
    NTF["notify<br/>one notification per session"]
    INH["inhibit<br/>one suspend inhibit"]
    CFG["settings<br/>TOML file"]
    SVC["servicemenu<br/>Dolphin menu"]
  end
  API --> MGR
  API --> REG
  API --> CFG
  MGR --> SM
  MGR --> CFG
  DISC --> REG
  SM --> SRC
  SRC --> PLAN
  SRC --> TX
  SRC --> IMG
  SRC --> SUBS
  SM --> SUBS
  TX --> PLAN
  SM --> TX
  SRC --> HTTP
  HTTP --> TX
  SRC --> COMP
  SVC -- "ListDevices" --> API
  SM --> CB
  SM --> FB
  SM --> SYS
  SM --> MPRIS
  SM --> NTF
  SM --> INH
```

| Module | Does |
|---|---|
| `discovery` | Browses `_googlecast._tcp` with `mdns-sd` directly. Browses `_fcast._tcp` with the SDK's mDNS browser. Sends add, change and remove events to `devices` through a queue of 1024 events. When the queue is full, the browsers drop events (an mDNS flood from the LAN). When a browser ends, it starts again after 30 s, and the devices and the sessions stay. A device that leaves in these 30 s gives no goodbye to the new browser. It stays in the list until the daemon ends, or until it returns and says goodbye. One mDNS packet from the LAN can end both browsers: `mdns-sd` 0.20.3 panics on a truncated HINFO record. `mdns-sd` 0.21.2 has no such panic, but the SDK needs 0.20. |
| `devices` | Holds discovered and manual devices. A discovered device keeps only its LAN addresses (`devices::on_lan`). These are the addresses of the host name rule (private IPv4, link-local, IPv6 ULA) and the addresses in a subnet of a LAN interface. An announce can name any address, for example an internet host or `127.0.0.1`. A private address stays also behind an mDNS reflector, a bridge, a bond or a VLAN. A device with no address that stays is not added. A discovered device keeps at most 16 addresses: the first ones in the order of the address selection below. The registry keeps at most 256 discovered devices. At the limit it refuses a new discovered device, and a known device still updates. Manual devices do not count. Probes manual devices. Emits `DevicesChanged`. Selects the address of a device (REQ-DSC-003). The order is: a private IPv4 address, another IPv4 address, IPv6. In each class, an address in the subnet of a LAN interface comes first. The address value breaks a tie, so the order of the mDNS answers has no effect. A LAN interface is up, is not loopback, and has a `/sys/class/net/<name>/device` link (`if-addrs`). A docker bridge, a veth and a VPN tunnel have no such link. A link-local address is never in a subnet. `devices` uses a link-local address, and after it a loopback address, only when the device has no other address. The media URL host is the local address of the route to the selected address (REQ-NET-004). |
| `manager` | Gets each `Cast` from `dbus_api` and keeps the map from device ID to session. It gives out the session IDs. A `Cast` to a device that has a running session goes to that session. Otherwise the manager starts a session. It turns a `Device` into a `Target` (address, port, protocol). A manual device with no protocol has one by port: 8009 is Cast and 46899 is FCast. A manual device with no protocol and no port gets a parallel TCP probe of both ports, and Cast wins when both answer. Another port is refused. A host name is resolved with a limit of 3 s, and only a LAN address is accepted (private IPv4, link-local, IPv6 ULA). The manager also bridges the state and the errors of a session to the `Session1` object. See [Concurrency](#32-concurrency). |
| `sessions` | One actor task per device that has a queue. It owns the queue, the backend connection and the state machine of [Session states](#36-session-states). In a slideshow, it gets the current item from the position of the stream. |
| `planner` | Runs `ffprobe` on a file that `sources` opened, and gives the result as a `Probe` (REQ-MED-001). `planner::command_on` makes the command of each `ffmpeg` and `ffprobe` run on a file, and `planner::command` of each other run (REQ-ARC-007, B5). Both use the sandbox. It reads `format.duration` too. The decision for direct play or transcode is in `sjurygg-core` (`plan`) (REQ-MED-002). `DEMUXERS` is one list of demuxer names. `ffprobe` gets it as `-format_whitelist`. `ffmpeg` gets one name of it as `-f`. No other format opens (B5). Every `ffprobe` and `ffmpeg` run has one input path: the constant `INPUT` (`file:/proc/self/fd/0`), the options of `input_args(demuxer, max_pixels)`, and `run_ffprobe` or `run_ffmpeg_to_file` to start the tool. `input_args` sets `-protocol_whitelist file`, `-format_whitelist`, `-codec_whitelist` of `DECODERS`, `-max_pixels` and `-max_pixels:s 8294400` (a picture subtitle of 4K at most). A fixed `-f` stays with its whitelist as a second guard. `DECODERS` holds decoder names: the codecs of the planner, the usual codecs of the containers of `DEMUXERS`, cover art, the images and the subtitles. A decoder with a known CVE (CFHD, MagicYUV, VVC) does not open. Legacy codecs of WMV, FLV, AVI, WAV and Ogg files stay in the list. ffprobe then fails for the whole file, so a file with a stream of another codec does not play. `MAX_PIXELS` is 100 MP for one decoded picture. `parse` refuses a video with size 0 or more than `MAX_PIXELS` as `ProbeError::TooLarge`: over `-max_pixels`, `ffprobe` reports size 0. A missing tool is `ProbeError::Missing` (REQ-MED-014). `run_ffprobe` reads at most 1 MiB of output. More is `ProbeError::Failed`. `SUBTITLE_DEMUXERS` (`srt`, `ass`, `webvtt`) are not in `DEMUXERS`. A run uses one of them only with a fixed `-f`, and it is then alone in the whitelist. `vobsub` stays out, because it opens the `.sub` file by name, so `.idx` and `.sub` pairs are not supported. Direct play needs one of these container and codec pairs. MP4 with H.264 or HEVC and AAC or MP3. WebM with VP8 or VP9 and Vorbis. MP3. The daemon uses one capability table (Chromecast 3rd gen) for every device. It does not read the device model or the FCast v4 receiver capabilities yet. The containers AVI, MPEG-PS, ASF and FLV are known to the planner and always transcode. |
| `transcoder` | `crates/sjuryggd/src/transcode.rs` (REQ-MED-010 … REQ-MED-013). Runs `ffmpeg` on the file that `sources` opened. `ffmpeg` reads it as `file:/proc/self/fd/0` with `-nostdin`, `-protocol_whitelist file` and `-f` from `planner::DEMUXERS`. It reads at the play speed (`-readrate 1 -readrate_initial_burst 10`) and uses `-fps_mode vfr`. When 40 s or less of the item is left after the start position, the burst is that time plus 1 s, rounded up. Thus `ffmpeg` writes `#EXT-X-ENDLIST` about 2 s after the start. The receiver does not stay at the live edge of the playlist, where it buffers before the first sound. With a probed duration of at most 24 h and an encoded video, the transcode is VOD. The daemon makes `index.m3u8` itself and keeps it in memory, with `#EXT-X-PLAYLIST-TYPE:VOD`, all segments of the item and `#EXT-X-ENDLIST`. The duration is the shorter one of the video stream and the container, because `ffmpeg` cuts only at video key frames. The playlist has floor((d − 1) / 4) + 1 segments. In a VOD run, the forced key frames at each 4 s are the only key frames (`-g 100000`, `-sc_threshold 0` for `libx264`, `-forced-idr 1` for NVENC). `-hls_time 1` makes a cut at each of them, so the index of a segment is the index of its key frame. `ffmpeg` forces no key frame after the start of the last segment, so the rest of the item stays in it. `ffmpeg` writes its own playlist as `ff.m3u8`, which the server does not serve. A request for a segment that is not in the folder waits for it, at most 20 s, then gets 503. A segment can be before the running `ffmpeg`, or after the segment that it writes now (more than 1 after its newest one). Then the request asks the session to start `ffmpeg` again at that segment (`-ss`, `-start_number`, `-output_ts_offset`). A restart takes 1 to 3 s to play (FCast Receiver Desktop, VAAPI). A wait for a later segment takes 4 s for each segment at the play speed. After a seek the receiver wants 3 segments before it plays. In normal play the receiver asks for one segment at a time. A slow encoder at the start must not cause a restart. So before a run has written 3 segments, a request can wait for 2 more segments. The first run of the item is the same rule. After a run ended with success, a segment past its newest one gets 404 and starts no restart. The segments of each run then have the names and times of the whole item. With an input `-ss`, a copied audio stream starts at the source key frame before the start, but an encoded video starts at the start. So an encoded video with copied audio and a start over 0 gets `-copypriorss:a 0`, which drops the audio before the start. Without it, the first segment holds up to one GOP of audio before its video. Then the TV plays the audio late by that time until the item ends. A request past the last segment gets 404, and so does a segment that a finished run did not write. A receiver that then stops with an error ends the item, and the next item plays. A copied video keeps the key frames of the source, so the daemon cannot name its segments before `ffmpeg` cuts them. That transcode stays live as follows, and so does a transcode without a probed duration. For such a live item, `start` returns only when the playlist has `#EXT-X-ENDLIST`, at most after 10 s. That is about 2 s with VAAPI. A slow software encode can use the whole 10 s, and the item then starts as live. The reason: a playlist without `#EXT-X-ENDLIST` and without `#EXT-X-PLAYLIST-TYPE` is a live stream for the Cast receiver (Shaka Player). Shaka moves the seek window of a live stream at the speed of the clock from its first read of the playlist. When the receiver buffers, the window start passes the play position, and Shaka jumps forward. Thus a short item loses part of its play time. A longer live item starts as a live stream. The limit of 40 s keeps the whole item in the list of 60 s, with a margin of two segments. The output is HLS with segments of 4 s, `-hls_list_size 15` and the flags `delete_segments+temp_file+independent_segments`. The window slides, so the folder holds about 70 MB at 8 Mb/s. A copied video has the bit rate and the key frames of the source, so its folder is larger. Every 5 s, and when `ffmpeg` ends, the daemon adds the sizes of the files in the folder. Each file counts 1 MiB more than its size, so the number of files has a limit too. When the total is more than 2 GiB, the daemon stops `ffmpeg` and the item fails. The same applies when the folder has a subfolder, or when the daemon cannot read it. The limit does not cover a file without a name that the tool still holds open. It also does not cover the data that the tool writes between two checks (up to 5 s). A runtime tmpfs that is smaller than this limit can be full before the limit applies. The folder has mode 0700 under `$XDG_RUNTIME_DIR`. The daemon removes it when the item ends. The session watches the `ffmpeg` exit (see [Session states](#36-session-states)). In a live transcode, a pause longer than `MAX_PAUSE` (42 s) restarts the transcode on resume. The encoder is VAAPI (one try for each render node), NVENC or `libx264`. A test encode of 1 frame picks it once for each daemon, and again only when the `gpu` setting changes. A picture with a side below 128 px uses `libx264`. At start, after the daemon has the bus name, it removes the old `sjurygg-*` folders. `start_show` makes the stream of a slideshow ([Images and subtitles](#38-images-and-subtitles)). |
| `sources` | Opens a queue item, probes it, plans it, and publishes it on `http`: the file, or the HLS folder of a transcode. `plan_media` plans a video or audio file. `plan_image` plans an image ([Images and subtitles](#38-images-and-subtitles)). `prepare_show` finds the images in sequence and publishes their stream (REQ-CST-023). A failure is a `PrepareError`: `ToolMissing` (REQ-MED-014) or `Text`. Without `ffprobe`, a file plays by its extension when it is MP4, M4V, WebM or MP3. An image plays as it is when its format is JPEG, PNG, GIF or WebP. This is the one REQ-MED-014 fallback. Any other file fails with the text that says how to install `ffmpeg`. See [Content sources and the relay seam](#37-content-sources-and-the-relay-seam). |
| `image` | Finds the image format from the first bytes of the open file. Probes an image, and converts it to a JPEG, or to one raw frame for a slideshow (`image::frame`). See [Images and subtitles](#38-images-and-subtitles) (REQ-MED-030). |
| `weburl` | The checks of a `CastUrl` call (trust boundary B1, REQ-WEB-001): the URL, the kind, the headers and the options. A `WebItem` holds them in memory. Its `Debug` shows no path, no query and no header value. |
| `webrelay` | The relay of a web item on its token URL (REQ-WEB-010). The receiver gets only the token URL. The relay skips a byte order mark and each byte up to 0x20 at the start of each body, because a player can skip them. When the next bytes are `#EXTM3U`, the body is a playlist, whatever its type and its name say. This is also true for `#EXTM3U` in UTF-16 or UTF-32 after a byte order mark, and the relay refuses such a playlist (502). The mark alone does not make a playlist, because MPEG audio, a key or a range of a file can start with the same bytes. The relay reads more parts of the body until it knows. When the first 64 bytes do not tell, the body counts as a playlist. The exception is a start that has only bytes up to 0x20 with a NUL byte in it. This is media (silence or padding), and it passes unchanged, also when `#EXTM3U` follows in a later part of the body. The reason: the players (hls.js, Shaka, Media3) do not skip a NUL byte before `#EXTM3U`, so they do not read such a body as a playlist. The relay changes a playlist of an HLS item in a 200 answer. A playlist in any other answer gives 502, and so does an HLS URL that gives no playlist. So the receiver never gets a playlist that the relay did not change. The relay reads the start of a body and a whole playlist in at most 20 s each. A playlist has at most 2 MiB and 50 000 lines. A line has at most 9 KiB (a URL of 8 KiB and a margin), and an attribute list at most 64 attributes. The rewrite runs in a blocking task, not on an async worker. For a change, the relay writes a new playlist from the parsed values only (an allow list). A line ends at each `\n` and each `\r`, as in ExoPlayer and hls.js. A line with a control character, U+0085, U+2028 or U+2029 gives 502. Each URI line becomes a name `u<n>` under the same token. The relay resolves a relative URI or a `Location` value as in RFC 3986 §5.2. It merges the paths and removes the dot segments. Then it checks the result with the URL check. Only these tags stay: `EXTM3U`, `EXT-X-VERSION`, `EXT-X-TARGETDURATION`, `EXT-X-MEDIA-SEQUENCE`, `EXT-X-DISCONTINUITY-SEQUENCE` and `EXT-X-BYTERANGE` (digits, and `@` digits for the byte range). These tags stay too: `EXT-X-PLAYLIST-TYPE` (`VOD` or `EVENT`, else the tag goes), `EXT-X-ENDLIST`, `EXT-X-INDEPENDENT-SEGMENTS`, `EXT-X-DISCONTINUITY`, `EXT-X-GAP`, `EXTINF` (the duration only), and four tags with attribute lists. Their attributes that stay, needed ones in bold: `EXT-X-KEY`: **`METHOD`**, `URI`, **`IV`**, **`KEYFORMAT`**, `KEYFORMATVERSIONS`. So a DRM key format that is not plain gives 502. `EXT-X-MAP`: `URI`, **`BYTERANGE`**. `EXT-X-MEDIA`: `TYPE` (`AUDIO`, `VIDEO` or `CLOSED-CAPTIONS` without quotes, else 502), `URI`, **`GROUP-ID`**, `LANGUAGE`, `NAME`, `DEFAULT`, `AUTOSELECT`, `FORCED`, `CHANNELS`, `INSTREAM-ID`. `EXT-X-STREAM-INF`: **`BANDWIDTH`**, `AVERAGE-BANDWIDTH`, `CODECS`, `RESOLUTION`, `FRAME-RATE`, **`AUDIO`**, **`VIDEO`**, `CLOSED-CAPTIONS`, `VIDEO-RANGE` (`SDR`, `HLG` or `PQ`, else it goes). A web item has no subtitle tracks: an `EXT-X-MEDIA` with `TYPE=SUBTITLES` goes, and `SUBTITLES` is not on the list. `NAME` is text for the user: each character that is not plain becomes `_`. An attribute list must be strict: `NAME=VALUE` split at `,`, where `NAME` is `[A-Z0-9-]+` (spaces around it go), each name one time, and `VALUE` is a quoted string without `"` or `[A-Za-z0-9._-]+`. Any other list gives 502, and so does a value of another form for a tag. A `URI` attribute must have quotes, and it becomes a name. Each other quoted value must be plain: Unicode letters and digits, space and `. , - _ @ ( ) +` only. The reason: a player looks for tags with patterns that are not anchored, also in a value. A value that is not plain gives 502 for a needed attribute, and the attribute goes when it is not needed. `EXT-X-DEFINE` gives 502, because a player puts its values into the URIs. A comment line and each other tag go. After the write, a `//` in the new playlist gives 502. The accepted trade: the receiver gets no titles (`EXTINF`), no comments and no other tags (for example `EXT-X-PROGRAM-DATE-TIME`, `EXT-X-START`, `EXT-X-I-FRAME-STREAM-INF`, `EXT-X-DATERANGE`, the low-latency tags). A Cast or FCast receiver plays a VOD or live stream without them. A name is `u<n>` and an ending: `n` has digits only, without a leading zero. A player guesses the format of a part from its ending or its type. The ending of a variant or rendition playlist is `.m3u8`, of the `EXT-X-MAP` section `.mp4`, and of a key none. In a playlist with `EXT-X-MAP`, a segment ends with `.m4s`. Else it ends with `.aac`, `.ac3`, `.ec3` or `.mp3` when its path ends so, else with `.ts`. A name is known only with its own ending: another ending gives 404. The daemon keeps each checked URL one time for its use as a variant or rendition playlist, and one time for all other uses. So a variant or rendition always has its own `.m3u8` name. Each name also has a right to a private address, or no such right (REQ-WEB-020). A name gets the right only from a playlist of a server with a private address, after all redirects of that playlist. The same URL from a playlist with the right and from a playlist without it gets two names. Thus a public playlist cannot use the right of a private one. The daemon keeps at most 200 000 names and 16 MiB for each item. When a playlist goes over a limit, the receiver gets 502. Known limit: a long live stream that changes all its URLs can use up the 16 MiB, and then it stops. A URI that fails the URL check becomes `x`, which gives 404, and so does an `http` URI in a playlist of an `https` item. Any other body passes through, with one plain byte range of the receiver (`bytes=a-b`, `bytes=a-` or `bytes=-b`). Only `Content-Length`, `Content-Range` and `Accept-Ranges` pass to the receiver: no cookie. The relay sets the type: the type of the item for a file. For a part of an HLS stream, the type comes from its first 8 bytes, never from the web server. A site can send `image/jpeg` for each part. `0x47` gives `video/mp2t`. An MP4 box `ftyp`, `styp`, `moof` or `sidx` gives `video/mp4`. ADTS (sync `0xFFF`, layer 0) or an `ID3` tag gives `audio/aac`. Any other start (a key) gives `application/octet-stream`. Packed audio (ADTS or ID3) on a path with no ending gets `.ts`. Shaka can use the ending before the type, and then it reads the part as TS. When the web server sends no data for 30 s, or the download fails, the receiver gets 502 or a broken body. A playlist of the relay is not data of the video for the stall check of REQ-CST-008. No `ffprobe` and no `ffmpeg` run for a web item, and a web item has no subtitle tracks. The relay keeps the text of its last failure for the item, with no host and no URL. An example is "the web server refused the video, code 403". For a web item, this text is the reason of `ItemFailed` and `ItemStopped`, because a receiver says only "Internal". |
| `youtube` | REQ-WEB-050. The checks of a `CastYouTube` call (B1): the video ID and the options. The lounge client. First it gets a lounge token for the screen ID of the device (`/api/lounge/pairing/get_lounge_token_batch`). Then it opens a lounge session (`/api/lounge/bc/bind`) and reads the `SID` and `gsessionid` of the answer. Last, it sends `setPlaylist` with the video ID and the start. Each request is a form POST through `webfetch::post_form`. The request fields come from casttube (MIT licence, Uri Katz) and the probe of sjurygg2go. sjurygg copies no code. A failure gives the item error with the fixed text `youtube::UNAVAILABLE`, and the log gets the step and the HTTP status. The tests give a fake `youtube.com` through `SessionConfig::lounge` and `Shared::lounge`, which exist only in test builds. |
| `webfetch` | The only HTTP client of the daemon (REQ-WEB-010). For each request and each redirect, it resolves the host and checks each address. It refuses loopback, link-local, unspecified, multicast, broadcast and reserved addresses, also as IPv4-mapped, NAT64 or 6to4 IPv6. It also refuses Teredo (`2001::/32`), `3fff::/20` and `192.88.99.0/24`, and each address of an interface of this PC. An address in the subnet of an interface of this PC is private, also a global IPv6 or public IPv4 address. On a dual-stack home network, the router and the NAS have global IPv6 addresses. A global IPv6 address in the same /56 as a global IPv6 address of this PC is private too. The reason: the prefix of the interface can be smaller than the home network. DHCPv6 can give a /128, and a router can give one /64 to each part of the network. Known limits, in both directions: a home network can have a /48, and its devices outside the /56 count as public. A provider can give a /60 or a /64, and a VPN can have one address pool for its users. Then the /56 also holds hosts of other people, and they count as private. A video on such a host does not play from a public page, and a page on a private address can use it. `classify` compares a NAT64 or 6to4 address with the interfaces in both forms: as it is, and as its IPv4 address. `classify` gets the interface list as an argument. The client reads the list (`if-addrs`) for each address that it checks. When it cannot read the list, it refuses the address. It logs a warning one time for each daemon run. A private address is allowed only when the host of the page URL is a private IP address, written as an address (REQ-WEB-020). The client does not resolve a host name of the page, because the DNS server of a hostile page can give a private address. The function `page_is_private` holds the rule. The page gives this right to the first URL only. After a redirect, the next URL keeps the right only when the server that sent the redirect has a private address. The address that counts is the address of the connection. `get` returns the same value for the server that gave the answer, and `webrelay` uses it for the URIs of a playlist. The client connects to an address that it checked, so a second DNS answer has no effect (REQ-WEB-011). When a connect fails, or takes more than 5 s, it tries the next checked address. A request with all its redirects must get its answer head in 20 s. It follows at most 5 redirects, and each one must pass the URL check of `weburl`. For an `https` item, each request is `https`: a redirect to `http` fails before a request. An `http` item can go to `https`. It sends the headers of the caller only to the scheme, host and port of the video (REQ-WEB-030). TLS uses `rustls` with the system roots (`rustls-native-certs`), and no setting switches the check off (REQ-WEB-012). The tests use fixed certificates of a test CA (`src/testdata/webtls/make.sh`). `post_form` (REQ-WEB-050) sends one form POST to a public address and follows no redirect. It reads at most the given number of bytes of the answer. The request and the answer must complete in 20 s. |
| `subs` | Lists the text tracks of an item. Converts one track to WebVTT. See [Images and subtitles](#38-images-and-subtitles) (REQ-MED-020, REQ-MED-021). |
| `http` | `hyper` and `axum` server on one port. It serves a file with `tower-http` `ServeFile` (Range requests). Token routes and the per-session IP allow-list. The route is `/t/<token>` for a file, or `/t/<token>/<name>` for a transcode. A `<name>` is `index.m3u8` or `s<1-6 digits>.ts`, and no other (`transcode::hls_mime`). Every served file has `X-Content-Type-Options: nosniff`. The server never serves a playlist file from the transcode folder, because `ffmpeg` can write it (B5). A VOD playlist comes from memory. For a live transcode, the server reads the playlist of `ffmpeg` (see B2) and writes a new one from an allow list. The list has the tags that the `hls` muxer writes and segment names `s<n>.ts`. Each tag must have a plain value: letters, digits, `.`, `,` and `-`. All other lines go. The answer has a fixed type and no time or tag for a conditional request. (REQ-NET-001 … REQ-NET-005). Listens only while a queue exists. The limits of B2 are in [Trust boundaries](#7-trust-boundaries). |
| `companion` | Not built yet. Serves files over the FCast v4 connection with the SDK's `CompanionSource` (REQ-CST-011). |
| `backend` | A trait with two implementations: `castv2` and `fcast`. See [Backend interface](#33-backend-interface). |
| `system` | The firewalld port (REQ-NET-010). Linux only: the Windows build has an empty `Firewall` type, so it offers no "Open Port", `OpenFirewallPort` gives false, and the CLI shows no Linux commands. It calls firewalld on the system bus with the names of the firewalld source. After a `FetchBlocked`, it finds the zone of the interface that has the local address of the URL (`zone.getZoneOfInterface`). When the interface has no zone, it uses the default zone. These calls need only `….info`, which all firewalld policies give without a password. There is no `queryPort`: the server policy asks for a password for it. When firewalld answers, the `Error` signal gets `firewalld` and the zone, and the session stores the zone. A zone name that is not plain (ASCII letters, digits, `_`, `-`, at most 96 characters) gets no offer. There is no offer in the Flatpak build (`/.flatpak-info`) or without firewalld. `Session1.OpenFirewallPort` adds the daemon's own port, TCP, to the stored zone of that session. It adds the port at runtime (`zone.addPort`, no time limit) and in the permanent configuration (`config.getZoneByName`, then `config.zone.addPort`). `ALREADY_ENABLED` counts as a success, also for a port that was open before. firewalld asks polkit itself, with user interaction. `….config` is `auth_admin_keep` in the desktop policy, so the password prompt shows once. Each call has a limit of 90 s, because firewalld gives polkit 60 s. The client waits 120 s. `NotAuthorizedException` gives `false`: the user cancelled the prompt, or no polkit agent runs. Then for 5 s each call gets `false` with no prompt. Only one open runs at a time: a second call gets `false`. |
| `notify` | Shows one notification for each session (REQ-UI-001). The notification shows "Casting to &lt;device&gt;", the title and the position in the queue ("2 of 5"). A failed session has its own notification (REQ-UI-030). It shows when the session goes to `Failed` with an error, in place of the cast notification. The title is "sjurygg cannot cast to &lt;device&gt;". The body is the text of the `Error` code. `notify` cleans and cuts the parts from outside: the device name, the reason and the device ID. It does not cut the rest of the text, so a command in it stays whole. The notification has no buttons. It stays after the session. A new cast to the same device removes it, so errors do not stack. The daemon keeps the connection of each failed notification until then. The portal and the fdo server remove a notification only for its own connection. Its buttons are Pause (Resume when paused), Next and Stop. It reads the session state and sends the session commands. It changes the notification in place when the state or the item changes, and removes it when the session ends. In Flatpak it uses the Notification portal. Outside Flatpak it calls `Register` of `org.freedesktop.host.portal.Registry` with `<app-id>.Picker` first. Without a registered ID the portal gives the app ID `''`, and gnome-shell refuses that ID while the portal answers "ok" (gnome-shell 50.5). `Register` needs the installed `.desktop` file of the ID. When `Register` fails, the module uses `org.freedesktop.Notifications`. The log shows the refusal once for each daemon. A click on the notification (the portal default action "open", the fdo action `default`) starts `<player> --player -- <device ID>`. `<player>` is the program of `ui_program` ([Front-ends](#6-front-ends)). There is one start at a time for each session. With the setting `open_window` (REQ-UI-002), the module also starts the player on this path when the session starts, before the first notification and without a token. The window then opens also when no notification server answers. The log shows a non-zero exit status at warn level. On the fdo path the module gives the token of the `ActivationToken` signal to the player in `XDG_ACTIVATION_TOKEN`. With this token the compositor can give the focus to the window. The portal gives no token (xdg-desktop-portal 1.20.4, GNOME backend). The module finds `sjurygg-gtk` next to `sjuryggd`, else in `PATH`. Without a default action, gnome-shell starts the Picker app on a click. When a signal kills the daemon, the notification stays: the module removes it only at the end of the session. The texts are in the language of the daemon's environment (module `l10n`, REQ-L10N-001). |
| `inhibit` | Holds one suspend inhibit while at least one session wants it (REQ-CST-030). It reads the state of each session. Outside Flatpak it asks logind first. In Flatpak (`/.flatpak-info`, a parameter for the tests) it asks the Inhibit portal first. See [Session states](#36-session-states). |
| `settings` | Reads and writes `$XDG_CONFIG_HOME/sjurygg/settings.toml`. No other file (REQ-SET-020). |
| `servicemenu` | Writes the Dolphin service menu at start and on each `DevicesChanged` (REQ-FMI-020). It reads the devices through its own `ListDevices` call. See [Front-ends](#6-front-ends). |
| `mpris` | Exports `org.mpris.MediaPlayer2.<app-id>.<device>` for each session (REQ-UI-020). `<device>` is the device ID with `_` in place of each character other than `[A-Za-z0-9]`, cut to 64 characters. Then come `_` and an FNV-1a hash of the full ID (trust boundary B3). MPRIS fixes the object path, so each player has its own connection on the daemon runtime. The module uses zbus directly: `mpris-server` 0.11 needs zbus 6 and its own executor. The player reads the session state. It sends the session commands. Position is the session position with the transcode offset. An item without a duration (an image) has no length and no seek. The player limits a seek to 0 s … the duration − 1 s, as the session does, and `Seeked` has the limited value. A seek past the end goes to the last second, not to the next item. A recast to the same device can start the new player while the old player has the name. Thus each player requests the name with `AllowReplacement`, `ReplaceExisting` and `DoNotQueue`: the new player takes the name, and the old one ends with its session. `DesktopEntry` is `io.github.wireless_cable.Sjurygg.Picker`, the only `.desktop` file. |

### 3.2 Concurrency

- One `tokio` runtime, multi-threaded.
- Each session is one task. Other modules send it commands on an `mpsc` channel. It publishes its state on a
  `watch` channel. D-Bus, MPRIS and notifications read that state. No module shares mutable session state.
- `SessionCommand::Cast` carries an `ack`. The session answers on it when it takes the command. When the session
  ends, it closes its command queue and drops the commands that it did not take. A dropped `ack` tells the sender
  that the files did not get in. The manager then waits (5 s at most) until the old session is down, and gives the
  files to a new session.
- The manager runs one command at a time. Two casts to one new device give one session.
- A load (probe, publish, device request) runs in a `select!` against the command queue. `Stop` therefore works during
  a load. The session drops the load and stops. Other commands wait until the load ends.
- Each backend connection is one task that owns the socket. It reads frames and forwards events to its session.
- `ffmpeg` and `ffprobe` run as `tokio::process` children. A session that ends kills its children.

### 3.3 Backend interface

```rust
// The trait lists only what the two backends need in release 1. The futures are `Send`, so that a
// session task can run for any backend.
pub trait Backend: Sized + Send + 'static {
    /// Connects and gets the receiver ready to load.
    fn connect(target: &Target, cfg: &castv2::Config) -> impl Future<Output = Result<Self, CastError>> + Send;
    fn load(&mut self, item: &PlayItem) -> impl Future<Output = Result<(), CastError>> + Send; // URL, MIME type, title, start
    /// REQ-WEB-050: starts the YouTube app and returns its screen ID. FCast gives an error.
    fn youtube_screen(&mut self) -> impl Future<Output = Result<String, CastError>> + Send;
    fn pause(&mut self) -> impl Future<Output = Result<(), CastError>> + Send;
    fn resume(&mut self) -> impl Future<Output = Result<(), CastError>> + Send;
    fn seek(&mut self, seconds: f64) -> impl Future<Output = Result<(), CastError>> + Send;
    fn stop(&mut self) -> impl Future<Output = Result<(), CastError>> + Send;
    fn set_volume(&mut self, level: f64) -> impl Future<Output = Result<(), CastError>> + Send; // only on a user action (REQ-CST-007)
    fn set_text_track(&mut self, track: Option<u32>) -> impl Future<Output = Result<(), CastError>> + Send;
    /// status, ended, error, lost, session ended. `None`: the connection task ended. Cancel safe.
    fn next_event(&mut self) -> impl Future<Output = Option<BackendEvent>> + Send;
    /// Ends the connection. No `Lost` event follows.
    fn close(&mut self) -> impl Future<Output = ()> + Send;
}
```

**Position.** A `Status` event has `position` and `duration`. The Default Media Receiver sends `MEDIA_STATUS` only when the
state changes, so a Cast session would see no position while an item plays. `CastBackend::next_event` therefore counts
the position. After a status in the state `PLAYING`, it sends a `Status` event each second (`TICK`). The position is
`currentTime` plus the time since that status, multiplied by `playbackRate`, and never more than the duration. Each raw
event and each command (`load`, `pause`, `seek`, `stop`) stops the count. After a command, only the next status of the
device is true. The FCast backend does not count: it sends the position that the SDK reports.

The queue lives in the session, not in the receiver. The session loads the next item when the backend reports the
end. This works the same way on both protocols and avoids the incomplete Cast queue support of the SDK.

### 3.4 Google Cast client (`castv2`)

```mermaid
sequenceDiagram
  actor U as User
  participant N as Nautilus extension
  participant D as sjuryggd
  participant P as planner / ffprobe
  participant H as http
  participant T as Cast device
  U->>N: right-click, Cast to Device, Living Room TV
  N->>D: Cast([file:///…/ep01.mkv, ep02.mkv], id, ask)
  D->>D: check URIs (B1), start session
  D-->>D: inhibit suspend
  D->>H: open session for the device IP
  D->>T: connect, LAUNCH
  D->>D: open ep01.mkv once (open_media)
  D->>P: probe the open file
  P-->>D: HEVC 10-bit, device cannot play
  D->>D: start ffmpeg to HLS
  D->>H: publish item, token
  D->>T: LOAD http://172.20.38.x:47800/t/<token>/index.m3u8
  T->>H: GET playlist and segments
  alt no GET within 10 s
    D-->>U: firewall message with "Open port…"
  end
  T-->>D: MEDIA_STATUS PLAYING
  D-->>U: notification, MPRIS player
  T-->>D: item ended
  D->>T: LOAD ep02.mkv (direct play)
```

Rules for the client (each one fixes a defect found in the FUTO and Go clients):

| Rule | Requirement |
|---|---|
| Read every `RECEIVER_STATUS`. A new `sessionId` or a stopped app ends the session. Never start the app again by itself. | REQ-CST-003 |
| A stop on the device ends the media. These forms count: IDLE with any reason, IDLE without a reason, and a `MEDIA_STATUS` with an empty list after a media session. IDLE without a reason counts as `CANCELLED`, so the queue does not go on. It counts only after the media session had another state in the same app session. Before that, the device still loads the item. A Google TV answers the `LOAD` of an image with IDLE without a reason, and then gets the file. The media session ID stays known, so a STOP can name it. The backend drops an IDLE with the ID of the item before a `LOAD` (the LOAD floor). The answer to that `LOAD` (its `requestId`) lifts the floor, in any state. A broadcast (`requestId` 0 or none) never lifts it. A lost answer ends the item as a load error. | REQ-CST-003 |
| Map `LOAD_FAILED`, `LOAD_CANCELLED`, `INVALID_REQUEST` and `LAUNCH_ERROR` to `CastError` values with the reason. | REQ-CST-004 |
| A stop from sjurygg sends a media STOP when the device has a media session and no `LOAD` waits for its answer. A media STOP needs a `mediaSessionId`, and a device that loads has none. Then it always sends STOP to the receiver, with the app's `sessionId`, so the device closes the app. A failed media STOP does not stop the receiver STOP. An app that the device closed after the media STOP is a success. A stop on the device sends nothing. FCast has no message that closes the receiver app: there a stop from sjurygg sends only the FCast Stop. Skip `LAUNCH_STATUS` and log it at debug. Only the `RECEIVER_STATUS` answers `LAUNCH`. | REQ-CST-003, REQ-CST-004 |
| Send PING every 5 s. No frame for 15 s means "lost". | REQ-CST-005 |
| An unknown or malformed message is logged and skipped. It does not close the connection. | None (architecture rule) |
| A short read waits for the rest of the frame. A frame over 64 KiB closes the connection. | None (architecture rule) |
| Read `playbackRate` of each `MEDIA_STATUS`. It is 1.0 when the device sends none, or sends a value that is not finite or is negative. | None (architecture rule, for the position of [Backend interface](#33-backend-interface)) |
| `LOAD` never carries a volume. | REQ-CST-007 |
| `launch_app` first sends CLOSE to the transport of the joined app and forgets the app, without an event. Then it sends `LAUNCH`. The `RECEIVER_STATUS` of the new app does not end the session. `CastBackend` starts the app of the item when another app runs: the Default Media Receiver for `load`, YouTube (`233637DE`) for `youtube_screen`. After the switch, it drops the statuses of the old app that wait, and it starts the media session IDs again. When a `LAUNCH` fails, no app is joined, so the next item sends `LAUNCH` of its app again. | REQ-WEB-050 |
| `mdx_screen_id` sends `getMdxSessionStatus` on `urn:x-cast:com.google.youtube.mdx` to the transport of the YouTube app. The app answers `mdxSessionStatus` without a `requestId`, and only the joined transport can answer. The screen ID must be 1 to 256 bytes of printable ASCII. | REQ-WEB-050 |
| `LOAD` carries text tracks as WebVTT URLs, with `activeTrackIds`. A track has a `language` (BCP 47, or `und`) and no null key. `EDIT_TRACKS_INFO` with an empty list shows no text track. | REQ-MED-021 |

The client accepts the device's self-signed TLS certificate and does not run device authentication. pychromecast,
`go-chromecast` and `gnome-network-displays` do the same. See [Trust boundaries](#7-trust-boundaries).

### 3.5 FCast backend

Rules for the use of `fcast-sender-sdk` 0.3.0:

The daemon makes one `CastContext` for all FCast devices. It is in a `OnceLock` and the daemon never drops it. The
daemon makes it on a thread that has no tokio runtime. The SDK then starts its own runtime of one thread. Inside a
runtime, the SDK would take the handle of that runtime, and its tasks would end with it. A pairing link without `fp` adds an unpinned device. REQ-DSC-012
does not apply to it, and it can use FCast v3 without TLS (REQ-DSC-011).

| Rule | Why |
|---|---|
| Use the `fp` of the pairing link for a manual FCast device. Use the `fp` TXT value of the latest announce for a discovered FCast device, and do not store it. | The v4 TLS upgrade fails with "Missing fingerprint" when it is empty. A manual FCast device with no `fp` in its link is therefore unpinned. The receiver on an Android TV announces a new fingerprint about once a day. A stored mDNS fingerprint then fails each day (REQ-DSC-010, REQ-DSC-011). |
| Send `load` only after the state `Connected`. | Before that, `load` returns `UnsupportedFeature`, not a connection error. |
| Convert addresses with `std::net::IpAddr` and `.into()`. | The SDK has its own `IpAddr` type with no parser. |
| Implement all 14 methods of `DeviceEventHandler`. | The trait has no default methods. |
| Give every resource ID that the receiver can ask for a reply. | The SDK does not answer an unknown ID. The receiver then waits. |
| `FCastBackend` calls `disconnect` when it is dropped. | A connect that the session cancels must end the SDK device task on the shared context. |
| Ignore `playback_stopped` while the session is in `Loading`. | The receiver stops the old item when a new item loads. The session maps `playback_stopped` to `Ended(Cancelled)`, and it does not end the new load. |
| For a device with `fp`, `connect` fails when the session is not FCast v4 after `Connected`. A running session does not take a `Cast` when the fingerprint of the device changed. | The SDK refuses a v2 or v3 answer when the device has `fp`. A receiver that does not answer the Version packet still gets `Connected` after 2 s, in plain TCP at v2. The check holds while each connect makes a new SDK device with reconnect interval 0 (REQ-DSC-012). |

### 3.6 Session states

```mermaid
stateDiagram-v2
  [*] --> Connecting: Cast(files, device)
  Connecting --> Loading: connected
  Connecting --> Failed: 3 attempts failed
  Loading --> Playing: media status PLAYING
  Loading --> ItemError: load error
  Playing --> Paused: pause
  Paused --> Playing: resume
  Playing --> Buffering: receiver buffers
  Buffering --> Playing
  Playing --> Loading: item ended, next item
  Playing --> Stopped: last item ended
  Paused --> Loading: item ended, next item
  Paused --> Stopped: last item ended
  Buffering --> Loading: item ended, next item
  Buffering --> Stopped: last item ended
  ItemError --> Loading: next item
  ItemError --> Stopped: no next item
  Playing --> Reconnecting: connection lost
  Paused --> Reconnecting: connection lost
  Reconnecting --> Loading: reconnected, reload at position
  Reconnecting --> Failed: 3 attempts failed
  Playing --> Stopped: stop, or app closed on the TV
  Paused --> Stopped: stop, or app closed on the TV
  Connecting --> Stopped: stop
  Loading --> Stopped: stop
  Buffering --> Stopped: stop
  ItemError --> Stopped: stop
  Reconnecting --> Stopped: stop
  Loading --> Loading: jump
  Playing --> Loading: jump
  Paused --> Loading: jump
  Buffering --> Loading: jump
  ItemError --> Loading: jump
  Loading --> Reconnecting: connection lost
  Buffering --> Reconnecting: connection lost
  ItemError --> Reconnecting: connection lost
  Loading --> Failed: connection lost, no attempt left
  Playing --> Failed: connection lost, no attempt left
  Paused --> Failed: connection lost, no attempt left
  Buffering --> Failed: connection lost, no attempt left
  ItemError --> Failed: connection lost, no attempt left
  Stopped --> [*]
  Failed --> [*]
```

- `Stop` is accepted in every live state. `Jump` (next, previous, replace) goes to `Loading` from `Loading`,
  `Playing`, `Paused`, `Buffering` and `ItemError`. Core refuses `Jump` in `Connecting` and `Reconnecting`: the
  daemon must hold the move until the state changes. `ConnectionLost` goes from every state that has
  an open connection to `Reconnecting`, or to `Failed` when no reconnect attempt is left (see below).
- `ItemEnded` (IDLE FINISHED, or IDLE ERROR after the item started) ends the item in `Playing`, `Paused` and
  `Buffering`: the device can end a paused or buffering item too. An IDLE ERROR before the last 10 s shows
  `ItemStopped` in all three states (REQ-CST-004). IDLE CANCELLED is a stop.
- FCast has no IDLE ERROR. After a playback error, FCast Receiver Desktop 3.0.4 sends nothing more. The error is a
  `PlaybackError` on v2, an idle update at 0 s and a `PlaybackError` on v3, and an `Error` of kind `Internal` on v4.
- A v4 `Error` names no command. On 3.0.4, a bad seek gives `SeekOutOfRange` and a bad volume gives
  `VolumeOutOfRange`. A subtitle that the receiver cannot get gives `ResourceNotFound`. Each answer comes in less than
  10 ms. The FCast backend sends `Failed` for a `PlaybackError`. It also sends `Failed` for an `Error` of kind
  `Internal`, `ResourceNotFound` or `UnsupportedFormat`, but only when the session sent no command other than load in
  the last 2 s. All other errors stay a device error, and the item plays on.
- In `Playing`, `Paused` and `Buffering`, the session handles `Failed` as an IDLE ERROR with the receiver's text. In
  `Loading` it is a load error. The backend drops an end or a stop of the failed item until an item buffers or plays,
  so the item ends once.
- The SDK gives the v3 idle update as a time of 0 s under the old state, then the idle state. An IDLE status at 0 s,
  at the position of the last status, puts the played position back to its value before that status.
- Suspend inhibit is held in `Loading`, `Playing` and `Buffering`. In `Paused` the session releases it after 10
  minutes (REQ-CST-030). The module `inhibit` holds one inhibit while at least one session wants it. Outside
  Flatpak, it calls logind `Inhibit("sleep", "sjurygg", …, "block")` and closes the descriptor at the end. Only when
  logind fails, it calls the Inhibit portal. In Flatpak, the portal comes first and logind follows. Each method has a
  limit of 5 s, and a method that does not answer in 5 s counts as a failure. For the portal, the 5 s include the
  connect, `StartServiceByName`, `GetNameOwner`, the subscription, the `Inhibit` call and the `Response`.
- A session can want the inhibit while no method gives it. Then the module asks again when a session starts, and
  60 s after the last request. The second case covers a logind restart during a long cast. A session
  that stops never causes a call. The limits (5 s call, 60 s late answer, 60 s retry) are one `Limits` value. The
  tests use short values.
- A failure text goes to the log once. A failure of one method before the other one holds the inhibit is at
  `info`, once for each daemon. When no method holds it, each failure text is at `warn`. After the next success,
  a new failure goes to the log again.
- The portal call follows the portal pattern. Each request has its own connection: on an error the connection
  closes, and the bus removes its match rule. The module starts an activatable portal that does not run yet
  (`StartServiceByName`, the module ignores an error). Before the call, it subscribes to `Response` from the portal's
  unique name (`GetNameOwner`) on all paths under `/org/freedesktop/portal/desktop/request`. It accepts only the
  `Response` on the handle that the call returns, also when it comes before the reply. Thus a portal before
  version 0.9, which chooses its own path, needs no second subscription. Only `Response` 0 holds the inhibit. The
  portal sends `Response` 2 for a refused suspend inhibit. A refused request gets no `Close`. A held request gets `Close` at the end.
- A portal request that misses the 5 s limit goes on in the background for up to 60 s. A late handle gets `Close`,
  because GNOME keeps the gnome-session inhibitor when the caller goes away without `Close` (owner check).
- `Failed` and `ItemError` produce the messages of mockup 5 (REQ-UI-030).
- REQ-NET-011: after a LOAD, the session waits 10 s for a connection from the device to the HTTP server. A
  connection is enough, because it passed the firewall. Without a connection, the session sends `Error`
  `FetchBlocked` with the port, and the state does not change. A Google Cast receiver answers the LOAD only after
  it read the file. So a `LOAD_FAILED`, or no answer in the request time, from a device that never connected also gives
  `FetchBlocked`, in place of `ItemFailed`. A lost connection, a stop and the next load end the timer. After the
  first connection of a session, no more checks run. The player windows and the CLI show the commands for
  firewalld, ufw and nftables. The firewalld commands have the zone, and two commands close the port again. The CLI does not
  count `FetchBlocked` as an error of the cast. The `firewall-cmd` options come from the firewalld source. The
  `nft insert` line puts the rule before a drop rule of a table `inet filter`. The `ufw` line comes from the ufw
  manual page.
- In `Reconnecting` the queue stays in memory (REQ-CST-006).
- The 3 reconnect attempts start again at 1 only after a connection that lasted 30 s or more. After a shorter one, the
  count goes on from the attempt that made the connection. With no attempt left, the session goes to `Failed` with
  `DeviceLost`. The reason: each reconnect loads the item again, with a new probe and a new transcode. A device that
  takes each connection and then closes it must not cause this without end (B4).
- REQ-CST-008: the device can report `BUFFERING` at one position while the HTTP server sends no body data for the
  session. After 10 min of this, the session stops as for a Stop from sjurygg (media STOP, then receiver STOP). The server sets the time of
  the last data at each body frame that it gives to the socket. hyper takes a frame only when the socket has room, so
  a device that stops reading stops the clock. Any other device state, or a new position, ends the count. The Cast
  and the FCast backends both report `BUFFERING`, so the rule is the same for both. The reason: a Google Cast TV can go to
  its home screen with the last status `BUFFERING`, then send nothing and stop reading the socket.
- A seek value that is not finite is ignored. A seek is limited to 0 s … the duration − 1 s when the duration is known. In a live transcode, a seek while paused stays paused (a Pause follows the new LOAD). In direct play, the receiver decides.
- A seek in a VOD transcode is a Cast `SEEK`, as in direct play. The receiver asks for the segment of the position, and
  the HTTP server starts `ffmpeg` again there (see `transcoder` in [Modules](#31-modules)). After a long
  pause, the resume goes to the device in the same way.
- A seek in a live transcode is a `Jump`. The receiver has only the part that `ffmpeg` made, so a new transcode starts at the
  seek position. The session adds an offset (the start of the transcode) to each position that the receiver reports.
  The offset is 0 at each load. A reconnect reloads the item at the position, with a new transcode.
- In a live transcode, a pause longer than `MAX_PAUSE` (42 s) lets the position fall out of the playlist. The resume is then a `Jump` to the
  paused position.
- The session watches the `ffmpeg` exit. A failed exit in `Loading` is a load error. In every other state it is the
  error `ItemFailed`, and the next item loads. A successful exit is no event: the device plays the complete playlist. In a VOD transcode, a request can start `ffmpeg` again after a successful exit.
- An exit 0 after "Cannot allocate memory" on the standard error is a failed exit: ffmpeg can end so at the memory
  limit. An `ffmpeg` that makes no progress for 90 s is hung. Progress is a new segment.
  The time runs on the monotonic clock, not on file times: a suspend or a clock step does not stop a good `ffmpeg`.
  Limit: `ffmpeg` writes a segment file only when the segment is complete. Thus a copied video with more than 90 s
  between two key frames counts as hung. After 90 s without progress, the session kills it, and it is a failed exit.
- An image has no time line. A seek on an image does nothing. The image time of REQ-CST-022 runs only in `Playing`. A
  pause stops it, and a resume starts the full N seconds again. At the end of the image time the session loads the next
  item. The last image ends the queue, and the device stops showing it. `SessionState` has no image flag: a client
  sees an image as an item with no duration.
- The image time starts when the device has the picture. The session goes to `Playing` when the device takes the LOAD,
  but FCast Receiver Desktop is black until it has the whole file. No event for "the picture shows" exists on all
  receivers (see the table). The session thus uses the HTTP server: the time counts from the last body data that the
  server sent (`image_still_shows`). A device that reads no data gets N seconds from the LOAD, and the log says it. A
  device that never stops reading gets at most 60 s more (`IMAGE_LOAD_LIMIT`). Thus no device holds the queue.

  | Receiver | What it sends for an image |
  |---|---|
  | FCast Receiver Desktop 3.0.4, v2 | Nothing. After a failure, a `PlaybackError`. |
  | FCast Receiver Desktop 3.0.4, v3 | `PlayUpdate` and the event `MediaItemStart` at the load, before it has the file. After a failure, an idle update and a `PlaybackError`. |
  | FCast Receiver Desktop 3.0.4, v4 | `Playing` after the decode. After a failure, an `Error` of kind `Internal`. |

- With "After N seconds", two or more images in sequence are one stream (`Actor::load_show`, REQ-CST-023). To the state
  machine, this stream is a video, so the image time above does not apply:
  - The stream has the images from the current item on. It ends before the first item that is no image, after 1000 images,
    or after 24 hours. Then the session loads the next item. A file that sjurygg cannot open stays in the stream when its
    name is the one of an image.
  - The current item is the first item of the stream plus the position divided by N. A receiver can report a little less
    than the position of a seek, so the session adds 0.25 s.
  - Next and Previous in the stream are a seek to the start of the adjacent image. A late status of the old position does
    not change the item, for at most 10 s. At an end of the stream, the adjacent item loads. A seek of the user does
    nothing.
  - An image that sjurygg cannot read gives `ItemFailed` with its item. The state does not change. The current item is
    the last readable image at or before the position, as on the screen. When there is none, the screen is black and the
    failed item is the current one. Next and Previous skip the failed images.
  - A stream can fail before it plays: `ffmpeg` ends, or the device refuses it. Then its images go to the device one by
    one, so that each of them does not start a new stream. Next, Previous and a new queue end this rule.
  - A pause stops the position, and the image time continues after it.
  - A reconnect makes the same stream again, at its position.
  - An image that the user adds to the queue comes after the stream, with a new load.
  - Without `ffmpeg`, `ffprobe` or the sandbox, each image goes to the device alone.
- While an image shows alone, the session opens, probes and converts the next item when it is an image (`sources::ahead`).
  Only one item is ahead. It has no URL before its turn, so the device can get only the current item. A load of
  another path drops it. When another item becomes the next one, the old work ends and the work on the new one starts.
- A picture that the device reports as failed is in the log at info, with the reason and without its name.
- A Stop or a Next that comes while the device did not answer the LOAD is in the log at info, for each item type. The
  line has the seconds that the LOAD waited. It says if the device connected to the HTTP server in this session, and if
  it read data of this item. A Next runs after the answer or the time limit of the LOAD.

### 3.7 Content sources and the relay seam

The `ContentSource` trait below does not exist in the code yet. Release 1 has one source, the local HTTP server. It serves a file, or the
HLS folder of a transcode. A trait with one implementation has no use. The trait comes with the second source (`Companion`, REQ-CST-011).

`sources::open_media` opens each queue item one time for each load (B1, B2, B5). For a slideshow, it opens each image one
time more for each load, to find the images in sequence, and one time for each conversion. The checks are the same.
The daemon finds the format again from the open file that `ffmpeg` reads.
The checks:

1. It opens the path with `O_NOFOLLOW` (and `O_NONBLOCK`, so a FIFO does not block the open). A symbolic link as the
   last part of the path is refused.
2. The opened file must be a regular file.
3. The kernel name of the open file (`/proc/self/fd/<n>`) must equal the path that `dbus_api` checked. A symbolic
   link in a folder part of the path is refused.

Then `ffprobe` reads this open file as `file:/proc/self/fd/0` (the file is its standard input). `ffmpeg` reads the same
open file in the same way. For direct play, `http` serves `/proc/self/fd/<n>` of the same file. No later step of the
daemon opens the path again. `bwrap` mounts the file by its kernel name, and refuses a file that is not the open file
(B5, "Sandbox on Unix").

```rust
// The seam for the relay device of REQ-RLY-001. Design only: not in the code yet.
trait ContentSource {
    /// Returns what the receiver must fetch for this item, for this device.
    async fn publish(&self, item: &PlannedItem, device: &Device) -> Result<Published, SourceError>;
    /// Ends access to the item. The receiver cannot fetch it after this call.
    async fn revoke(&self, published: &Published);
}
enum Published { Url { url: Url, mime: String }, Companion(CompanionSource) }
```

| Implementation | Release | Used when |
|---|---|---|
| `LocalHttp` | 1 | Google Cast, and FCast v2/v3 |
| `Companion` | 1 | FCast v4. `fcast-sender-sdk` 0.3.0 has it (`CompanionSource`), and FCast Receiver Desktop 3.0.4 plays and seeks with it. After a seek, the receiver reads the file again from the start. |
| `Relay` | later | A configured relay box. It uploads or links the file to the relay and returns the relay's URL. The session and backends do not change. |

### 3.8 Images and subtitles

**Images** (REQ-MED-030, REQ-CST-022). `sources::plan_image` runs for a file that `image::sniff` knows by its first
bytes (JPEG, PNG, GIF, WebP, TIFF, HEIF, AVIF). `mif1` and `msf1` are generic brands: the compatible brands then
decide between AVIF and HEIF. The rules:

- An image file over 1 GiB (`image::MAX_BYTES`) is refused before the probe.
- JPEG, PNG and WebP go as they are when they fit the screen of the capability table (`plan::image_box`). A larger one
  is made smaller, because a receiver is black while it loads the picture. For a photo of 11.5 MB at 2 MB/s, that is
  6 s. A GIF and an animated WebP always go as they are.
- A JPEG with an EXIF orientation other than "normal" is converted, because the conversion turns the pixels. HEIF, AVIF
  and TIFF are converted.
- A conversion makes a JPEG that fits the screen (`image::convert`) and has no EXIF data. The result is an unnamed
  file in `$XDG_RUNTIME_DIR` (`O_TMPFILE`, mode 0600).
- A transparent area of a converted PNG or WebP becomes black (`premultiply`). sjurygg never
  uses the PNG encoder of `ffmpeg`. It copies the EXIF data of the input, and in some versions it writes out of bounds
  on the heap (CVE-2026-66040).
- The JPEG is always 4:2:0 with the full range. For 4:4:4, ffmpeg writes the sampling factor 1x2 for each plane, and
  FCast Receiver Desktop 3.0.4 then shows a black screen.
- When the conversion of a large JPEG, PNG or WebP fails, for example without `ffmpeg`, the picture goes as it is.
- `ffmpeg` copies the ICC profile of the input into the JPEG of a conversion. The JPEG format limits a profile to about
  16 MB.
- A PNG, WebP or GIF run has only its own demuxer and decoder in the whitelists (`planner::IMAGE_DEMUXERS`). No run on a
  media file gets them.
- The probe of each format other than JPEG uses `-skip_frame all`, so it decodes nothing and the sizes are the declared ones.
  Only a JPEG is decoded, for its orientation. The declared sizes can be false (a tile grid has one decoder
  for each tile).
- `convert` therefore checks the real sizes: each decoder gets `-max_pixels` of `MAX_PIXELS` divided by the number of
  streams, so all tiles stay inside 100 MP. It runs with `-threads 1 -filter_complex_threads 1`.

**Slideshow** (REQ-CST-023, REQ-SET-004). `transcode::start_show` makes one VOD transcode of a group of pictures. The
HTTP server, the playlist, the restart at a segment and its limits are the ones of a video. Two stages make the stream:

```mermaid
flowchart LR
  P["Picture files"] -->|"one at a time, stdin"| C["ffmpeg, Job::Image<br/>no GPU, no folder"]
  C -->|"one raw frame"| F["Feeder in the daemon<br/>checks the size"]
  F -->|"pipe, 1 frame/s"| E["ffmpeg, Job::Transcode<br/>transition, H.264"]
  E -->|"s&lt;n&gt;.ts"| H["HLS folder"]
```

- `image::frame` opens a picture shortly before its time, with the checks of `sources::open_media`. It finds the format
  again from the open file. The result is one 4:2:0 frame in BT.709 with the limited range. The picture is as large as
  the frame permits, on black. A small picture is made larger. A GIF gives only its first picture.
- The raw frame has no colour profile, but the JPEG of a single picture keeps it. Thus a photo with a wide-gamut profile
  can show slightly different colours in a slideshow.
- The feeder writes each frame N times. The last picture has 2 s more, because a filter gives a frame only after it has
  the next one, and `-t` cuts the rest. A restart at a segment starts the feeder at the second of that segment. The
  feeder has at most two pictures and one black frame in memory.
- A picture that sjurygg cannot read gives the frame before it, or black when there is none. The session gets its place
  and the reason one time. A picture that needs more memory than the limit of the conversion is such a picture.
  A conversion has 30 s.
- At each start of the stream there is no picture to show yet. The feeder waits at most 10 s for the first one, and then
  starts black. In this time it also tries the pictures before the start. After it, each next picture has N seconds (2
  to 8 s) until one shows. A picture without a full try is not a failed one.
- `start_show` refuses a show that is empty, has more than 1000 pictures, or is longer than 24 hours.
- The transition is in the last second of a picture. With N = 1 there is none. `show_graph` has one graph for each value:

  | Value | Graph |
  |---|---|
  | None | `fps`. |
  | Fade | `framerate` blends each frame into the next one. |
  | Fade through black | As Fade, with 2 frames/s. The feeder writes a black frame between two pictures. |
  | Slide | `overlay` of a copy of the stream that is 1 s ahead. The new picture comes from the right. |
  | Wipe | `maskedmerge` of the same copy, with a mask that grows from the right. |

- The video has the largest H.264 mode of the device and the limits of the user. With `libx264` it is at most 1080p:
  4K needs about 3.5 CPUs all the time (1080p needs 1, VAAPI less than 1 for both).
- The stream has the colour tags of BT.709. It has no audio track. `SJURYGG_SLIDESHOW_AUDIO=1` in the environment of
  `sjuryggd` adds a silent AAC track, for a test of a receiver that does not play a video without audio.
- A start of 1 to 2 s gives the first segment. A slow machine can be too slow for a small N: a conversion takes about
  1 s for a photo of 24 MP.

**Text tracks** (REQ-MED-020, REQ-MED-021). `subs::list` makes the track list of an item. It runs off the runtime
threads, because it reads a folder.

- The list holds the embedded text streams first. The side-car files follow: `<stem>.*.srt`, `.vtt` or `.ass`, and
  `<stem>.srt`, in the folder of the media file. A side-car is a regular file (no link). At most 10 000 folder entries
  are read. The list has at most 32 tracks. The IDs are 1, 2, … in list order. The label is cleaned as in B3.
- The side-car is opened with `open_media` (B1) only at the conversion, and it is at most 10 MiB.
- `to_webvtt` converts one track with a fixed demuxer, `-fs 20MiB` and a limit of 60 s. The output is an unnamed file in
  `$XDG_RUNTIME_DIR` (`O_TMPFILE`). The daemon then escapes the cue text: `&`, `<` and `>` become entities, and only
  `<b>`, `<i>` and `<u>` and their end tags stay. It escapes each line, also a text line with `-->` or after a blank
  line. Only the two times of a timing line stay as they are.
- The WebVTT has its own URL token. The session revokes it when the next item loads, or when a load is dropped.
- Selection: `SetTextTrack` loads the item again at the current position. Cast gets `tracks` and `activeTrackIds` in
  `LOAD`. FCast v4 gets `add_subtitle_source`. FCast v2 and v3 play without the track. `None` hides the text track with
  `EDIT_TRACKS_INFO` and an empty list (Cast). The session keeps the selection by track source, because the IDs can
  change when the list is made again. A new item, `Stop` and a jump of the user reset it.
- A failed conversion of the selected track is only logged. The item plays without the track. No error code exists for
  it yet.
- Burn-in of a picture subtitle (REQ-MED-022) is part of the transcode. `plan::burn_in_stream` picks the first picture
  stream. `ffmpeg` decodes it and lays it over the picture stream with `[0:V:0][0:s:N]overlay`. The `subtitles` filter
  is never used: it opens a file by its name. A picture subtitle canvas of more than 8 294 400 pixels (`-max_pixels:s`)
  is refused, so a PGS canvas larger than 4K does not show. The overlay does not scale the canvas to the video.
  So a 1080p PGS canvas over a 4K video shows small, in the top-left area. This is a known gap.

## 4. D-Bus interface

Bus name and object paths use the application ID `io.github.wireless_cable.Sjurygg`. Flathub and the D-Bus files depend on
it. The ID has `_` in place of the `-` of the GitHub account `wireless-cable`, because D-Bus names do not allow `-`.

**Transport.** On Unix, the daemon and the clients use the session bus. On Windows, there is no bus.
Each client has a peer connection to the daemon over a named pipe, with the same interfaces and object paths. The
pipe name has the user SID at the end (`sjurygg_win::pipe_name`). `sjurygg_dbus::connect` gives the connection for
both systems. On Windows it opens the pipe. When the pipe is missing, it starts `sjuryggd.exe` from the folder of the
client and tries again for 5 s. zbus has no socket type for a named pipe: `sjurygg_dbus::peer` wraps a tokio stream. The peer
connection uses Anonymous authentication both ways. The pipe access list and the SID checks control the access
([Trust boundaries](#7-trust-boundaries), B6). A peer connection has no `NameOwnerChanged`: a client sees the end of
the daemon as the end of the connection.

Each peer connection has its own object server. `dbus_api::Peers` holds the connections. The daemon serves `Daemon1`,
the object manager and all sessions on each connection. It sends each signal on each connection. So a session that
one client starts is also on the connections of the other clients. A client that connects later gets the live
sessions. The method calls of all clients count for the idle exit (REQ-ARC-003). The daemon makes the next pipe
instance before it serves a connected client, and it checks the SID of each client process. On Unix, `Peers` holds
only the session bus connection.

### 4.1 `…Sjurygg.Daemon1` at `/io/github/wireless_cable/Sjurygg`

| Member | Kind | Signature | Purpose |
|---|---|---|---|
| `ListDevices` | method | `() → a(sssasb)` | id, name, protocol, addresses, playing |
| `DevicesChanged` | signal | `()` | The file-manager extension rebuilds its menu (REQ-FMI-010) |
| `Cast` | method | `(as uris, s device_id, s mode) → o session` | mode: `ask`, `append`, `replace` |
| `CastYouTube` | method | `(s video_id, a{sv} options, s device_id, s mode) → o session` | REQ-WEB-050, for sjurygg2go. `video_id`: exactly 11 characters of `A-Z`, `a-z`, `0-9`, `_` and `-`. `options`: `title` (s), as in `CastUrl`. An empty title becomes the video ID. `start` (d): 0 to 10⁷ s, absent is 0. Another key gives `InvalidArgument`. `mode` and `AskUser` as in `CastUrl`. The item is a web item of the sjurygg queue. On a device that plays, `append` adds it to the end of the queue, and `replace` replaces the queue. When the item comes, the session starts the YouTube app of the device and gives it the video through `youtube.com` (module `youtube`). The YouTube app plays the video, and the session reads its state and position from its `MEDIA_STATUS`, as for a URL. `Stop` closes the app. The item plays at once in a new session, after `replace`, or on a device that does not play. Then the call waits until the app plays, the item fails, or the session ends. It waits at most 23 s, below the 25 s default time limit of a D-Bus call. The start of the YouTube app, its screen ID and the three lounge requests have 15 s together. A failure of the lounge interface, or no answer in the 15 s, gives `YouTubeUnavailable`, and the session ends the item with the same text. Another failure of the item, for example a device without the YouTube app, gives `Unsupported` with the reason. The call finds the item by the item itself, not by the video ID, so the same video again is a new item. After 23 s, the call returns the session. An item that `append` puts after other items does not make the call wait: a later failure is an item error of the session. An FCast device gives `Unsupported` (REQ-WEB-090), before the queue choice. |
| `CastUrl` | method | `(s url, s kind, a{ss} headers, a{sv} options, s device_id, s mode) → o session` | REQ-WEB-001, for sjurygg2go. `url`: `http` or `https`, at most 8 KiB of printable ASCII, with a host. It has no user name or password, and no port of the WHATWG "bad ports" list. The fragment is dropped. `kind`: `file` or `hls` (`dash` gives `UrlRefused`, REQ-WEB-080). `headers`: only `Cookie`, `Referer`, `Origin` and `User-Agent`, each once, each value at most 16 KiB without control characters (REQ-WEB-030). `options` has the keys that sjurygg2go sends (`cast.url` in its `host/src/proto.rs`). `title` (s): cleaned as in B4 and cut to 256 characters. `page_url` (s): at most 8 KiB. A page that is not `http` or `https` counts as public (REQ-WEB-020). `start` (d): 0 to 10⁷ s, absent for live. Another key gives `InvalidArgument`. `mode` is `ask`, `append` or `replace`, as in `Cast` (REQ-WEB-060). On a device that does not play, each mode starts a new session. On a device that plays, `append` adds the item to the queue, and `replace` replaces the queue. With `ask` on a device that plays, the setting `already_playing` decides. When the setting is `append` or `replace`, the call does that. When the setting is `ask`, the call returns the error `AskUser`: the daemon starts no dialog and no session, and it changes no queue. The caller then asks the user and calls `CastUrl` again with `append` or `replace`. The item plays through `webrelay` (REQ-WEB-010). So no web URL goes to a receiver or to `ffmpeg`. |
| `AddDevice` | method | `(s address_or_link) → s device_id` | Manual address or `fcast://` link (REQ-DSC-010, REQ-DSC-011) |
| `RemoveDevice` | method | `(s device_id) → ()` | A manual device. A discovered device gives `NotManual`: sjurygg stores nothing for it. |
| `GetSettings` / `SetSetting` | method | `() → a{sv}` / `(s key, v value) → ()` | Preferences window |
| `GetDeviceLimits` / `SetDeviceLimit` | method | `() → a{s(ut)}` / `(s device_id, u max_height, t max_bitrate) → ()` | Preferences window (REQ-MED-013). 0 means no limit. Two zeros remove the limit. The height is 144 to 4320 lines, the bit rate 100000 to 1000000000 bit/s. The device must be in the list, or have a limit already. A device that left the list can lose its limit. `InvalidArgument` for a value out of range or a 257th device, `UnknownDevice` for an unknown ID. |

The `Daemon1` path also serves `org.freedesktop.DBus.ObjectManager`. It lists the session objects.

**`AddDevice` input.** The daemon trims the string. It accepts these forms:

| Form | Example |
|---|---|
| `[cast://\|fcast://]host[:port]`, where `host` is an IPv4 address, a DNS host name or a bare IPv6 address | `172.20.38.80:8009`, `fcast://tv.lan` |
| IPv6 address in brackets, with an optional port | `[fe80::1]:46899` |
| FCast pairing link | `fcast://r/…` |

The daemon refuses a host name whose last label is a number (`172.20.7`, `0xac140007`). The resolver
reads such a name as an IPv4 address, which the twin check below cannot see.

Without a scheme, the protocol is not set. A port of 0 or a port above 65535 is refused. A `host:port` with no scheme
and a port other than 8009 or 46899 is refused: the entry needs `cast://` or `fcast://`. The daemon refuses an entry
whose pin differs from the pin of a twin. A twin is an entry with the same IP address (in any spelling) or host name
and a shared port. This stops a second entry from going round a pin, but only for the one address that each entry
holds. An entry with another address or with the host name of the same receiver is not a twin. The user must call
`RemoveDevice` for the twin first.

The maker of a pairing link selects its addresses. The daemon uses only the LAN addresses of a link, with the rule for
discovered devices (`devices::is_lan`). It refuses a link with no LAN address, for example a link with only an internet
or loopback address. It also does not use an address of an interface of this computer. When it cannot read the
interfaces, it refuses the link. An address that the user types can be any address, also for a receiver on this
computer.

**`Cast` input.** The daemon checks each URI (B1) and then expands it:

- A folder gives its own media files, in natural order, with no subfolders.
- The name in the folder decides the media type and the title. This is also true for a symbolic link. B1 runs on each
  entry of the folder.
- A folder that comes twice in one call counts once.
- A file that is not media is skipped and counted. The count is for the notification of REQ-FMI-002. A subfolder in a
  folder is not counted.
- A call with no media file at all is refused with `InvalidArgument`.

**Limits.** `Cast` takes at most 10 000 URIs. The queue that results holds at most 10 000 files: a folder counts by
its files. The daemon holds at most 64 manual devices.

**Errors.** The D-Bus error names are under `io.github.wireless_cable.Sjurygg.Error.`. The message is the argument.

| Name | Argument | Cause |
|---|---|---|
| `AskUser` | none | `Cast` or `CastUrl` with mode `ask` on a device that plays, when the setting `already_playing` is `ask` |
| `UrlRefused` | why, a fixed English text | `CastUrl`: the URL is not `http` or `https`, does not parse, is too long, has a user name or a blocked port, or `kind` is `dash`. The text never holds the URL: its query can hold a signed token |
| `InvalidUri` | the refused URI | The URI is not a `file://` URI of a readable regular file or folder |
| `UnknownDevice` | the device ID | No such device |
| `InvalidArgument` | what is wrong | A wrong mode. No URI. No media file. Too many URIs, files or manual devices. A bad `AddDevice` string, or a twin with another pin. A bad or unknown setting, or a value out of range. A device with no usable address. This is a port with no known protocol, a host name that does not resolve, or a stored pin that is not valid |
| `NotManual` | the device ID | `RemoveDevice` on a discovered device |
| `SettingsFile` | the parse or write error | The settings file does not parse, or a write failed ([Settings](#83-settings)) |
| `Unavailable` | the daemon part | A daemon part does not answer |
| `YouTubeUnavailable` | a fixed English text | `CastYouTube`: the lounge interface of `youtube.com` refused a request or failed. The text says that YouTube casts can stop working without notice. It never holds a token |
| `Unsupported` | why, in English | The device cannot do it: `CastYouTube` to an FCast device, or the device could not play the YouTube item (no YouTube app, no screen ID) |

### 4.2 `…Sjurygg.Session1` at `/io/github/wireless_cable/Sjurygg/session/<n>`

| Member | Kind | Purpose |
|---|---|---|
| `Pause`, `Resume`, `Next`, `Previous`, `Stop` | methods | Playback |
| `Seek(d seconds)`, `SetVolume(d level)`, `SetTextTrack(s id)`, `SetBurnIn(b)` | methods | Playback. `id` is a decimal `u32` from `TextTracks`. An empty `id` means no text track. `SetBurnIn` applies to the next item. |
| `OpenFirewallPort() → b` | method | REQ-NET-010: opens the daemon's own port, TCP, in the firewalld zone that this session stored with its last `FetchBlocked`. It opens at runtime and in the permanent configuration. The caller gives no value (B1). polkit asks for the password. False: no stored zone, another open runs, or polkit refused |
| `Device` (`s`, the device ID), `State`, `Position`, `Duration`, `Item`, `Queue`, `TextTracks`, `Transcode` | properties | Player window and notification. `Position` is in seconds. For Google Cast the daemon counts it between the status messages of the device ([Backend interface](#33-backend-interface)). `TextTracks` is `a(ss)`: ID and label. |
| `Error(s code, as args)` | signal | The client shows the translated text for `code` |
| `Ended(s reason, d last_position)` | signal | REQ-WEB-002: the session ended, just before its object goes away. `reason`: `finished` (the queue played to its end), `item_failed` (the last item failed), `stopped` (a `Stop`, or the app closed on the device), `connect_failed`, `device_lost`. `last_position`: the last `Position`, in seconds |

`Error` has these codes. A code comes before the state change that it causes.

| Code | `args` | Cause |
|---|---|---|
| `ConnectFailed` | `[reason]` | The session did not connect after 3 attempts, or the HTTP server did not start |
| `KeyChanged` | `[device ID]` | In place of `ConnectFailed` for a manual FCast device with a link or QR pin (REQ-DSC-011). The last announce at its address and port had another fingerprint. Probably the receiver has a new key. The text names `sjurygg remove-device '<ID>'`, which removes the device and its pin. Then it tells the user to add the device again from its link or QR code. It also tells the user to keep the device when the TV app was not installed again. Another host on the LAN can announce a false `fp` for the address. A connect with the pin clears the mark. A discovered device has no pin, so it never gets this error. The FCast receiver shows its fingerprint only in its QR code, so the text has no part of the new fingerprint. The daemon logs the connect error. |
| `DeviceLost` | `[reason]` | The device lost its connection, and no reconnect attempt is left (REQ-CST-006). An attempt counts when it fails, and also when its connection lasts less than 30 s |
| `ItemFailed` | `[title, reason]` | The receiver or the daemon could not load the item |
| `ItemStopped` | `[title, reason]` | Google Cast: the receiver stopped an item in the state `Playing`, with `IDLE` `ERROR`, before the last 10 s of the item (REQ-CST-004). The reason is the last device error of the item, or a general text. The next item loads. An `IDLE` `ERROR` in the last 10 s, with no duration, or in a live transcode is the normal end. The daemon shows "&lt;device&gt; stopped the media" in a separate notification that stays. A session has one such notification: a new one replaces it. FCast: a playback error in `Playing`, `Paused` or `Buffering` is the same as an `IDLE` `ERROR` |
| `FfmpegMissing` | `[title]` | The item needs a transcode, an image conversion or a probe, and `ffmpeg` or `ffprobe` is not installed (REQ-MED-014). The next item loads. A subtitle conversion without `ffmpeg` sends no error: the item plays without the subtitle. |
| `SandboxMissing` | `[title, reason]` | The item needs a probe, a transcode or an image conversion. The sandbox of REQ-ARC-007 does not work: `bwrap` is not installed, or its test run fails. The reason tells which. The text tells the user to install `bubblewrap`, and names the AppArmor case of Ubuntu. The next item loads. |
| `FetchBlocked` | `[port]` or `[port, "firewalld", zone]` | The device did not connect to the HTTP server within 10 s after a load (REQ-NET-011). Or a Google Cast device never connected and answered the LOAD with `LOAD_FAILED` or not at all. In the second case it replaces `ItemFailed`, and the queue goes on as after an item error. `firewalld`: `OpenFirewallPort` can open the port in `zone` (REQ-NET-010). After the timer, the state does not change. A client shows no commands when `port` is not a number |

`reason` is device text, cleaned as in B4.

`Transcode` is true while the current item plays through a transcode, but not for a slideshow. In a slideshow,
`ItemFailed` can come while the state stays `Playing`, for an image that shows later.
`Duration` is absent there, as for a single image. For a transcode, `Duration` comes from the probe:
the playlist grows, so its duration is not the duration of the item. `TextTracks` lists the text tracks of the current item ([Images and subtitles](#38-images-and-subtitles)). It is empty for an image.

`Cast` with mode `ask` on a device that plays returns the D-Bus error `…Sjurygg.Error.AskUser`. The client then shows
the dialog of mockup 3 and calls `Cast` again with `append` or `replace` (REQ-CST-021). The daemon sends `AskUser` only
when the setting `already_playing` is `ask`. The dialog is in `sjurygg-gtk` (module `queue_dialog`) and in `sjurygg-qt`
(`qml/QueueWindow.qml`). Both use `sjurygg_ui_model::queue`. `sjurygg_dbus::ui_program` picks the program
(REQ-UI-012), so below `sjurygg-gtk` is `sjurygg-qt` on KDE Plasma:

- The picker shows it in its own window.
- The other clients start `sjurygg-gtk --ask-queue --device <ID> -- <files>`. The device ID is one argument after
  `--device`. The files come after `--`. No shell reads them.
- A caller that casts itself, for example sjurygg2go for a web cast (REQ-WEB-060), starts
  `sjurygg-gtk --ask-queue --device <ID> --print-choice`. This mode casts nothing and takes no files. It writes one
  word and a newline to standard output, `replace`, `append` or `cancel`, and ends with exit code 0. Escape, Cancel
  and the close of the window give `cancel`. When `already_playing` is `replace` or `append`, it writes that word
  and shows no dialog. "Remember my choice" calls `SetSetting` as above. When `SetSetting` fails, a second dialog
  shows the error, and the word does not change. When the daemon does not answer, a dialog shows the error, and
  the program writes no word and ends with exit code 1. Files after `--print-choice` give a usage error with exit
  code 2. In this mode, GLib messages and `g_print` go to standard error, also with `G_MESSAGES_DEBUG` set. The
  argument check and the stored choice are in `sjurygg-ui-model` (module `queue`).
  `tests/a11y/print-choice.sh` tests the mode on Xvfb. `sjurygg-qt` writes Qt messages to standard error, and
  `it_cst_021_qt_queue_dialog` tests the word.

The dialog shows the device name of `ListDevices` and the `Item` of the session of the device that is not `stopped`
or `failed`. When the daemon does not tell them in 2 s, the heading is "The device is playing" and the body has no title.
Return sends also when a choice row or the box has the focus. At the start, the dialog
selects "Add to the queue" and sets "Remember my choice" on, as in mockup 3. On "Send" the dialog calls `Cast` with the
choice. When the cast starts and "Remember my choice" is on, it calls `SetSetting("already_playing", <choice>)`. A
failed `SetSetting` does not stop the cast: the picker shows the error in a toast and closes when the toast goes.
Cancel and Escape cast nothing. When `Cast` or `SetSetting` fails, `--ask-queue` shows the error in a second dialog,
writes it to standard error, and ends with exit code 1.

The daemon checks each URI: it accepts only `file://` URIs of regular files or folders that the daemon's user can
read. It resolves symbolic links before the check.

## 5. Cast flow

```mermaid
sequenceDiagram
  actor U as User
  participant N as Nautilus extension
  participant D as sjuryggd
  participant P as planner / ffprobe
  participant H as http
  participant T as Cast device
  U->>N: right-click, Cast to Device, Living Room TV
  N->>D: Cast([file:///…/ep01.mkv, ep02.mkv], id, ask)
  D->>D: start session, inhibit suspend
  D->>P: probe ep01.mkv
  P-->>D: HEVC 10-bit, device cannot play
  D->>D: start ffmpeg to HLS (VAAPI)
  D->>H: publish item, allow device IP, token
  D->>T: LAUNCH, LOAD http://172.20.38.x:47800/t/<token>/index.m3u8
  T->>H: GET playlist and segments
  alt no GET within 10 s
    D-->>U: firewall message with "Open port…"
  end
  T-->>D: MEDIA_STATUS PLAYING
  D-->>U: notification (Pause, Next, Stop), MPRIS player
  T-->>D: item ended
  D->>T: LOAD ep02.mkv (direct play)
```

## 6. Front-ends

| Front-end | Technology | Notes |
|---|---|---|
| Nautilus, Nemo, Caja | One Python file with GI. `GLib.get_prgname()` picks the host at import time. Then `gi.require_version` runs for that host: Nautilus 4.1 or 4.0, Nemo 3.0, Caja 2.0. | Uses `Gio.DBusProxy`. Reads `ListDevices` once per menu. Calls `emit_items_updated_signal` on `DevicesChanged`. The devices that the user added (ID prefix `manual:`) come first, then the discovered devices. When the menu has both groups, the row "Found on this network" with `sensitive=False` is between them. The menu API of these file managers has no separator. Each group is sorted by name (case-insensitive), then by ID. The label is `name — Google Cast` or `name — FCast`. With an unknown protocol, the label has no protocol part. For an added device it then has ` · ` and the first address of `ListDevices`: the host name or the IP address that the user added. A label shows at most 40 characters of a host name. ` · playing` is last, for a device that plays. The Dolphin menu and the device picker (REQ-UI-040) take the same label from `DeviceRow::label_detail` and the same two groups from `menu_groups` (`sjurygg-dbus`). The picker shows each group with devices below its own heading: "Added devices" and "Found on this network". On `AskUser` it starts `sjurygg-gtk --ask-queue` (REQ-CST-021), or `sjurygg-qt --ask-queue` when `XDG_CURRENT_DESKTOP` has `KDE` and `PATH` has `sjurygg-qt` (REQ-UI-012). It looks only in `PATH`, not in the folder of `sjurygg` as `ui_program` does. When the program does not start, it calls `Cast` again with `append`: the user loses nothing that plays. |
| Dolphin | KF6 service menu `sjurygg.desktop` in the user's `kio/servicemenus`, written by the module `servicemenu`. At start and on `DevicesChanged` the daemon removes the old temporary file. It writes a new one with `create_new`, sets mode 0700 and renames it over the old menu. With no device it removes the menu. The file starts with `#!/bin/false` and has `X-KDE-Protocols=file`. It lists at most 32 devices, sorted and labelled as for Nautilus. The added devices come first, so the cut removes discovered devices. For a menu with both groups, the daemon writes `_SEPARATOR_` between them in `Actions`. KIO shows a separator line there, and the key has no action group. KIO sorts the actions by key, as text. So the keys are `Added00`, `Added01`, … and `found00`, `found01`, …: two digits keep the order of 10 and more devices. KIO 5 also sorts `_SEPARATOR_`, and `_` is between `A` and `f`. KIO 6.0 and 6.1 sort by the label and show no separator. Each action runs `sjurygg cast --device "<id>" %F`, not `%U`. On `AskUser` the CLI starts the dialog of REQ-CST-021. The Flatpak form (`flatpak run --file-forwarding <app-id> @@ %F @@`) is not built. | KIO reads service menus for each context menu, so the change shows without a restart. The file needs the exec bit (mode 0700), else a click opens the "untrusted program" dialog. KIO shows the menu only when every selected item matches `MimeType` and `X-KDE-Protocols` (`kfileitemactions.cpp:666-668`). So a mixed selection shows no entry in Dolphin. REQ-FMI-020 |
| Thunar | Custom action `integrations/thunar/sjurygg.uca.xml` that runs `sjurygg-gtk --picker %F`. `packaging/tarball.sh` writes `share/sjurygg.uca.xml` with `<name xml:lang>` and `<description xml:lang>` from `po/` (`msgfmt --xml`, ITS rules in `po/its/`). Thunar compares `xml:lang` with the POSIX locale (`xfce_locale_match`), so the script writes `zh_TW` and not the BCP 47 tag `zh-Hant-TW` of `msgfmt`. | REQ-FMI-001, REQ-FMI-030 |
| Open With | `.desktop` file with `NoDisplay=true` that runs `sjurygg-gtk --picker %U`. `MimeType` has `video/*;audio/*;image/*;` and common concrete types, because GIO does not match the wildcards. GIO still returns a `NoDisplay` app for its MIME types. | REQ-FMI-031 |
| CLI | `sjurygg cast` without `--device`: with one device it casts to that device. With no device it gives an error. With several devices and `WAYLAND_DISPLAY` or `DISPLAY` set, it starts `sjurygg-gtk --picker` with the files and `--append` or `--replace`. Without a graphical session it gives the error "several devices". The CLI finds `sjurygg-gtk` next to itself first, then in `PATH`. `sjurygg cast --wait` subscribes to all signals of the daemon before `Cast`, so an error before the reply is not lost. It writes each `Session1.Error` of the returned session to standard error with `error_text`, the texts of the player window. For `ItemFailed`, the text tells if an item comes after the failed item (`args[0]`) in the queue. The current item can be the next one already. The CLI uses the first title in the queue that is equal to `args[0]`. With two equal titles, the text ("next item" or "end of the queue") can be wrong, as in the player window. It ends when the session object goes away or the state is `stopped` or `failed`, with exit code 1 after an error. When the owner of the daemon name changes first (sjuryggd stops or restarts), it ends with exit code 1. `watch_session` in sjuryggd sends a queued error before a state change. It also sends the errors that came with the end of the session before it removes the object. When the picker opens, `--wait` has no effect. On `AskUser` with `WAYLAND_DISPLAY` or `DISPLAY` set and no `--wait`, the CLI starts `--ask-queue` of `ui_program` with the device and the files. That is `sjurygg-qt` on KDE Plasma, else `sjurygg-gtk`. The CLI ends with the exit code of the program. When the program does not start, the CLI calls `Cast` again with `append`, as the Nautilus extension does. With `--wait` or without a graphical session it gives the error "Use --append or --replace". | REQ-UI-040, REQ-CLI-001 |
| Player window | `sjurygg-gtk --player [DEVICE-ID]` (mockup 6). GApplication keeps one instance with the app ID `io.github.wireless_cable.Sjurygg.Player`, and there is no `.desktop` file of that ID. A second start shows the device of its command line in the open window. The device menu in the header bar switches between the sessions. The window reads the sessions from the object manager at the `Daemon1` path, and lists them again on `InterfacesAdded`, `InterfacesRemoved` and `DevicesChanged`. When the daemon leaves the bus (`NameOwnerChanged`), the window shows "does not answer" and stops the local position count. When the daemon is back, the window lists the sessions again and shows the same device. For the shown session the window calls `GetAll` once, then uses the values in each `PropertiesChanged`. It calls `GetAll` again only for an invalidated property. A session change cancels the watch of the old session. Between two updates, the position goes up by 1 s each second while the state is `playing`. A `Session1.Error` shows in a banner until the user closes it, another session shows, or the daemon leaves. The dialog "Open the port" keeps the values from when it opened. It closes when the window shows another session or no session, and when the daemon leaves. Such a close never opens the port. `FfmpegMissing` has the button "How to install ffmpeg", which opens a dialog with the commands. The queue shows the titles and marks the first title that is equal to `Item`. `Session1` has no index of the current item. With two equal titles, the mark and the sensitivity of Previous and Next can be wrong. The ItemFailed text ("next item" or "end of the queue") can be wrong too. The volume slider starts at 100 %, because `Session1` has no volume property. The mouse wheel does not change the volume slider or the seek bar, so that a scroll of the window does not change them. Titles, device names and track labels are plain text. Each control has an accessible name (REQ-L10N-010). The icon buttons and the position slider have a label. The volume slider, the subtitle drop-down and the queue list get the name of their visible labels. The device drop-down puts the shown device into its own label, so a hidden label "Device" names it through a relation. Each queue row has its title as name, and the playing row has the description "Playing". GTK puts the header bar of the ToolbarView after the content in the Tab order. Thus the first focus goes to the device drop-down, and Tab goes from the top to the bottom. `tests/a11y/run.sh` shows the names and the Tab order on Xvfb (AT-SPI). | REQ-UI-010 |
| Player window, KDE | `sjurygg-qt --player [[--] DEVICE-ID]` (mockup 7, Kirigami, Breeze). The window uses the same session list, watch, texts and errors as the GTK window (`sjurygg-ui-model`). The tasks run on a tokio runtime, and each event goes to the Qt thread (`qt_thread().queue`). One window in the session holds the bus name `io.github.wireless_cable.Sjurygg.QtPlayer` (`DoNotQueue`). A second start calls `Show(s device)` of the interface `io.github.wireless_cable.Sjurygg.QtWindow` at `/io/github/wireless_cable/Sjurygg/QtWindow`, then ends with exit code 0. The first window then shows that device and raises itself, without an activation token. Seek and volume wait 250 ms for the next change. The window has no thumbnail: the frame shows a video icon. "Configure…" starts `sjurygg-qt --preferences` (the running program). Device names, titles, track labels and errors show as plain text (B3). The error banner and the combo box entries have own labels with `Text.PlainText`. `Kirigami.InlineMessage` and the default entries read markup. A `Show` call waits at most 5 s, and the window takes a device ID of at most 256 bytes. The error `FfmpegMissing` has the action "How to install ffmpeg", as in the GTK window (REQ-UI-030). The dialog texts are in `sjurygg-ui-model`. The dialog "Open the port" has the rules of the GTK window. The device and subtitle combo boxes have a maximum width, and the title and the queue rows elide. Thus long names do not push controls out of the window. The first focus is on the device combo box, with the focus ring of the Tab key. When the dialog "Install ffmpeg" closes, the focus goes to Pause/Resume. The Plasma style does not cut the text of a combo box, so the window cuts it with "…" (`TextMetrics`). The resource `qtquickcontrols2.conf` sets the Plasma style `org.kde.desktop` when `QT_QUICK_CONTROLS_STYLE` is not set. With another style that the user sets, Previous, Next and Stop can show no icon and no text. This is accepted. The hidden first argument `--self-check` makes the window print its values and end (IT-UI-011). | REQ-UI-011 |
| Choice of window | `sjurygg_dbus::ui_program(desktop, dirs)`: `sjurygg-qt` when `XDG_CURRENT_DESKTOP` has `KDE` between colons (any case) and `sjurygg-qt` is in `dirs`. Else `sjurygg-gtk`. `search_dirs` gives the folder of the running program, then the absolute entries of `PATH`. A program counts only with an execute bit. `sjurygg_dbus::locate` finds the other programs (CLI, "Configure…") with the same rules. When `sjurygg-qt` starts but its QML does not load (no Kirigami), it writes an error and ends with exit code 1. Then the user gets no window, not the GTK window. The daemon reads `XDG_CURRENT_DESKTOP` once at the start, and the notification click and the start with `open_window` use the result. `sjurygg prefs` starts `--preferences` of `ui_program`. Risk: the activation environment on Plasma can lack `XDG_CURRENT_DESKTOP`, and then the GTK window opens. | REQ-UI-012 |
| Preferences window, KDE | `sjurygg-qt --preferences` (mockup 8, part B, Kirigami `FormLayout`), started by `sjurygg prefs` on KDE Plasma and by "Configure…" of the Qt player window. It has the groups, the calls and the rules of the GTK window below, with the values and texts of `sjurygg_ui_model::prefs`. One window in the session holds the bus name `io.github.wireless_cable.Sjurygg.QtPreferences`. A second start calls `Show` of `QtWindow` as for the player window, and ends. Only the signals of the user (`activated`, `toggled`, `valueModified`) send a value, so a value from the daemon sends nothing back. A refused value or a failed call shows in a passive notification. The device list is below the form and uses the full width. Thus a long name or an open row does not move the label column. Each device row is a Tab stop. A click, Space or Return opens it and shows the limit controls, which are then in the Tab order. After the Remove dialog closes, the focus goes back to "Remove this device". The spin boxes show the same number text in every language (`decimal_text`). The device names, their second lines and the Remove dialog show plain text (B3). The Remove dialog has no title, because the title of a dialog reads markup. When the dialog opens, it stores the ID and the name of the device. Thus a later change of the list does not change the device that goes. The hidden first argument `--self-check` prints the values, toggles "Open player window when casting", presses Remove in the Remove dialog and ends (IT-SET-001). It does this only when the second device has the ID and the name of the fake daemon. With another device it changes nothing and ends with exit code 1. It also ends with exit code 1 after 30 s. The Qt thread of `sjurygg-qt` stays in the context of the tokio runtime until the end of `main`. zbus spawns a task when the last copy of a proxy with a signal subscription goes, and Qt drops proxies on its own thread. Without a runtime, that spawn panics in a cxx-qt destructor and aborts the program. | REQ-SET-001, REQ-MED-013 |
| Preferences window, GNOME | `sjurygg-gtk --preferences` (mockup 8, part B), started by `sjurygg prefs` on all desktops except KDE Plasma. GApplication keeps one instance with the app ID `io.github.wireless_cable.Sjurygg.Preferences`. The groups are Playback (`open_window`, `already_playing`, `image_advance`, `image_transition`), Conversion (`gpu`, `burn_in`), Devices and Network (`port`). Each change goes to the daemon with `SetSetting`, with no Apply button. With "Manually", the row for the image time does not show, and the row for the transition is insensitive (REQ-SET-004). A spin button sends its value 300 ms after the last change. When the daemon refuses a value, a toast shows the range of the setting in the language of the user, not the English detail of `InvalidArgument`. Then the window reads `GetSettings` again. The window follows `NameOwnerChanged` of the daemon name. When the daemon leaves the bus (also at its idle exit), the banner shows and the page is insensitive. When the daemon is back, the window reads all values again. The window makes no call to a daemon that left, so it does not start one. "Try Again" makes a call, and D-Bus activation starts the daemon. The Devices group shows each device of `ListDevices` as an expander row with the limit of `GetDeviceLimits`. In the row are the maximum resolution and the maximum bit rate (Mbit/s in steps of 0.1, 0 is no limit). A manual device also has Remove. A change of one part sends the other part as the daemon has it. A refused limit shows a toast, and the rows show the limits of the daemon again. Remove asks first: `AddDevice` cannot bring back the protocol, the pin and the name of a removed device. The row "Add device by address or QR…" calls `AddDevice`. After an add, the focus stays in the empty field, the field has no apply button, and the page scrolls to the field. A focused row shows completely on the page. The picker has the same Add row. The port row says that the daemon uses a new port after its next start: the daemon reads the port only when it starts. The window has no row "Keep PC awake while playing": the daemon always keeps the PC awake (REQ-CST-030). It has no row "Firewall port open" until REQ-NET-010 is built. `adw::SpinRow` does not show in the AT-SPI tree (libadwaita 1.9), so the number rows are action rows with a `gtk::SpinButton`. | REQ-SET-001, REQ-MED-013 |
| Shell media control | No own code. MPRIS from the daemon. | REQ-UI-020 |

Note: KDE Plasma also uses the GTK picker until `sjurygg-qt` has a picker.

## 7. Trust boundaries

```mermaid
flowchart LR
  subgraph TrustUser["Trusted: the user's session"]
    C["D-Bus clients"]
    D["sjuryggd"]
  end
  subgraph Untrusted["Untrusted: the LAN"]
    R["Receivers and other hosts"]
    M["mDNS answers"]
  end
  F[("Media files<br/>untrusted content")]
  C -- "B1: D-Bus calls" --> D
  C -. "B6: Windows named pipe" .-> D
  R -- "B2: HTTP requests" --> D
  M -- "B3: discovery data" --> D
  D -- "B4: protocol replies" --> R
  F -- "B5: ffprobe / ffmpeg input" --> D
```

| Boundary | Threat | Control |
|---|---|---|
| B1 | A client asks for a file outside the user's rights, or a non-file URI. | Session bus only (Windows: B6). URI check of [D-Bus interface](#4-d-bus-interface). |
| B1 | A file that changes between two opens, or a hung network mount, in a slideshow (REQ-CST-023). | `sources::prepare_show` opens each image one time for each load, to read its first bytes. `image::frame` opens it one time for each conversion. Each open has all checks of `sources::open_media`, and the daemon finds the format again from the file that it converts. The search has a limit of 10 s off the runtime threads. After it, the images of this search go one by one: the automatic advance starts no new search. The blocked thread stays until the mount answers, as for a single item. |
| B1 | A peer on the session bus calls `OpenFirewallPort`. | The call takes no value: only the daemon's own port opens, TCP, in the zone that the session stored. polkit asks for the password of an administrator (REQ-NET-010). A peer can change the port with `SetSetting` `port`. The new port applies at the next start of the daemon, and the next open opens that port. |
| B6 | Windows: another user or another computer connects to the daemon pipe, or makes the pipe first and acts as the daemon. | `sjurygg-win::pipe_server` makes each pipe instance with a protected access list that has one entry: all access for the user SID. It refuses remote clients. The first instance has `FILE_FLAG_FIRST_PIPE_INSTANCE`, so the daemon stops when the pipe exists already. The daemon checks the SID of each client process (`client_sid`). The client checks the server before the first message (`server_sid`). The user SID of the server process must be the user SID, and the owner of the pipe object too. The server PID alone is not sufficient. The PID stays when the process that made the instance ends and another process holds the handle. Then a new process can get the PID. `pipe_server` sets the user SID as owner (`O:` in the descriptor), also for an elevated daemon. Another user cannot set that owner without `SeRestorePrivilege`, so an administrator is not stopped. Without `O:`, the owner of a pipe that an elevated process makes is `Administrators`, and the check refuses the pipe. It opens the pipe with `SECURITY_IDENTIFICATION`, so the daemon cannot act as the client. A pipe of another user stops sjurygg on this computer, but it gets no message. |
| B2 | Another LAN host reads the user's files. | Token of 128 bits per item. IP allow-list: the server closes a connection from any other address before it reads the request. Only queue items. Server closed with no queue (REQ-NET-002, REQ-NET-003). The server closes a connection from another address before it parses a byte. The header timeout is 10 s. Each listener has at most 32 connections: it accepts no more until one closes. When the last session ends, the listener and all its connections close, also a response in progress. The end of a session cuts its own responses in progress, also when another session keeps the listener open. When the session revokes an item (the next item, a new load), a new request gets 404 at once. After 10 s, the server gives no more data to a response in progress, and it closes the connection. A device that stops reading holds its connection open until it reads again or the last session ends. It then gets only the data that is already in the buffers. The device can play the item before in that time, while the daemon probes and converts the next one. |
| B2 | Another LAN host makes the daemon start many `ffmpeg` runs (VOD restarts, see `transcoder`). | Only a request with the token of the item gets to a restart. The session starts one run at a time: a request that comes during a restart waits for it. At most 5 restarts in 30 s for each transcode: a request over the limit waits for a free restart, at most 20 s. At most 4 requests wait for segments at one time. Other requests get 503. |
| B2 | Path traversal through the URL. | Routes map tokens to items. The URL never contains a path. |
| B2 | A link in the HLS folder (`ffmpeg` can write the folder). | The server opens a segment with `O_NOFOLLOW` and `O_NONBLOCK`, only as a regular file, and serves it through its descriptor. A link or a FIFO gives 404. Windows: `open_item` checks the path of the open handle and locks the file. The server opens the file again by that path (`fd_path`) on a second handle, and then it releases the lock. Thus nobody can rename or replace the segment between the two opens. The daemon reads a playlist of `ffmpeg` (`transcode::read_playlist`) the same way, and at most 1 MiB of it. A link, a FIFO or a larger file is an error at once. The check that a segment or a playlist is there does not follow a link. Thus the answer to a request does not tell if a link target exists. |
| B2 | A compromised `ffmpeg` puts a URI in its playlist, and the receiver gets data from that URI or sends data to it (B5). | The receiver never gets a playlist file of the transcode folder. A VOD playlist comes from memory. The server writes a live playlist again from an allow list (see `http`). Thus a URI, a quoted value and an unknown tag do not get to the receiver. |
| B3 | A fake device name with control characters, many blank characters or a very long name in the menu. | Names are cut to 64 characters and stripped of control characters, Unicode format characters (Cf) and U+2028 and U+2029 before they reach a client. Each run of white space or blank characters (U+2800, U+3164, U+115F, U+1160, U+FFA0) becomes one space, and a name has no space at its ends. A name with nothing left shows the protocol. Not prevented: some invisible characters stay, because emoji and some scripts need them. Thus a name can still look up to 64 characters long. The ID of a discovered device is cleaned in the same way. The ID of an added device keeps its spaces, so that it stays the key of its limits. FCast device text (name, ID) is cleaned in the same way as Cast text. |
| B3 | A device name or a title puts markup or control characters in the notification. | `notify` cleans the text as in B4, cuts a device name to 64 and a title to 128 characters, and changes `<`, `>` and `&` to `‹`, `›` and `＆`. The portal backends drop `markup-body` and give `body` to the server unchanged, and a server with `body-markup` reads it as markup. An escape (`&lt;`) shows as text on gnome-shell. `notify` takes `ActionInvoked` only from the unique name that owns the portal or `org.freedesktop.Notifications` when the session starts. Another bus peer cannot press a button. |
| B3 | A device name or ID breaks the Dolphin service menu file. | The text goes through `servicemenu` escaping. A desktop-entry value has no control character, and `\` is escaped. In `Exec`, `"`, the backtick, `$` and `\` get a backslash, and `%` is doubled. Action keys are a fixed word and a number (`Added00`, `found00`, …), never device text. |
| B3 | A discovered device has the name of an added device and an address in its name, so it looks like the added device. | Only the row of an added device has the ID prefix `manual:`. The added devices come first, and a separator or a heading is between them and the discovered devices (REQ-FMI-003, REQ-UI-040). |
| B3 | A new mDNS announce changes the pin of a device. | The daemon stores only the pin of a pairing link or a QR code. An mDNS announce cannot change it. The `fp` of an announce is the TLS check of that connection only, and the daemon does not store it (REQ-DSC-011). Not prevented: a fake FCast receiver on the LAN. A host that announces the mDNS name of a discovered device can receive the connection to that device and the URLs. A pin from a pairing link or a QR code prevents this only for the added `manual:` entry. The discovered entry of the same receiver stays in the list and has no pin, so the user must cast to the added entry. The menus and the picker show the added entry first, with its address ([Front-ends](#6-front-ends)). The pin works only while the receiver keeps its key. After a new key, the user must first remove the added entry (the daemon refuses another pin for it), and then add the receiver again. The trade-off: a false announce with no `fp` makes a discovered device use FCast v3 without TLS. |
| B3 | An announce with another mDNS name, but with the cleaned ID of a known device, replaces that device. | The registry keeps the raw mDNS name of each discovered device (`Device::instance`). An announce or a goodbye with another raw name does not change the entry. The second device gets its own ID: the usual ID, `~` and an FNV-1a hash of the raw name. When another device has this ID, the daemon makes the next hash, so a fake cannot keep a device out with such a name. The device keeps its ID until it goes, also when the first device goes earlier. A Cast device can rename its mDNS instance while the old name is still in the list. Then it keeps the `~` ID until it goes or the daemon starts again. The device limit of the usual ID does not apply in this time. |
| B4 | A malformed or oversized protocol frame. | Size limit per frame. Malformed messages are skipped (castv2 rules). Every socket write has a timeout. Status events are dropped when the consumer is slow (the latest wins). The FCast backend keeps at most 64 events for the session. When this queue is full, a new error replaces the newest error of its kind. Each other event that does not fit closes the connection. The daemon logs a device error at info one time, and the same error again at debug. At most 5 device errors of one item go to the log at info, and the others at debug. Device text (`reason`, `display_name`) is cleaned and cut to 256 characters. A URL token in device text is hidden (`/t/<token>`), also when control characters split it. The daemon checks a pin from the settings file before it uses it. The protocol must be FCast. The value must be a SHA-256 hash in base64, also for an `fp` in mDNS. The client refuses an app reply with no session ID or transport ID. FCast v4 pins the certificate (REQ-DSC-011, REQ-DSC-012). A pinned device gets no media URL unless the session is FCast v4 with TLS (§3.5). |
| B4 | A web server leads the daemon to a device on the home network, with a redirect or a playlist (REQ-WEB-020). | `webfetch` checks the address of each connection. A private address needs a page on a private address. For a URL of a redirect or a playlist, the server that sent it must have a private address too. `webrelay` keeps this right with each name of a playlist URI. Not prevented: the /56 rule for global IPv6 addresses is a guess of the size of the home network. A home device outside the /56 counts as public. A host of other people in the /56 counts as private. |
| B4 | `CastYouTube` sends data to `youtube.com` (REQ-WEB-050). | `youtube` sends only the screen ID of the device and the lounge token that `youtube.com` gave for it. It also sends the video ID, the start position, a random client ID of 26 letters and fixed client fields (name `sjurygg`). It sends nothing of a Google account and no other data of the user. Google also sees the IP address of the computer. The requests go only to `https://www.youtube.com`, through `webfetch`. It uses the system roots and the TLS check, and only public addresses. It follows no redirect. Each request has 20 s, and each answer has at most 64 KiB. The `SID` and `gsessionid` of an answer must have only `A-Z`, `a-z`, `0-9`, `_` and `-`. No log line and no error text holds the lounge token. Not prevented: a fake Cast device can give the screen ID of another TV, and then that TV plays the video. |
| B4 | A fake Cast device on the LAN. | Not prevented: sjurygg does no Cast device authentication. A fake device can receive the URLs it is given. It cannot reach other files (B2). |
| B5 | A crafted media file exploits `ffprobe`. | `ffprobe` reads the file that `sources` opened once, through `file:/proc/self/fd/0` on Unix (`-fd 0 -i fd:` on Windows), so it never opens the path again. It runs with `-protocol_whitelist file` (`fd` on Windows) and `-format_whitelist` of `planner::DEMUXERS`, or of the one demuxer of a subtitle, PNG, WebP or GIF file. A decoded picture has at most 100 MP (`-max_pixels`) and a picture subtitle at most 8 294 400 px (`-max_pixels:s`). The output is at most 1 MiB. A run has a limit of 30 s, and the daemon kills it after that. It runs in the sandbox of REQ-ARC-007 with a limit of 1 GiB address space. |
| B5 | A crafted media file exploits `ffmpeg`. | `ffmpeg` reads the open file as `file:/proc/self/fd/0` on Unix (`-fd 0 -i fd:` on Windows) with `-nostdin`, `-protocol_whitelist file` (`fd` on Windows) and `-f` from `planner::DEMUXERS` or `planner::IMAGE_DEMUXERS`. Thus it never opens the path again and never opens `hls`, `concat` or `dash`. It runs with `-readrate` and `-fps_mode vfr`, so a file cannot make output faster than the play speed. The output folder has mode 0700, a limit of 2 GiB, a sliding window and a deletion at the end of the item. The limit counts 1 MiB more for each file. It does not cover a file without a name that the tool still holds open. It also does not cover the data that the tool writes between two checks (up to 5 s). The deletion gives the user the permissions on each folder in it again, and it follows no link. Thus a tool that takes the permissions of a folder, or makes very deep folders, cannot keep its data in `$XDG_RUNTIME_DIR`. The removal of old folders at the start of the daemon works in the same way. It runs in the sandbox of REQ-ARC-007. |
| B5 | A crafted picture in a slideshow gets to the run with the GPU. | The encode run of a slideshow reads only raw frames that the daemon checked. Each frame has exactly width × height × 1.5 bytes. This run has `-f rawvideo`, and `rawvideo` is the only name in its format list and in its codec list. The image file goes only to the conversion run, which has no GPU and no writable folder. |
| B5 | Sandbox on Windows (REQ-ARC-007). | The launcher `sjurygg-sandbox.exe --memory BYTES [--write FOLDER] -- TOOL ARGS…` (`sjurygg_win::sandbox`) starts the tool. The AppContainer profile `sjurygg.ffmpeg` has no capabilities. So the tool has no network (also not the loopback), no user files and no access to the pipe of the daemon. The launcher adds an allow entry for the container SID to two objects. The transcode folder (`--write`) gets read, write and `FILE_DELETE_CHILD` with inheritance. The files and folders in it also get `DELETE` (an inherit-only entry). So the tool cannot remove or rename the folder itself. The launcher also gives the transcode folder a Low mandatory label that its files inherit (`S:(ML;OICI;NW;;;LW)`). The tool runs at Low integrity, and without the label the no-write-up rule refuses each write into the folder. No other path gets a label. The tool file gets read and execute, never its folder, and an error there is not used. A file or folder with a NULL access list (all access for everyone) does not change. On a FAT or exFAT volume, files have no access lists. There the tool can read and write all files of that volume. A shared ffmpeg build in a user folder cannot load its DLLs: the error tells the user to use a static build or Program Files. The job of the launcher has the memory limit of `planner::Job::limits` and one process, so the tool cannot start another process. It also has `KILL_ON_JOB_CLOSE` and `DIE_ON_UNHANDLED_EXCEPTION`. It has no UI limits. The launcher runs in the outer job of the daemon (`planner::spawn_confined`), and a nested job cannot have UI limits (Microsoft documentation of nested jobs and of `AssignProcessToJobObject`). The AppContainer process runs at low integrity, so it cannot send window messages to the windows of the user (UIPI). The tool gets only the standard handles (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`) and an environment with `SystemRoot` and `LOCALAPPDATA` only. Without `LOCALAPPDATA`, `CreateProcessW` of an AppContainer process fails with error 203. Windows sets `LOCALAPPDATA`, `TEMP` and `TMP` of the tool to the folder of the container. Its current folder is `%SystemRoot%\System32`, and it has no console window. Its command line is the text after `--`, as the daemon wrote it. That text must start with the tool path of the options, else the launcher fails. An error of the launcher gives exit code 125 and one line on standard error. `--remove` removes the profile, for the uninstaller. Each run gets its own handle of the item (`platform::tool_input`, `sjurygg_win::reopen`): a `try_clone` shares the file offset on Windows, and the `fd` protocol does not seek to the start. The new handle must be the same file (volume and file index). Accepted: all runs share one container SID, so two transcodes at the same time can read the segments of each other. The tool can read `C:\Windows` and `Program Files`. Windows has no file size limit. Before a Windows release, these need a check in a Windows test VM. The first items are T1 to T10, ffmpeg in Program Files and the hardware encoders in the container. The other items are Smart App Control with an unsigned launcher, the clipboard and the global atoms. |
| B5 | Windows: the lock of a queue item. | `open_item` shares the file for reading only. When another program writes a file, the file cannot become a queue item. While the item is in the queue, nobody can move, rename or remove it. |
| B5 | Sandbox on Unix (REQ-ARC-007). | `planner::command_on` (a run on a file) and `planner::command` (each other run) make the `ffmpeg` and `ffprobe` commands: `bwrap`, then `prlimit --as --fsize`, then the tool. `--nproc=512` applies only in the new user namespace of `--unshare-user`: outside it, the limit counts all threads of the user. `bwrap` gets `--unshare-all --die-with-parent --new-session`, and `--unshare-user --disable-userns` when this `bwrap` has them (0.8 and later). `bwrap` clears the environment: the tool gets only `PATH=/usr/bin:/bin`, and `LIBVA_DRIVER_NAME` and `LIBVA_DRIVERS_PATH` when the daemon has them. Not `--ro-bind / /`: that shows `$HOME` and the sockets in `$XDG_RUNTIME_DIR` (the session bus), and a socket works without a network. The sandbox has `/usr`, `/etc`, `/opt`, `/bin`, `/sbin` and `/lib*` read-only, and a new `/dev` and `/proc`. After the last bind, `--remount-ro` makes `/` and `/dev` read-only, and there is no `/tmp` (a writable tmpfs, also `/dev/shm`, is memory outside the address space limit). A transcode and the encoder test also have the render nodes of `transcode::render_nodes`, `/dev/nvidia*`, `/sys/dev` and `/sys/devices` (VAAPI fails without `/sys`). Only the folder of a transcode is writable. Only the descriptors 0, 1 and 2 reach the tool. The JPEG or the raw frame of an image is stdout, so the sandbox needs no path of it. The input is stdin, on a read-only mount. `planner::command_on` gives the open file to `bwrap` as descriptor 0, and `--ro-bind-fd 0 /input` mounts it read-only. `bwrap` mounts the file by the kernel name of the descriptor. Then it compares the device and the inode of the mounted file with the descriptor, and stops when they are different. It closes the descriptor before the tool starts. In the sandbox, `/bin/sh` opens `/input` as standard input and becomes the tool. Thus the tool cannot open the input for writing, truncate it, or change its mode bits, its times or its attributes. It can still seek in it. The standard input of the encode run of a slideshow is a pipe from the daemon. The address space limit is 1 GiB for a probe and 2 GiB for an image or a subtitle conversion. It is 6 GiB for a transcode and the encoder test. libx264 has 8 threads, so a 4K transcode needs 3 GiB on any number of CPUs. The file limit is 64 MiB, and 2 GiB for a transcode. `planner::Job::limits` gives the reasons for each limit. Killing `bwrap` stops the tool. The first command makes a test run: `ffmpeg -version` through the full command. Fail closed: when `bwrap` is missing or the test run fails, both functions give an error with `planner::NoSandbox` and no tool runs. The log shows the cause once, and the next command makes a new test run. A probe without the sandbox is the same as a missing `ffprobe` (REQ-MED-014): a file that the receiver plays as it is still plays. Each other item fails with the error `SandboxMissing`. A `prlimit` or a tool outside the system folders is bound at its path. Its libraries are not, so such a tool fails the test run. Only in Flatpak (`/.flatpak-info`) the tool runs without `bwrap`. No Flatpak build exists yet, and the code marks that branch. `prlimit` applies when the machine has it. Ubuntu 24.04 and later can refuse the user namespace of `bwrap` through AppArmor: the error then tells the user to permit it (README). Accepted: in two cases there is no read-only mount, and the tool gets the descriptor of the daemon. It runs as the user, so it can then open its input again for writing through `/proc/self/fd/0`. It can also change the mode bits of the file (also setuid) with `fchmod`. The first case is a `bwrap` without `--ro-bind-fd`. Version 0.10 and later have it, and so have the security updates of Ubuntu 24.04 (0.9.0-1ubuntu0.1). The daemon finds out with a second test run, and logs a warning when that run fails. The mount then stays off until the daemon ends, also when the cause of the failure was a different one. The second case is a file whose kernel name does not lead to it. The user removed the name that the daemon opened, or it is an unnamed file of the daemon. `bwrap` cannot mount it. Another hard link of the file can still exist, and then another user can possibly open the file by that name. The tool can read `/etc` and `/sys`, which tell the machine and the user names. Risk: NVENC can need more than the address space limit. |

## 8. Cross-cutting rules

### 8.1 Errors

- Library crates return typed errors (`thiserror`). The daemon maps them to D-Bus error codes with arguments.
- Clients translate the code into the text of mockup 5. The daemon translates only the text of its own
  notifications. Both use the gettext domain `sjurygg` (REQ-L10N-001).
- No `unwrap` or `expect` on data from the network, from files or from D-Bus.

### 8.2 Logging

`tracing` with `tracing-journald`. With `SJURYGG_DEBUG_PLAYLIST=1` in its environment, the daemon writes the first playlist that a receiver gets of each transcode to the log, on one line. The daemon reads the variable once, at the first playlist request. The line is the playlist that the receiver gets, so it has only HLS tags and segment names `s<n>.ts`. With the same variable, the daemon also logs each HTTP request of a receiver. The line has the method and the name. The name is `s<n>.ts`, `playlist`, `file` for a whole file, or `other`. For the web relay, it is `web-playlist` for `p`, or a strict name `u<n><ending>` (the parser of `webrelay`). Then come "(range)" for a range request and the status code. Then comes `type=` with the essence of the `Content-Type` (`video/mp2t`). Then come the `Content-Length` of the answer and the time to the answer in milliseconds. When the relay answers 502 or 403, `reason=` comes last, with fixed text of the relay. The line has no token, no path and no URL. With `SJURYGG_NO_DISCOVERY=1` in the environment of `sjuryggd`, no mDNS and no FCast browser starts, and so no socket listens on `0.0.0.0`. Added devices still work. The Windows VM tests set it, because a socket on `0.0.0.0` opens the prompt of Windows Defender Firewall, and an answer adds a firewall rule. Windows: `platform::LogFile` writes `%LOCALAPPDATA%\sjurygg\sjuryggd.log`. At 1 MiB it becomes `sjuryggd.old.log`, and a new file starts. So the log of one daemon takes about 2 MiB. When the rename fails, the log goes on in the same file. The daemon tries again after 1 MiB more. (The rename fails when another program has the old file open.) The folder has the access list of `%LOCALAPPDATA%` ([Windows](#22-windows)). Without `%LOCALAPPDATA%`, or when the file does not open, the log goes to stderr, with one line that tells why. The same rules apply to the lines as to the journal. A log line never contains a token or a full file path at level `info` or above. With `SJURYGG_CAST_TRACE=1` in the environment of `sjuryggd`, the Cast client logs each received `MEDIA_STATUS`, `RECEIVER_STATUS` and `CLOSE` at `info`. The line has the player state, the idle reason, the media session ID, the time, the request ID and the app IDs. It has no title, no URL, no `contentId` and no session or transport ID: a flag `ours` tells if the message is from the joined app. The client reads the variable once for each process.

### 8.3 Settings

The daemon owns `settings.toml`. Clients change settings only through `SetSetting`. The file holds settings, manual
devices with pinned FCast fingerprints. Nothing else (REQ-SET-020).

`GetSettings` returns these keys. `SetSetting` takes the same keys and refuses a wrong type or a value out of range
with `InvalidArgument`. It refuses an unknown key the same way.

| Key | Type | Range | Requirement |
|---|---|---|---|
| `already_playing` | `s` | `ask`, `append`, `replace` | REQ-SET-002 |
| `image_advance` | `u` | 0 (manual), or 1 to 3600 seconds | REQ-SET-003 |
| `image_transition` | `s` | `none`, `fade`, `fade_black`, `slide`, `wipe` | REQ-SET-004. Default `fade`. |
| `port` | `q` | 1024 to 65535 | REQ-NET-005 |
| `open_window` | `b` | true, false | REQ-UI-002 |
| `gpu` | `s` | `auto`, `cpu_only` | REQ-MED-012. The transcoder uses it: `cpu_only` selects `libx264`. A new value starts a new encoder test. The daemon keeps the test result only while `ffmpeg` is in `PATH`. It keeps it only for the same `ffmpeg` file: real path, size, modification time and inode. Each transcode makes one stat for this check. After the user installs or replaces `ffmpeg`, the next transcode makes the test, and no daemon restart is necessary. A new `libavcodec` with the same `ffmpeg` file keeps the old result until a daemon restart. |
| `burn_in` | `b` | true, false | REQ-MED-022 |

The `[limits."<device ID>"]` tables hold the quality limits of REQ-MED-013, with optional `max_height` and `max_bitrate`. They change only through `SetDeviceLimit`. A new session reads the limit of its device.

Manual devices change only through `AddDevice` and `RemoveDevice`. Each `[[devices]]` entry has `address`, and
optional `port`, `protocol`, `fcast_fingerprint` and `name`. `name` is the receiver name from an FCast pairing link. It
is untrusted: the daemon cleans it (B3). An entry with no `name` loads.

The daemon ignores a `[[pins]]` table on load, and the next write removes it.

If `settings.toml` does not parse, the daemon uses the defaults and refuses every write with `SettingsFile`. It does
not write over the user's file.

### 8.4 Installed files

| File | System path | `install.sh` (REQ-PKG-004) | Flatpak |
|---|---|---|---|
| `sjuryggd`, `sjurygg`, `sjurygg-gtk` | `/usr/bin/` | `~/.local/bin/` | In the Flatpak |
| `sjurygg-qt` | `/usr/bin/` | `~/.local/bin/`, only when `ldd` finds all its libraries. Else `install.sh` writes "sjurygg-qt skipped: Qt libraries missing" (or "ldd is missing") and goes on, and `ui_program` uses the GTK window. `ldd` does not find a missing Kirigami QML module. | Not decided |
| D-Bus service | `/usr/share/dbus-1/services/io.github.wireless_cable.Sjurygg.service` | `~/.local/share/dbus-1/services/`, `Exec` set to `~/.local/bin/sjuryggd` | Exported |
| `.desktop` files and metainfo | `/usr/share/applications/`, `/usr/share/metainfo/` | `~/.local/share/applications/`, `Exec` and `TryExec` set to `~/.local/bin/sjurygg-gtk`. Metainfo when the tarball has it | Exported |
| Nautilus / Nemo / Caja extension | `/usr/share/nautilus-python/extensions/`, the Nemo and Caja equivalents | `~/.local/share/{nautilus,nemo,caja}-python/extensions/sjurygg.py` | Copied by "Install file-manager integration" into `~/.local/share/…` |
| Dolphin service menu | Written by the daemon into `~/.local/share/kio/servicemenus/` | Same. `--uninstall` removes it | Same, with `xdg-data/kio/servicemenus:create` |
| Translations (`sjurygg.mo`) | `/usr/share/locale/{de,zh_TW}/LC_MESSAGES/` | `~/.local/share/locale/{de,zh_TW}/LC_MESSAGES/sjurygg.mo`. `--uninstall` removes the language folders when they are empty | In the Flatpak |
| Thunar action | Merged into `~/.config/Thunar/uca.xml` by the integration step | Not written | Not written. The app shows a text to copy |

`install.sh` needs an absolute `HOME`, else it stops. It uses `$XDG_DATA_HOME` in place of `~/.local/share` when
that is an absolute path, and ignores a relative one (XDG Base Directory Specification). The bin folder goes into the
`Exec` lines without quotes. Thus `install.sh` refuses a bin folder path with other characters than letters, digits
and `/ . _ + @ -`, for example a space. It writes the `Exec` and `TryExec` lines with `printf`, not with a `sed`
replacement.

`install.sh` checks all target files before it writes one. A file that it did not install stops it with an error,
also a broken symbolic link. It writes the list of its files to `~/.local/share/sjurygg/install-manifest`. Each file
goes into the list before the file goes into place, so `install.sh` and `install.sh --uninstall` also work after an
install that failed. A new `install.sh` removes the files of the old list that it does not install again.
`install.sh --uninstall` removes each file of the list, the list, and the Dolphin service menu of the daemon. It takes
the menu file as the daemon's only when it is a regular file with the first line `#!/bin/false` and an `Exec=` line
that starts with `sjurygg cast`. The daemon translates the submenu name, so the name does not identify the file. The settings in `~/.config/sjurygg/` stay. The list is a file in the user's home, so
`install.sh` does not trust it. It removes a path of the list only when the path is absolute and in the bin or
data folder, with no `.` or `..` part. It skips another path with a warning.

After an install or an uninstall, a `sjuryggd` can still run the old program: Linux shows its program file as
`~/.local/bin/sjuryggd (deleted)`. Its old D-Bus methods do not match the new clients. `install.sh` uses
`$DBUS_SESSION_BUS_ADDRESS`, else `$XDG_RUNTIME_DIR/bus`. Without both, it does no check. It asks the bus for the PID
of the name owner (`GetConnectionUnixProcessID`, which starts no daemon) and reads `/proc/<pid>/exe`. When it is the
old file, `install.sh` calls `GetManagedObjects`. Only a good reply without a `Session1` object lets it stop the
daemon, with one line. D-Bus starts the new program at the next call. When a session runs, or when the call fails or
gets no reply in 5 s, the daemon stays. Then `install.sh` writes the `kill <pid>` command for after the cast. Without
`dbus-send`, `install.sh` finds the old daemon with `pidof` and writes the same command. A daemon on another bus is
not asked.

The daemon also checks itself. At each step of the idle exit without a session, `dbus_api::exe_replaced` reads
`/proc/self/exe` (Linux only). When it ends with `" (deleted)"` and no call came for 100 s (a sixth of the limit),
the daemon exits. The quiet time holds a `Cast` call that has no session yet. This also covers a package update.
A `cargo build` also replaces the program of a daemon that runs from `target/`, so that daemon exits when it is idle.

`packaging/tarball.sh` makes the tarball `sjurygg-<version>-<arch>.tar.gz` with `install.sh`, `bin/` and `share/`. The
version comes from `[workspace.package]`. The files in the tarball have owner and group 0.
`packaging/test_install.sh` tests all of this with a temporary `HOME`.

### 8.5 Environment of the activated daemon

The session `dbus-daemon` starts `sjuryggd` with its activation environment. The daemon gives this environment to the
player window that a notification click starts (`notify`). With systemd and
`dbus-daemon --systemd-activation`, the bus process can start before `gnome-session`, and then its own environment has
no `DISPLAY` and no `WAYLAND_DISPLAY`. The systemd user environment has both. The daemon then needs `gnome-session` to
add them to the activation environment of the bus (`UpdateActivationEnvironment`). Without them the player window cannot open. The
service file has no `SystemdService=`. Upgrade: a systemd user unit with `SystemdService=`, which gets the systemd user
environment.

### 8.6 Translations

All programs use the gettext domain `sjurygg` (REQ-L10N-001). The folder `po/` has:

| File | Content |
|---|---|
| `POTFILES` | The files with translatable text |
| `LINGUAS` | The languages: `de`, `zh_TW` |
| `sjurygg.pot` | The template. `python3 -I po/extract.py` makes it and merges it into each `.po` file with `msgmerge`. |
| `de.po`, `zh_TW.po` | The translations. zh_TW uses traditional characters and Taiwan usage. |

`po/extract.py` reads the Rust strings itself: xgettext 0.23 has no Rust lexer, and its C lexer keeps the spaces after
a Rust line continuation. It takes the first string of `tr(…)` and `n_(…)` and the two strings of
`dngettext(DOMAIN, …)`. A constant that goes to `tr` has `n_` on its literal. For the Python extension and the
`.desktop` file it uses xgettext. A text field such as `{name}` stays in the translation: the program puts the value in
after the translation, the device text last.

- `sjurygg-gtk` uses glibc gettext (`gettext-rs`). GTK calls `setlocale`. glibc translates only when the system has
  the locale of `LANG` (`locale -a`). Without it, the text stays English.
- `sjuryggd` reads `sjurygg.mo` itself (module `l10n`): glibc gettext needs `setlocale`, which is `unsafe` in a
  program with threads. It picks the language from `LANGUAGE`, `LC_ALL`, `LC_MESSAGES` and `LANG`, as gettext does.
  It translates the notifications and the Dolphin menu. The file has no plural text.
- The Nautilus extension uses the Python `gettext` module.
- The CLI is English. `sjurygg cast --wait` shows the error texts in English.
- `sjurygg_dbus::locale_dir()` gives the first folder with a `sjurygg.mo`: `<bin>/../share/locale`, then
  `$XDG_DATA_HOME/locale` when `XDG_DATA_HOME` is absolute. Else `SJURYGG_LOCALEDIR` of the build, else
  `/usr/share/locale`. The extension uses `<data>/locale` when it has a `sjurygg.mo`.
- `packaging/tarball.sh` makes the `.mo` files with `msgfmt --use-fuzzy` and the `.desktop` file with
  `msgfmt --desktop`. A fuzzy entry is a translation that nobody checked yet. `install.sh` installs the `.mo`
  files in `<data>/locale/<lang>/LC_MESSAGES/`.
- Risk: a daemon that D-Bus activation starts gets the activation environment of the bus. When that has no `LANG`
  (and no `LANGUAGE`), the notifications and the Dolphin menu are English, also on a German desktop.
- Risk: with `install.sh` and a custom `XDG_DATA_HOME`, the `.mo` files are in `$XDG_DATA_HOME/locale`, not next to
  `~/.local/bin`. `locale_dir()` looks there too, but only when the program has the same `XDG_DATA_HOME`. The
  activated daemon may not have it, and then its texts are English.
- The test `ci_l10n_001_pot_and_translations_are_complete` runs `po/extract.py --check`. It fails when the code has a
  string that `sjurygg.pot` does not have, or when a `.po` file has no translation for one. It also fails when a
  translation does not have the same `{fields}` as its English text. A call with a raw string (`r"…"`) or with an
  escape that `extract.py` does not know also makes it fail.

## 9. Test architecture

```mermaid
flowchart LR
  UT["Unit tests<br/>sjurygg-core, castv2 framing,<br/>planner, tokens"]
  IT["Integration tests<br/>sjuryggd + fake receivers"]
  DT["Device tests<br/>approval per run"]
  FAKE["crates/fake-cast<br/>scripted CASTV2 receiver"]
  FREC["FCast desktop receiver<br/>Flathub org.fcast.Receiver"]
  REAL["Real devices"]
  IT --> FAKE
  IT --> FREC
  DT --> REAL
```

- The fake Cast receiver (`crates/fake-cast/`) plays scripts. `crates/castv2/tests/fake.rs` has these:
  - Normal play, a busy device, a stopped app, a new `sessionId`.
  - `LOAD_FAILED`, other device errors, `LAUNCH_ERROR`, a late device error.
  - Heartbeat both ways, no PONG, a device that does not read.
  - A short read, a malformed and an unknown message, an oversized frame.
  - `LOAD` on the wire, a Cast group port, many status entries.
  - Device text cleaning, an app reply with empty IDs, `Ended` only for IDLE on the joined transport.

  Each `castv2` rule of [Google Cast client](#34-google-cast-client-castv2) has one script.
- Integration tests run in the test process, inside `sjuryggd`. Each test starts a private `dbus-daemon --session` and a
  fake receiver. The tests are under the Cargo feature `it`, with `cargo test -p sjuryggd --features it`. The MPRIS
  tests use `playerctl`, a real MPRIS client, to check the wire format.
- The end-to-end test is `it_cst_001_cast_next_stop_end_to_end` in `manager.rs`. It adds a fake Cast device and casts a
  folder through D-Bus. Then it requests the item over HTTP and calls `Next` and `Stop`. At the end, the session object
  is gone.
- The test of the Nautilus, Nemo and Caja extension is in the gate:
  `env -u DISPLAY -u WAYLAND_DISPLAY dbus-run-session -- python3 -I integrations/nautilus/test_sjurygg.py`.
- The tests against the FCast Receiver Desktop have `#[ignore]` and are not in the gate. They need the variable
  `SJURYGG_IT_FCAST_FP`. The receiver has a new fingerprint at each start, so read it again for each run.
- A closed port in a test is `127.0.0.1:1` (`manager::tests::CLOSED`). Never use a listener that the test dropped: a
  parallel test can bind the freed port at once.
- The fake receiver sends a `MEDIA_STATUS` only when a test sends one, like the Default Media Receiver.
  `fake_cast::media_status_at(id, state, current_time, playback_rate)` makes such a payload. A test of the counted
  position sends one `PLAYING` and then nothing.
- Test images are in `crates/sjuryggd/testdata`. `tile5008.hevc` is one 5008 x 5008 HEVC picture. The `grid_heic`
  builder in the `sessions` tests puts 4 of them in a HEIF tile grid, as a test of the limit on tile grids.
- The tests of the GTK picker need a graphic session. Use a virtual X server and a private bus, never the user's
  screen:

  ```sh
  dbus-run-session -- sh -c '
    Xvfb :77 -screen 0 520x520x24 -nolisten tcp &
    dbus-update-activation-environment DISPLAY=:77 GDK_BACKEND=x11
    DISPLAY=:77 GDK_BACKEND=x11 GSK_RENDERER=cairo GDK_DEBUG=no-portals ADW_DISABLE_PORTAL=1 \
      target/debug/sjurygg-gtk --picker FILE'
  ```

  Pick a free X server number. A driver script reads and clicks the widgets through AT-SPI (`gi.repository.Atspi`). Do
  not set `GTK_A11Y=none` when a driver needs AT-SPI. Start a fake daemon on the private bus first. Stop the Xvfb at the
  end. No gate step runs this recipe.
- IT-UI-011 (`crates/sjurygg-qt/tests/self_check.rs`, feature `it`) starts its own `dbus-daemon` from a config file
  with no service folder, so no call starts the installed `sjuryggd`. The test asserts that `ListActivatableNames` has no
  sjurygg name. A zbus fake daemon serves `Daemon1` and one `Session1`. Then `sjurygg-qt --self-check` runs with
  `QT_QPA_PLATFORM=offscreen`, and the test compares the printed values. A QML warning on standard error fails the test,
  so a binding to a missing property fails it too.
- `qmllint` checks the QML files against the types that the build writes to
  `${CARGO_TARGET_DIR:-target}/cxxqt/qml_modules`. A warning fails the gate step.
- Device tests follow REQ-TST-030.

## 10. Decisions

| ID | Decision |
|---|---|
| AD-1 | Rust, one Cargo workspace. |
| AD-2 | Own CASTV2 client. FUTO SDK only for FCast and discovery. |
| AD-3 | One daemon, clients on D-Bus. |
| AD-4 | The session owns the queue. A receiver has one item at a time, or one slideshow stream of images that are in sequence in the queue (REQ-CST-023). |
| AD-5 | `ContentSource` trait as the relay seam. |
| AD-6 | KDE windows with `cxx-qt` and Kirigami, so they stay in Rust. |
| AD-7 | Dolphin through a daemon-written service menu. No C++ plugin. |
| AD-8 | Application ID `io.github.wireless_cable.Sjurygg`. |

