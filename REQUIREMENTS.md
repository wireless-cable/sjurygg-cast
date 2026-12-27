# sjurygg — Requirements Specification

sjurygg casts local files from the Linux desktop to Google Cast and FCast receivers. The user selects files in a
file manager and picks a device from the "Cast to Device" menu. The PC serves the files and the receiver plays them.

| | |
|---|---|
| **Language** | Rust (see REQ-ARC-004) |
| **Licence** | GPL-3.0-or-later |
| **Repository** | `github.com/wireless-cable/sjurygg-cast` |
| **Mockups** | In `docs/design/canvas/project/`: 1 `Main.dc.html` (Nautilus menu), 2 `Dolphin.dc.html`, 3 `QueueDialog.dc.html`, 4 `Notification.dc.html`, 5 `Errors.dc.html`, 6 `PlayerGnome.dc.html`, 7 `PlayerKde.dc.html`, 8 `Settings.dc.html`, 9 `Picker.dc.html` |
| **Keywords** | MUST / MUST NOT / SHOULD / MAY per RFC 2119 |

## Contents

<!-- TOC -->
- [1. How to read this document](#1-how-to-read-this-document)
  - [1.1 Requirement format](#11-requirement-format)
  - [1.2 Areas](#12-areas)
- [2. Product goal](#2-product-goal)
  - [2.1 Scope of the first release](#21-scope-of-the-first-release)
  - [2.2 Non-goals for the first release](#22-non-goals-for-the-first-release)
- [3. Architecture and platform](#3-architecture-and-platform)
- [4. Device discovery and pairing](#4-device-discovery-and-pairing)
- [5. File-manager integration](#5-file-manager-integration)
- [6. Cast sessions and the queue](#6-cast-sessions-and-the-queue)
- [7. Media formats, transcoding and subtitles](#7-media-formats-transcoding-and-subtitles)
- [8. HTTP server, network security and firewall](#8-http-server-network-security-and-firewall)
- [9. Web casts](#9-web-casts)
  - [9.1 Web URL and session data](#91-web-url-and-session-data)
  - [9.2 Download proxy and address check](#92-download-proxy-and-address-check)
  - [9.3 Cookies](#93-cookies)
  - [9.4 Tab stream](#94-tab-stream)
  - [9.5 YouTube](#95-youtube)
  - [9.6 The queue question](#96-the-queue-question)
  - [9.7 Later release](#97-later-release)
- [10. Notification, player window, MPRIS and dialogs](#10-notification-player-window-mpris-and-dialogs)
- [11. Settings and preferences](#11-settings-and-preferences)
- [12. Command line](#12-command-line)
- [13. Languages and accessibility](#13-languages-and-accessibility)
- [14. Packaging and installation](#14-packaging-and-installation)
- [15. Test strategy](#15-test-strategy)
- [16. Relay device (later release)](#16-relay-device-later-release)
<!-- /TOC -->

## 1. How to read this document

### 1.1 Requirement format

Each requirement has a stable identifier `REQ-<AREA>-<NNN>`. An identifier is never reused or renumbered.
Section numbers can change. Requirement identifiers do not change.

> **REQ-XXX-000 (MUST)** — Short title.
> **Requirement:** what sjurygg must do.
> **Acceptance:** the observable criteria that decide pass or fail.
> **Tests:** the test identifiers. A test that does not exist yet has the prefix `(planned)`.

Every MUST and MUST NOT has an Acceptance line. A block can also have a `**Rationale:**` line.

Numbers come in blocks of ten for each sub-topic. A withdrawn requirement keeps its number and receives the mark
`withdrawn` with the reason.

Test identifiers:

| Form | Meaning |
|---|---|
| `UT-<AREA>-<NNN>` | Unit test (`cargo test`, no network) |
| `IT-<AREA>-<NNN>` | Integration test against a fake receiver or the FCast desktop receiver on the same machine |
| `DT-<AREA>-<NNN>` | Device test on a real receiver. Each run needs approval (REQ-TST-030). |
| `MV-<AREA>-<NNN>` | Manual check, with the date and the person who did it |

### 1.2 Areas

| Prefix | Area |
|---|---|
| `ARC` | Architecture and platform |
| `DSC` | Device discovery and pairing |
| `FMI` | File-manager integration |
| `CST` | Cast sessions and the queue |
| `MED` | Media formats, transcoding and subtitles |
| `NET` | HTTP server, network security and firewall |
| `WEB` | Web casts for sjurygg2go |
| `UI` | Notification, player window, MPRIS, dialogs |
| `SET` | Settings and preferences |
| `CLI` | Command line |
| `L10N` | Languages and accessibility |
| `PKG` | Packaging and installation |
| `TST` | Test strategy |
| `RLY` | Relay device (later release) |

## 2. Product goal

### 2.1 Scope of the first release

1. The user selects one or more video, audio or image files, or a folder, in a file manager.
2. The user opens the context menu and selects "Cast to Device", then a device.
3. The receiver plays the files. The PC serves the files over HTTP, or over the FCast connection.
4. The user controls playback from the notification, the player window, MPRIS media controls, or the TV remote.

The first release targets Gentoo with GNOME and Nautilus. The quality bar is a public release:
all translations, all packages, all file managers in this document.

sjuryggd casts web videos for sjurygg2go (section [Web casts](#9-web-casts)).

### 2.2 Non-goals for the first release

- Screen mirroring.
- Cast to AirPlay, DLNA or Miracast receivers.
- A relay device. The architecture must allow it (REQ-RLY-001).
- A GNOME Shell extension. MPRIS gives the built-in Shell media control.
- History or resume positions. sjurygg keeps no state on disk except settings.

## 3. Architecture and platform

> **REQ-ARC-001 (MUST)** — One daemon, thin front-ends.
> **Requirement:** One user daemon `sjuryggd` does discovery, cast sessions, the HTTP server and transcoding. The
> file-manager integrations, the player windows, the preferences and the CLI are clients of its D-Bus API.
> **Acceptance:** No front-end opens a connection to a receiver. Stopping `sjuryggd` stops all casts.
> **Tests:** (planned) IT-ARC-001

> **REQ-ARC-002 (MUST)** — D-Bus activation.
> **Requirement:** `sjuryggd` starts on the first D-Bus call to its well-known name on the session bus. It does not
> need a login autostart entry.
> **Acceptance:** With the daemon stopped, `sjurygg devices` starts it and returns the device list.
> **Tests:** `it_arc_002_first_call_starts_the_daemon`, `packaging/test_install.sh`

> **REQ-ARC-003 (MUST)** — Idle exit.
> **Requirement:** The daemon exits 10 minutes after the last cast ends when no client holds it open.
> **Acceptance:** After a cast ends and 10 minutes pass with no client, the daemon process does not exist.
> **Tests:** `it_arc_003_idle_exit`, `it_arc_003_own_calls_do_not_hold_the_daemon`

> **REQ-ARC-004 (MUST)** — Language and libraries.
> **Requirement:** The daemon and the CLI are written in Rust. FCast uses `fcast-sender-sdk`. FCast discovery uses
> `fcast-sender-sdk`. The daemon browses `_googlecast._tcp` with `mdns-sd` directly, in the same crate and version
> that the SDK uses. The SDK browses `_googlecast._tcp` only with its `chromecast` feature, which stays off. The
> Google Cast client is sjurygg's own async CASTV2 client with its own `CastMessage` type, `prost` and `tokio-rustls`.
> The daemon makes one `CastContext` for all FCast devices.
> **Acceptance:** `Cargo.toml` lists these crates. No Go code is in the build. No runtime is in the build other than
> the one in `fcast-sender-sdk`, which `CastContext` makes.
> **Tests:** `fcast_connects_share_one_context`, `arc_004_wire_format_of_cast_message`, (planned) CI-ARC-004
> **Rationale:** The Google Cast part of `fcast-sender-sdk` has no subtitles and keeps a stale session. It restarts
> the app in a loop, drops `LOAD_FAILED`, sends no PING and sets the volume on load. A Go client inside Rust needs a second runtime and a
> cgo toolchain, and Go has no FCast library. `rust_cast` has blocking I/O and no tracks.

> **REQ-ARC-005 (MUST)** — ffmpeg as a process.
> **Requirement:** sjurygg runs `ffmpeg` and `ffprobe` as child processes. It does not link the libav libraries.
> **Acceptance:** `ldd sjuryggd` shows no `libav*` library.
> **Tests:** `ci_arc_005_sjuryggd_links_no_libav`

> **REQ-ARC-006 (MUST)** — Supported desktops.
> **Requirement:** sjurygg works on GNOME 50 and later and on KDE Plasma 6. Cinnamon, MATE and Xfce receive the
> file-manager entries of REQ-FMI-030 and the generic player window.
> **Acceptance:** MV-ARC-006 passes on each desktop in the list.
> **Tests:** (planned) MV-ARC-006

> **REQ-ARC-007 (MUST)** — Sandbox for ffmpeg and ffprobe.
> **Requirement:** sjurygg runs each `ffmpeg` and `ffprobe` in a sandbox. The tool has no network. The tool cannot
> read the files of the user. Only the folder of a transcode is writable. Each tool has a memory limit.
> On Linux, the sandbox is `bwrap` with the system folders read-only. The tool cannot see the home folder or
> `$XDG_RUNTIME_DIR`. Each tool also has a file size limit. Fail closed: when `bwrap` is not installed or does not
> work, sjurygg does not run the tool. A file that the receiver plays as it is still plays. For each other file, the
> cast fails, and the error tells the cause and what the user must do (install `bubblewrap`, or let AppArmor permit
> `bwrap`). In Flatpak, sjurygg does not use `bwrap`.
> On Windows, the sandbox is an AppContainer with no capabilities and a job object. The tool cannot start another
> process. There is no file size limit. When the sandbox does not work, sjurygg does not run the tool: the cast of
> that file fails, and the error gives the cause.
> **Acceptance:** A crafted HEIF file of 91 bytes asks for 2 GB. Its probe fails with "Cannot allocate memory" and
> uses less than 200 MB. A tool in the sandbox cannot read a file in the home folder. Without a `bwrap` that works,
> no tool runs. A 4K HEVC file
> transcodes to 1080p H.264 with VAAPI and with `libx264`. On Windows, a tool in the sandbox cannot read a file in the
> user folder. It cannot connect to 127.0.0.1, and it cannot write outside the folder of its transcode. Without
> `sjurygg-sandbox.exe`, no tool runs.
> **Tests:** `it_arc_007_iloc_bomb_fails_in_the_memory_limit`, `it_arc_007_sandbox_hides_home_and_the_runtime_dir`,
> `ut_arc_007_no_sandbox_fails_closed`, `ut_arc_007_prlimit_outside_usr_is_bound`,
> `it_arc_007_received_descriptors_stay_out_of_the_sandbox`, `it_arc_007_input_is_read_only`,
> `it_arc_007_old_bwrap_runs_without_the_input_mount`,
> `it_arc_007_transcode_limit_stops_a_frame_queue`, `it_arc_007_4k_transcode_in_the_sandbox`, `it_med_012_gpu_encoder_or_cpu`, (VM) `t_win_00_real_path`, (VM)
> `t_win_01_start`, (VM) `t_win_02_read`, (VM) `t_win_03_write`, (VM) `t_win_04_network`, (VM) `t_win_05_daemon_pipe`,
> (VM) `t_win_06_child_process`, (VM) `t_win_07_kill`, (VM) `t_win_07_memory`, (VM) `t_win_10_fail_closed`, (VM)
> T8 and T9 (full casts in the sandbox, manual on a Windows machine)

## 4. Device discovery and pairing

> **REQ-DSC-001 (MUST)** — mDNS discovery.
> **Requirement:** The daemon browses `_googlecast._tcp` and `_fcast._tcp` on all LAN interfaces. It keeps a live
> device list with name, protocol, model, addresses and port.
> **Acceptance:** A receiver that starts on the LAN shows in `sjurygg devices` within 10 s. A receiver that stops
> leaves the list within 60 s.
> **Tests:** `a_browser_that_ends_starts_again`, (planned) IT-DSC-001

> **REQ-DSC-002 (MUST)** — Port from the SRV record.
> **Requirement:** The daemon takes the port from the mDNS SRV record. It never assumes port 8009 or 46899.
> **Acceptance:** A fake Cast group on port 32xxx is reachable.
> **Tests:** `cast_group_port`, `dsc_002_cast_port_from_srv_and_name_from_txt`
> **Rationale:** Cast groups use a port other than 8009.

> **REQ-DSC-003 (MUST)** — Address updates.
> **Requirement:** The daemon accepts address changes for a known device and prefers an IPv4 LAN address.
> **Acceptance:** A device that first reports only an IPv6 ULA address and later an IPv4 address is cast to over IPv4.
> **Tests:** `ut_dsc_003_prefers_ipv4_lan_address`, `ut_dsc_003_address_update_prefers_ipv4`,
> `ut_dsc_003_prefers_the_lan_interface_subnet`, `ut_dsc_003_link_local_last_and_ipv4_first`,
> `ut_dsc_003_another_instance_does_not_replace_a_device`, `ut_dsc_003_the_cut_keeps_the_preferred_addresses`,
> `ut_dsc_003_fakes_cannot_take_each_id_of_a_device`, `two_cast_instances_with_one_id_are_two_devices`
> **Rationale:** A Google Cast device can report an IPv6 ULA address before its IPv4 address.

> **REQ-DSC-010 (MUST)** — Manual device.
> **Requirement:** The user can add a device by IP address or host name, with an optional port and protocol. The
> daemon saves it in the settings and probes it like a discovered device.
> **Acceptance:** A device on another subnet, added by address, shows in the menu and accepts a cast.
> **Tests:** `dsc_010_parse_manual_addresses`, `dsc_010_a_number_is_not_a_host_name`,
> `ut_dsc_010_blank_characters_keep_the_added_devices`, `it_dsc_010_add_list_remove_device`

> **REQ-DSC-011 (MUST)** — FCast pairing link and QR code.
> **Requirement:** The user can add an FCast receiver from an `fcast://r/…` link or from a QR code image. sjurygg
> stores the fingerprint of an `fcast://r/…` link or a QR code, and pins it. A fingerprint that sjurygg sees only in
> mDNS is not stored. sjurygg uses it for the TLS check of that connection only. When a pinned receiver shows a new
> key, the message tells the user to add the receiver again from its link or QR code. A pairing link without `fp` adds
> an unpinned device. REQ-DSC-012 does not apply to a connection with no fingerprint,
> which can use FCast v3 without TLS. sjurygg refuses a pairing link that has no address of another computer in the
> home network. An address that the user types can be any address.
> **Acceptance:** A link from the FCast desktop receiver adds the device. A receiver with a different certificate is
> refused with a message.
> **Tests:** `ut_dsc_011_pairing_link_pins_fingerprint`, `ut_dsc_011_pairing_link_needs_a_lan_address`, `ut_dsc_011_pairing_link_refuses_this_computer`, `ut_dsc_011_twin_check_compares_addresses`, `ut_dsc_011_mdns_fingerprint_follows_the_announce`, `dsc_011_mdns_fingerprint_is_not_stored`, `dsc_011_old_learned_pin_is_not_used`, `dsc_011_new_mdns_fp_connects_with_the_new_fp`, `dsc_011_fingerprint_format`, `it_dsc_011_pinned_fingerprint_needs_remove_first`, `it_dsc_011_discovered_device_is_not_removable`, `ut_dsc_011_new_key_is_marked`, `dsc_011_new_fingerprint_warns_once_per_interval`, `it_dsc_011_connected_session_clears_the_key_mark`, `it_dsc_011_new_key_fails_with_key_changed`, `it_ui_030_failed_session_shows_the_reason`

> **REQ-DSC-012 (MUST NOT)** — No protocol downgrade after pairing.
> **Requirement:** A connection can have a fingerprint from a link or QR pin, or from the `fp` in mDNS. For such a
> connection, sjurygg must not fall back to FCast v1–v3. This rule does not apply to a connection with no fingerprint
> (REQ-DSC-011).
> **Acceptance:** A fake receiver that offers only v3 for a pinned device receives no media URL.
> **Tests:** `dsc_012_pinned_device_never_downgrades` (IT-DSC-012), `dsc_012_unpinned_device_uses_plain_fcast`, `dsc_012_v4_tls_checks_the_pin`, `dsc_011_new_mdns_fp_connects_with_the_new_fp`, `it_dsc_012_changed_pin_does_not_append`, `dsc_012_tls_session_of_a_discovered_device_takes_a_new_fp`
> **Rationale:** The FCast v4 specification warns that the plaintext version step can be downgraded.

## 5. File-manager integration

> **REQ-FMI-001 (MUST)** — Menu entry name.
> **Requirement:** The context menu entry is "Cast to Device", translated per REQ-L10N-001.
> **Acceptance:** As stated.
> **Tests:** `packaging/test_install.sh` (the Thunar names), `ci_l10n_001_pot_and_translations_are_complete`, (planned) MV-FMI-001

> **REQ-FMI-002 (MUST)** — Media files only.
> **Requirement:** The entry shows only when the selection holds at least one video, audio or image file, or a
> folder. Other files in a mixed selection are skipped, and the notification says how many.
> **Acceptance:** A selection of only `.txt` files shows no entry.
> **Tests:** `ut_fmi_002_media_filter_counts_skipped`, `ut_fmi_004_folder_expands_in_natural_order`, `ut_fmi_002_selection_skips_non_media_files`, `test_fmi_002_only_media_or_folder_shows_the_entry`

> **REQ-FMI-003 (MUST)** — Device submenu.
> **Requirement:** The entry opens a submenu with one row per device: name and protocol, and "playing" when the
> device plays a sjurygg queue. The row of a device that the user added also shows its address. These rows come first.
> When the list has both kinds of devices, a separator is between the added devices and the devices that sjurygg found.
> A file manager that cannot show a separator line shows the row "Found on this network" there. The user cannot select
> this row. Each group is sorted by name. Below the devices are "Add device by address or QR…" and, during a search,
> "Searching…".
> **Acceptance:** Matches mockup 1 (`Main.dc.html`).
> **Tests:** `test_fmi_003_device_rows`, `test_fmi_003_added_device_is_first_and_shows_its_address`, `fmi_003_label_detail_shows_the_address_of_an_added_device`, `fmi_003_added_device_is_first_and_shows_its_address`, `test_fmi_003_row_between_added_and_found_devices`, `fmi_003_separator_between_added_and_found_devices`, `test_fmi_003_no_device_says_searching`, `test_fmi_003_daemon_down_says_searching`, `test_fmi_003_slow_daemon_waits_at_most_1_s`, `fmi_020_labels_and_empty_list`, `fmi_020_sorted_and_capped`, (planned) MV-FMI-003

> **REQ-FMI-004 (MUST)** — Folder order.
> **Requirement:** A folder adds all media files in it, sorted by name in natural order (`ep2` before `ep10`). It does
> not enter subfolders.
> **Acceptance:** As stated.
> **Tests:** `ut_fmi_004_natural_order`, `ut_fmi_004_folder_expands_in_natural_order`, `it_cst_001_cast_next_stop_end_to_end`

> **REQ-FMI-010 (MUST)** — Nautilus.
> **Requirement:** A nautilus-python extension (API 4.0) gives the live device submenu. It refreshes the menu when
> the daemon signals a device change.
> **Acceptance:** A device that appears while Nautilus runs is in the next context menu, without a Nautilus restart.
> **Tests:** `test_fmi_010_devices_changed_updates_the_menu`, (planned) MV-FMI-010

> **REQ-FMI-011 (MUST)** — Nemo and Caja.
> **Requirement:** The same Python extension code supports Nemo (python-nemo) and Caja (python-caja).
> **Acceptance:** MV-FMI-011 passes in both.
> **Tests:** `test_fmi_011_nemo_uses_the_same_code`, (planned) MV-FMI-011

> **REQ-FMI-020 (MUST)** — Dolphin.
> **Requirement:** Dolphin shows the device submenu (mockup 2, `Dolphin.dc.html`) through a KF6 service menu
> `sjurygg.desktop`. When devices change, the daemon writes a temporary file, sets mode 0700, and renames it over the
> service menu. With no device, the daemon deletes the file. In Dolphin, the entry shows only when every selected item
> is a media file or a folder (a KIO limit).
> **Acceptance:** A device that appears while Dolphin runs is in the next context menu.
> **Tests:** `fmi_020_hostile_names_cannot_break_the_file`, `fmi_020_write_mode_rename_delete`, `fmi_020_tmp_symlink_is_not_followed`, `fmi_020_cut_keeps_manual_devices`, `it_fmi_020_menu_follows_the_devices`, (planned) MV-FMI-020
> **Rationale:** KIO reads all service menus again for each context menu. The exec bit (mode 0700) prevents the "untrusted program" dialog.

> **REQ-FMI-030 (MUST)** — Thunar.
> **Requirement:** A Thunar custom action "Cast to Device" opens the device picker of REQ-UI-040.
> **Acceptance:** MV-FMI-030 passes.
> **Tests:** (planned) MV-FMI-030

> **REQ-FMI-031 (MUST)** — Open With.
> **Requirement:** A `.desktop` file with `MimeType=video/*;audio/*;image/*;`, the common concrete media types (GIO
> does not match wildcards) and `%U` puts sjurygg in every "Open With" list. It opens the device picker of REQ-UI-040.
> **Acceptance:** sjurygg is in the "Open With" list of Nautilus and Dolphin for an `.mkv` file.
> **Tests:** (planned) MV-FMI-031

> **REQ-FMI-040 (MUST)** — Front-ends hold no logic.
> **Requirement:** File-manager front-ends call the D-Bus API or start a sjurygg program (`sjurygg`,
> `sjurygg-gtk`) with an argument list, never through a shell. They do not import sjurygg code and do not open
> network connections.
> **Acceptance:** The Python extension imports only `gi` modules and the standard library.
> **Tests:** `test_fmi_040_imports_only_gi_and_the_standard_library`, (planned) CI-FMI-040

## 6. Cast sessions and the queue

> **REQ-CST-001 (MUST)** — Google Cast session.
> **Requirement:** The Cast client connects with TLS to the device, starts the Default Media Receiver
> (`CC1AD845`), and sends media commands to that session. A stop from sjurygg stops the media, then stops the app,
> so the device leaves the Default Media Receiver. A stop from sjurygg is each stop that sjurygg starts.
> Examples are the user Stop, the stall stop of REQ-CST-008 and the end of the queue after the last image. A stop
> on the device does not cause a stop from sjurygg (REQ-CST-003).
> **Acceptance:** DT-CST-001 plays an H.264 MP4 on a real device. After a Stop in sjurygg, the device shows its home
> screen, not the Default Media Receiver.
> **Tests:** `normal_play`, `it_cst_001_cast_next_stop_end_to_end`, `stop_closes_the_app_after_the_media`, (planned) DT-CST-001

> **REQ-CST-002 (MUST)** — Take over a busy device.
> **Requirement:** When the device runs another app, sjurygg starts the Default Media Receiver without a question.
> **Acceptance:** As stated.
> **Tests:** `busy_device_is_taken_over`

> **REQ-CST-003 (MUST)** — Session tracking.
> **Requirement:** The client reads every `RECEIVER_STATUS`. When the session ID changes or the app stops, the client
> ends the sjurygg session. It does not restart the app by itself.
> **Acceptance:** Stopping playback with the TV remote ends the sjurygg session within 5 s. sjurygg does not restart the app.
> **Tests:** `new_session_id_ends_the_session`, `stopped_app_ends_the_session`, `stop_while_loading_stops_the_app`, `stop_while_the_next_item_loads_stops_the_app`, `stop_before_the_load_answer_stops_the_device`, `stop_with_no_app_sends_nothing`,
> `stop_on_the_device_ends_the_session`, `stop_on_the_device_after_a_load_with_the_same_id`,
> `stale_idle_with_the_same_id_does_not_end_the_new_item`, `stale_broadcast_with_request_id_0_does_not_end_the_new_item`,
> `stop_on_the_device_after_a_load_answered_with_idle`, `stop_on_the_device_ends_an_image_cast`
> **Rationale:** The FUTO SDK restarts the app in a loop and keeps a stale session.

> **REQ-CST-004 (MUST)** — Item errors reach the user.
> **Requirement:** `LOAD_FAILED`, `LOAD_CANCELLED`, `INVALID_REQUEST` and `LAUNCH_ERROR` from the device end the item
> with an error message that names the reason (mockup 5). When a Google Cast device stops an item with `IDLE` `ERROR`
> before its last 10 s, sjurygg shows "&lt;device&gt; stopped the media" with the reason. Then it plays the next item. An
> `IDLE` `ERROR` in the last 10 s, or with no known duration, is the normal end of the item.
> **Acceptance:** A fake receiver that answers `LOAD_FAILED` causes an error notification. A fake receiver that sends
> `IDLE` `ERROR` at 30 s of a 60 s item causes an error notification, and the next item plays. At 55 s, no
> notification shows.
> **Tests:** `load_failed_names_the_reason`, `other_device_errors_are_mapped`, `launch_error_is_mapped`, `late_device_error_is_an_event`, `ut_cst_004_item_error_then_next_or_stop`, `it_cst_004_load_failed_then_next_item`, `it_cst_004_error_in_the_middle_shows_and_goes_on`, `it_cst_004_error_near_the_end_is_the_normal_end`, `it_cst_004_error_in_a_vod_transcode_shows`, `it_cst_004_error_in_a_live_transcode_is_the_normal_end`, `it_cst_004_error_with_no_duration_is_the_normal_end`, `it_cst_004_error_while_loading_stays_item_failed`, `it_cst_004_error_in_a_paused_item_shows_and_goes_on`, `it_cst_004_finished_in_a_buffering_item_goes_on`, `it_cst_004_cancelled_in_a_paused_item_stops`, `it_cst_004_fcast_error_in_the_middle_shows_and_goes_on`, `it_cst_004_fcast_error_near_the_end_is_the_normal_end`, `it_cst_004_fcast_error_while_loading_stays_item_failed`, `it_cst_004_fcast_stop_after_a_failed_item`, `it_cst_004_fcast_error_in_the_last_item`, `fcast_playback_error_ends_the_item_once`, `ut_cst_004_end_in_paused_or_buffering`, `it_cst_004_stopped_item_has_its_own_notification`, `unsent_or_failed_load_does_not_wait`, `launch_status_is_quiet`

> **REQ-CST-005 (MUST)** — Heartbeat and dead peer.
> **Requirement:** The client answers PING and sends its own PING every 5 s. With no message for 15 s, it treats the
> connection as lost.
> **Acceptance:** A fake receiver that stops answering causes "Connection lost" within 20 s.
> **Tests:** `heartbeat_both_ways`, `no_pong_is_lost`, `device_that_does_not_read_is_lost`

> **REQ-CST-006 (MUST)** — Reconnect.
> **Requirement:** After a lost connection, sjurygg tries 3 times to reconnect, then stops. The count of attempts
> starts again only after a connection of 30 s or more. The queue stays in memory until the user stops it.
> **Acceptance:** Matches the "Device lost" message in mockup 5.
> **Tests:** `ut_cst_006_three_reconnect_attempts_then_failed`, `ut_cst_006_connection_lost_in_item_error`, `it_cst_006_reconnect_reloads_at_position`, `it_cst_006_next_while_reconnecting_is_held`, `it_cst_006_three_attempts_then_device_lost`, `b4_connection_lost_after_the_last_attempt_fails`, `b4_receiver_that_closes_after_each_load_is_lost`, `it_cst_006_steady_connection_starts_the_count_again`

> **REQ-CST-007 (MUST NOT)** — No volume change on load.
> **Requirement:** sjurygg must not change the device volume when it loads media. It changes the volume only on a
> user action.
> **Acceptance:** The device volume before and after a load is the same.
> **Tests:** `load_on_the_wire`
> **Rationale:** The FUTO SDK sets the TV to full volume on load (Grayjay bug 2939).

> **REQ-CST-008 (MUST)** — Stalled session.
> **Requirement:** The device can report BUFFERING while the position does not change and the sjurygg HTTP server sends no data for that item. After 10 min of this, sjurygg stops the device app and ends the session, as for a stop from sjurygg. A paused item does not count as stalled.
> **Acceptance:** A fake receiver that reports BUFFERING and reads nothing ends the session after the limit. A receiver that reads data again within the limit plays on.
> **Tests:** `ut_cst_008_stall_check`, `it_cst_008_buffering_without_data_stops_the_session`, `it_cst_008_data_or_pause_keeps_the_session`, `it_cst_008_reconnect_ends_the_stall_count`

> **REQ-CST-010 (MUST)** — FCast session.
> **Requirement:** sjurygg supports FCast protocol v2, v3 and v4. It uses v4 when the receiver offers it.
> **Acceptance:** IT-CST-010 plays a file on the FCast desktop receiver with v4 and with v3.
> **Tests:** `it_cst_010_fcast_receiver_plays_queue` (FCast Receiver Desktop, v4 only, `#[ignore]`), (planned) IT-CST-010 with v3

> **REQ-CST-011 (SHOULD)** — FCast companion transfer.
> **Requirement:** For an FCast v4 receiver, sjurygg serves the file over the FCast connection (FCompanion). It then
> needs no HTTP port.
> **Acceptance:** A cast to the FCast desktop receiver works with the HTTP port blocked.
> **Tests:** (planned) IT-CST-011
> **Rationale:** FCompanion works with FCast Receiver Desktop 3.0.4 with no HTTP port. After a seek, the receiver reads
> the file again from the start, so a seek in a large file can be slow.

> **REQ-CST-020 (MUST)** — Queue.
> **Requirement:** A selection of several files makes a queue in selection order. The device plays the items one after
> the other. The user can go to the next or the previous item.
> **Acceptance:** A queue of 3 short clips plays all 3 without a user action.
> **Tests:** `ut_cst_020_selection_order_next_previous`, `ut_cst_020_empty_queue`, `ut_cst_020_queue_plays_through`, `it_cst_020_queue_plays_through`, `it_cst_001_cast_next_stop_end_to_end`

> **REQ-CST-021 (MUST)** — Device already playing.
> **Requirement:** When the user casts to a device that plays a sjurygg queue, a dialog asks "Add to the queue" or
> "Replace and play now". The dialog has the box "Remember my choice" (mockup 3). The setting of REQ-SET-002 skips the dialog.
> **Acceptance:** Matches mockup 3.
> **Tests:** `ut_cst_021_append_keeps_current`, `ut_cst_021_replace_starts_at_first_new_item`, `ut_cst_021_jump_reloads_current`, `it_cst_021_cast_session_and_ask`, `it_cst_021_cast_right_after_stop_starts_a_new_session`, `it_cst_001_cast_next_stop_end_to_end`, `ut_cst_021_dialog_text`, `ut_cst_021_cli_opens_dialog`, `ui_040_command_line`, `test_cst_021_ask_user_starts_the_dialog`, `test_cst_021_no_dialog_program_appends`, `ut_cst_021_ask_queue_arguments`, `ut_cst_021_file_uris`, `it_cst_021_qt_queue_dialog`, (planned) MV-CST-021

> **REQ-CST-022 (MUST)** — Images in the queue.
> **Requirement:** With the setting "Manually" of REQ-SET-003, an image stays on the screen until the user selects
> Next. With "After N seconds", an image stays on the screen for N seconds. Then the next item shows. For two or more
> images in sequence, REQ-CST-023 applies.
> **Acceptance:** With N = 8 and an image before a video, the video starts 8 s ± 1 s after the image shows.
> **Tests:** `it_cst_022_image_shows_for_n_seconds`, `it_cst_022_manual_image_waits_for_next`,
> `it_cst_022_last_image_stops_the_device`, `ut_cst_022_image_end`,
> `it_cst_022_time_starts_when_the_device_has_the_picture`, `it_cst_022_next_image_is_ready_before_its_turn`,
> `it_cst_022_changed_next_image_is_prepared`, `it_cst_022_failed_picture_is_logged`,
> `it_cst_022_error_of_the_item_before_is_ignored`,
> `it_cst_022_images_on_a_google_tv`, `it_cst_022_image_load_answered_with_idle`

> **REQ-CST-023 (MUST)** — Slideshow.
> **Requirement:** With "After N seconds" (REQ-SET-003), sjurygg sends two or more images in sequence in the queue as
> one video stream. The device does not load between two images of the stream, and the screen does not go black
> between them. Each image shows for N seconds. The last second of this time shows the transition of REQ-SET-004 to
> the next image. When N is 1, there is no transition. An image fills the screen as much as its shape permits, and the
> remaining area is black. The player shows the title of the image that is on the screen. Next and Previous go to the
> adjacent image in the stream, and the new image shows in 5 seconds or less. An image that sjurygg cannot read does
> not stop the stream: the image before it stays on the screen, and sjurygg shows the item error.
> **Acceptance:** With N = 8 and a queue of 3 images, the device receives one load. Image 2 shows 8 s ± 1 s after
> image 1 shows, and image 3 shows 8 s ± 1 s after image 2. No black frame shows between them. The device stops 24 s ±
> 2 s after image 1 shows.
> **Tests:** `it_cst_023_one_load`, `it_cst_023_next_and_previous`, `it_cst_023_failed_picture_shows_the_error`,
> `it_cst_023_reconnect`, `it_cst_023_no_stream_without_ffmpeg`, `it_cst_023_frames`, `it_cst_023_failed_pictures`,
> `it_cst_023_late_error_corrects_the_item`, `it_cst_023_failed_stream_is_not_tried_again`,
> `it_cst_023_first_pictures_hang`, `it_cst_023_search_back_has_a_limit`, `ut_cst_023_show_limits`,
> `it_cst_023_restart_at_a_segment`, `ut_cst_023_item_from_the_position`, `ut_cst_023_schedule`,
> `ut_cst_023_hung_search_gives_up_for_all_files`,
> `it_cst_023_fcast_receiver_shows_images` (FCast Receiver Desktop, v4, `#[ignore]`)

> **REQ-CST-030 (MUST)** — Keep the PC awake.
> **Requirement:** While an item plays, sjurygg inhibits system suspend through logind. In Flatpak, or when logind is
> not available, it uses the Inhibit portal. It releases the inhibit when the queue stops or after 10 minutes in
> pause.
> **Acceptance:** `systemd-inhibit --list` shows an inhibit for sjurygg during playback only.
> **Tests:** `ut_cst_030_inhibit_held_while_playing_released_after_pause_timer`, `it_cst_030_portal_inhibit_follows_the_sessions` (IT-CST-030), `it_cst_030_logind_first_outside_flatpak`, `it_cst_030_portal_when_logind_refuses`, `it_cst_030_portal_when_logind_is_missing`, `it_cst_030_refused_portal_response_leaves_logind`, `it_cst_030_late_portal_answer_is_closed`, `it_cst_030_logind_when_the_portal_hangs`, `it_cst_030_foreign_response_is_ignored`, `it_cst_030_response_on_another_path_is_ignored`, `it_cst_030_response_before_the_reply_counts`, `it_cst_030_handle_without_response_is_closed`, `it_cst_030_handle_after_the_late_ceiling`, `it_cst_030_portal_when_logind_hangs`, `it_cst_030_no_new_request_when_a_session_stops`, `it_cst_030_retry_after_a_failure`, `it_cst_030_portal_is_activated`

## 7. Media formats, transcoding and subtitles

> **REQ-MED-001 (MUST)** — Probe before cast.
> **Requirement:** sjurygg reads container, codecs, resolution, bit depth and subtitle tracks with `ffprobe` before
> each item.
> **Acceptance:** As stated.
> **Tests:** `ut_med_001_mp4_h264_aac`, `ut_med_001_mkv_hevc_10bit_subtitles`, `ut_med_001_webm_cover_art_and_garbage`, `ut_med_001_probe_reads_the_open_file`, `b5_probe_refuses_a_dash_manifest`, `it_med_001_video_over_100_megapixels`

> **REQ-MED-002 (MUST)** — Device capability table.
> **Requirement:** sjurygg decides "direct play" or "transcode" from a capability table per device model. For FCast v4
> it uses the capabilities the receiver sends.
> **Acceptance:** HEVC 10-bit goes direct to "Chromecast with Google TV" and is transcoded for "Chromecast 3rd gen".
> **Tests:** `ut_med_002_hevc_10bit_direct_on_google_tv_transcoded_on_gen3`, `ut_med_002_h264_limits_per_model`, `ut_med_002_container_and_audio`, `ut_med_002_container_codec_pairs`, `ut_med_002_undocumented_audio_is_not_direct`, `ut_med_002_fcast_runtime_capabilities`
> **Rationale:** Codec lists per model are from developers.google.com/cast/docs/media.

> **REQ-MED-010 (MUST)** — Transcode with ffmpeg.
> **Requirement:** A file that the device cannot play is transcoded to H.264 and AAC by `ffmpeg`.
> **Acceptance:** An HEVC 10-bit MKV plays on a Chromecast 3rd gen profile.
> **Tests:** `ut_med_010_output_in_the_h264_limits_of_the_device`, `ut_med_010_ffmpeg_arguments`, `b5_only_known_demuxers`, `it_med_010_hevc_10bit_mkv_to_h264_hls`, `it_med_010_avi_transcodes`, `it_med_010_ffmpeg_that_dies_ends_the_item`, `it_med_010_hung_ffmpeg_is_stopped`, `it_med_010_working_ffmpeg_is_not_stopped`, `it_med_010_no_progress_is_stopped_while_events_arrive`, `it_med_010_exit_0_after_enomem_fails`, `it_med_010_hevc_10bit_mkv_plays_as_hls`, `it_med_010_fcast_receiver_plays_a_transcode` (FCast Receiver Desktop, `#[ignore]`)

> **REQ-MED-011 (MUST)** — Seekable transcode.
> **Requirement:** Transcoded output is HLS with segments in a private temporary folder. The user can seek in it.
> sjurygg deletes the folder when the item ends.
> **Acceptance:** A seek to 01:00:00 in a transcoded file plays from that point within 10 s.
> **Tests:** `ut_med_011_hls_folder_serves_only_playlist_and_segments`, `it_med_011_copied_audio_starts_with_the_video`, `ut_med_011_copied_audio_drops_what_is_before_the_start`, `it_med_011_seek_to_one_hour_in_a_transcode`, `it_med_011_seek_past_the_end_keeps_the_item`, `it_med_011_long_pause_in_a_live_transcode_loads_again`, `it_med_011_long_pause_resumes_on_the_device`, `b5_frame_gaps_keep_the_folder_small`, `ut_med_011_remove_stale_folders`, `b5_segment_link_tells_nothing_about_its_target`, `b5_playlist_link_does_not_start_the_item`, `b5_locked_folders_are_removed`, `b5_transcode_folder_has_a_size_limit`

> **REQ-MED-012 (MUST)** — GPU encoding.
> **Requirement:** sjurygg uses VAAPI or NVENC when it is available and works, and falls back to the CPU encoder.
> **Acceptance:** On an AMD GPU with VAAPI, `ffmpeg` runs with `h264_vaapi`. Without VAAPI, it runs with `libx264`.
> **Tests:** `it_med_012_gpu_encoder_or_cpu`, `ut_med_012_one_encoder_test_per_gpu_setting`, `ut_med_012_no_pick_kept_without_ffmpeg`, `ut_med_012_new_pick_after_ffmpeg_changes`

> **REQ-MED-013 (MUST)** — Quality limit per device.
> **Requirement:** The user can set a maximum resolution and bit rate per device. A file above the limit is transcoded.
> **Acceptance:** A 4K file to a device with a 1080p limit arrives as 1080p.
> **Tests:** `ut_med_013_device_limit_forces_transcode`, `ut_med_013_limit_scales_the_output`, `it_med_013_limit_scales_the_transcode`, `ut_med_013_set_limit_range_and_file`, `ut_med_013_session_gets_the_device_limit`, `it_med_013_set_and_get_device_limits`

> **REQ-MED-014 (MUST)** — Missing ffmpeg.
> **Requirement:** Without `ffmpeg`, sjurygg plays files that need no transcode. Without `ffprobe`, sjurygg selects
> these files by the file name extension (MP4, M4V, WebM, MP3) and does not probe them (exception to REQ-MED-001). For
> other files it shows "cannot play" with how to install `ffmpeg` (mockup 5).
> **Acceptance:** As stated.
> **Tests:** `it_med_014_without_ffmpeg`, `status_has_titles_and_snake_case_state`

> **REQ-MED-020 (MUST)** — Subtitles off by default.
> **Requirement:** Each item starts with subtitles off. The player window lists side-car files (`<name>*.srt`,
> `.vtt`, `.ass`) and embedded text tracks, and the user can select one.
> **Acceptance:** Matches mockups 6 and 7.
> **Tests:** `ut_med_020_list_tracks`, `it_med_021_text_track_on_cast`, `status_has_titles_and_snake_case_state`,
> `it_med_020_replace_starts_with_subtitles_off`

> **REQ-MED-021 (MUST)** — Subtitles on Google Cast.
> **Requirement:** For Google Cast, sjurygg converts the selected subtitle to WebVTT and sends it as a text track.
> **Acceptance:** DT-MED-021 shows the subtitle on a real device.
> **Tests:** `load_on_the_wire`, `it_med_021_text_track_on_cast`, `it_med_021_embedded_track_to_webvtt`,
> `it_med_021_side_car_rules`, `it_med_021_fcast_receiver_text_track`, `ut_med_021_language_tags`,
> `it_med_021_selections_keep_the_pause`, `it_med_021_selection_follows_the_file`,
> `it_med_021_stop_during_the_conversion_revokes`, `it_med_021_ass_side_car`,
> `it_med_021_only_timing_lines_stay`, `b5_only_timing_lines_stay`, (planned) DT-MED-021
> **Rationale:** The FUTO SDK has no track support for Google Cast.

> **REQ-MED-022 (MUST)** — Picture subtitles.
> **Requirement:** For PGS and VobSub tracks, the user can burn the subtitle into the video. This forces a transcode.
> **Acceptance:** As stated.
> **Tests:** `ut_med_022_burn_in_picture_subtitles`, `ut_med_022_burn_in_arguments`,
> `set_burn_in_applies_to_the_next_item`, `it_med_022_burn_in_a_pgs_stream`

> **REQ-MED-030 (MUST)** — Images.
> **Requirement:** sjurygg sends JPEG, PNG and WebP as they are when they fit the screen of the device. It converts a
> larger one to a JPEG that fits the screen, and a transparent area becomes black. It sends a GIF or an animated WebP as
> it is. It converts HEIC, AVIF and TIFF to JPEG. It applies the EXIF orientation.
> **Acceptance:** A portrait HEIC photo shows upright on the device.
> **Tests:** `ut_med_030_images`, `ut_med_030_sniff`, `ut_med_030_parse_probe`, `b5_image_demuxers_are_known`,
> `b5_image_demuxer_whitelist`, `it_med_030_images`, `it_med_030_large_images_fit_the_screen`,
> `it_cst_023_fcast_receiver_shows_images`

## 8. HTTP server, network security and firewall

> **REQ-NET-001 (MUST)** — HTTP server for the receiver.
> **Requirement:** The daemon serves files over HTTP with Range requests and `Access-Control-Allow-Origin: *`. It
> listens only while a queue exists.
> **Acceptance:** `curl -r 0-99` returns 100 bytes and status 206. With no queue, the port is closed.
> **Tests:** `ut_net_001_range_request_and_cors`, `ut_net_001_port_closed_without_a_queue`

> **REQ-NET-002 (MUST)** — Only the target device.
> **Requirement:** The server answers only requests from the addresses of the devices that have a queue. It closes a
> connection from any other address before it reads the request.
> **Acceptance:** A connection from another LAN host is closed, and the host receives no byte.
> **Tests:** `ut_net_002_token_of_another_session_gets_404`, `ut_net_002_slow_headers_are_cut`, `ut_net_002_other_address_closed_before_any_byte`

> **REQ-NET-003 (MUST)** — Secret URL per file.
> **Requirement:** Each queue item has a URL with a random token of at least 128 bits. The URL does not contain the
> file path or name. The server serves only queue items.
> **Acceptance:** A request with a wrong token or a path receives 404.
> **Tests:** `ut_net_003_token_url_without_path`, `b2_response_in_progress_ends_with_its_session`, `b2_response_in_progress_ends_after_a_revoke`

> **REQ-NET-004 (MUST)** — LAN interface.
> **Requirement:** The server binds to the LAN address in the same subnet as the device. It never advertises a VPN,
> container or loopback address.
> **Acceptance:** With a Docker bridge and a VPN up, the URL sent to the device has the LAN address.
> **Tests:** `ut_net_004_local_address_routes_to_device`

> **REQ-NET-005 (MUST)** — Fixed port.
> **Requirement:** The server uses one port, 47800 by default, set in the preferences.
> **Acceptance:** As stated.
> **Tests:** `ut_net_005_default_port`, `ut_net_005_fixed_port`, `ut_net_005_port_held_by_another_listener_fails`, `ut_net_005_port_free_again_soon_opens`, `ut_net_005_sessions_that_open_together_share_the_port`

> **REQ-NET-010 (MUST)** — Open the firewall.
> **Requirement:** When firewalld runs and the port is closed, sjurygg offers "Open port…". It opens the port through
> firewalld's D-Bus API, which asks for the password through polkit. The Flatpak build has no "Open port…" and
> shows the commands of REQ-NET-011 instead.
> **Acceptance:** After "Open port…" and the password, `firewall-cmd --list-ports` shows `47800/tcp`.
> **Tests:** `it_net_010_firewalld_offer_and_open`, `it_net_010_fetch_blocked_gets_the_zone`, `it_net_010_session_opens_its_zone`, `ut_net_010_dialog_and_result`

> **REQ-NET-011 (MUST)** — Detect a blocked fetch.
> **Requirement:** When the device does not fetch the URL within 10 s after the load, sjurygg shows the firewall message
> (mockup 5). The message shows the port and the commands for firewalld, ufw and nftables.
> **Acceptance:** With the port blocked, the message shows within 15 s.
> **Tests:** `ut_net_011_firewall_text_and_commands`, `it_net_011_no_fetch_is_a_blocked_port`, `it_net_011_timer_ends_with_reconnect_stop_and_next`, `it_net_011_load_failed_or_no_answer_without_fetch`

## 9. Web casts

The browser extension sjurygg2go asks `sjuryggd` to cast web videos. The caller
is the native host of sjurygg2go, on the D-Bus interface of the daemon. A web cast uses the queue, the receivers and
the controls of section [Cast sessions and the queue](#6-cast-sessions-and-the-queue).

### 9.1 Web URL and session data

> **REQ-WEB-001 (MUST)** — Cast a web video by its URL.
> **Requirement:** `sjuryggd` accepts an `http` or `https` URL of a direct media file or of an HLS playlist. The call
> also gives a title, a start position, the URL of the page, and the headers of REQ-WEB-030. `sjuryggd` refuses
> any other URL scheme.
> **Acceptance:** A public MP4 URL and a public HLS URL play on the fake receiver, from the start position. A `file:`
> URL and an `ftp:` URL are refused with an error.
> **Tests:** `ut_web_001_url`, `ut_web_001_call`, `it_web_001_cast_url`, `it_web_010_web_item_plays_through_the_relay`,
> `it_web_001_hls_plays_from_the_start`, `it_web_001_file_that_is_a_playlist_fails`

> **REQ-WEB-002 (MUST)** — Session events for the caller.
> **Requirement:** `sjuryggd` tells its clients the state, the position, the duration and the text tracks of each
> web session. At the end of a session it tells the reason and the last position.
> **Acceptance:** A client sees a position change within 2 s of the receiver. A session that ends gives the reason and
> the last position.
> **Tests:** `it_web_001_cast_url` (the `Ended` signal), `it_web_010_web_item_plays_through_the_relay` (`finished`),
> `it_web_002_position_and_end`

### 9.2 Download proxy and address check

> **REQ-WEB-010 (MUST)** — The daemon downloads the video.
> **Requirement:** For a web URL, `sjuryggd` downloads the video itself and serves it to the receiver on the
> token URL of REQ-NET-003. `ffmpeg` never has network access. `ffmpeg` reads from the daemon only.
> **Acceptance:** A test server that refuses a request without a cookie: the cast plays on the fake receiver.
> The sandbox of `ffmpeg` has no network. The process list shows no `ffmpeg` with an `http` input.
> **Tests:** `it_web_010_web_item_plays_through_the_relay`, `ut_web_010_playlists_are_rewritten`,
> `ut_web_010_file_passes_with_range`, `ut_web_011_relay_refuses_loopback`, `names_are_strict`, `name_bytes_are_limited`,
> `it_web_001_hls_plays_from_the_start`, `it_web_001_file_that_is_a_playlist_fails`, `playlists_are_found_in_any_form`,
> `uri_attributes_are_all_rewritten`, `a_playlist_use_has_its_own_name`, `wide_playlists_are_playlists`,
> `a_tag_before_the_variant_line_changes_nothing`,
> `media_that_starts_like_a_byte_order_mark_passes`, `a_long_blank_start_is_a_playlist`
> **Rationale:** `ffmpeg` sends a cookie to another server after a redirect. It does not
> check TLS certificates by default. It shows its `-headers` option in `/proc/<pid>/cmdline`.

> **REQ-WEB-011 (MUST)** — Address check on every request.
> **Requirement:** Before each request, and before each redirect, `sjuryggd` resolves the host name and checks the
> address that it will connect to. It refuses a loopback, link-local, private, unspecified or multicast address, for
> IPv4, IPv6 and IPv4-mapped IPv6, except as REQ-WEB-020 allows. It connects to the address that it checked, so a
> second DNS answer has no effect. It refuses a redirect after 5 hops, and a redirect to a scheme other than
> `http` or `https`. It refuses the ports of the "bad ports" list of the Fetch standard.
> **Acceptance:** A test server redirects to `127.0.0.1`, to `169.254.169.254`, to `192.168.0.1`, and to a name
> that resolves first to a public address and then to `127.0.0.1`. Each cast fails. The target receives no request.
> **Tests:** `ut_web_011_classify`, `ut_web_011_redirects_and_addresses`, `it_web_011_redirects_and_rebinding_fail`,
> `next_address_after_a_failed_connect`

> **REQ-WEB-012 (MUST)** — TLS certificates are checked.
> **Requirement:** For an `https` URL, `sjuryggd` checks the certificate chain and the host name against the system
> root store. No setting and no option switches the check off.
> **Acceptance:** A test server with a self-signed certificate, and one with a wrong host name: both casts fail with
> a certificate error.
> **Tests:** `ut_web_012_tls_is_checked`, `system_roots_load`, `it_web_012_certificates_are_checked`,
> `ut_web_012_https_never_goes_to_http`, `https_playlist_has_no_http_names`

> **REQ-WEB-020 (MUST)** — Home network only from a home-network page.
> **Requirement:** `sjuryggd` allows a private address (REQ-WEB-011) only when the host of the page URL is a private
> address too. When a redirect or a playlist gives the URL, the server that sent that redirect or playlist must also
> have a private address. A loopback and a link-local address stay refused. `sjuryggd` also refuses an address of an
> interface of this PC. An address in the subnet of an interface of this PC is private, also a global IPv6 or public
> IPv4 address. A global IPv6 address in the same /56 as a global IPv6 address of this PC is private too. When the
> page is on a public host, a private address is refused, also after a redirect.
> **Acceptance:** A page and a video on private addresses: the cast plays. A page on a public host with a video on a
> private address: the cast fails. A public video that redirects to a private address: the cast fails. A page on a
> private address with a public video that redirects to a private address: the cast fails.
> **Tests:** `ut_web_020_private_needs_private_page`, `ut_web_020_classify_local_subnets`, `it_web_020_home_network_only_from_a_home_page`,
> `ut_web_020_classify_embedded_ipv4_on_an_interface`, `ut_web_020_no_interface_list_refuses`,
> `ut_web_020_a_public_playlist_gives_no_private_name`
> **Rationale:** A hostile page could otherwise make the PC or the TV send a request to the router.

### 9.3 Cookies

> **REQ-WEB-030 (MUST)** — Cookies stay with the video server.
> **Requirement:** The caller gives the `Cookie`, `Referer`, `Origin` and `User-Agent` headers of the cast video.
> `sjuryggd` keeps them in memory, for that cast only. It sends them only to the server of the video (same scheme,
> host and port), and not after a redirect to another origin. It never sends them to the receiver. It never writes
> them to a file, to a log, to a command line or to the environment of another process. It deletes them when the
> cast ends.
> **Acceptance:** A test server records the headers. A request to the video server has the cookie. A request after a
> redirect to another port or host has no cookie. A request of the receiver has no cookie. A search finds no cookie value in
> the logs, the settings file, the state directory or `/proc/<pid>/cmdline`.
> **Tests:** `ut_web_030_headers_only_to_the_origin`, `it_web_030_cookies_stay_with_the_video_server`,
> `it_web_001_cast_url` (the settings folder)
> **Rationale:** Known limit: some sites need the cookie on a second server. The video host can differ from
> the page host. That video does not play. The error message says that the server refused the request.

### 9.4 Tab stream

> **REQ-WEB-040 (MUST)** — Live stream of a browser tab.
> **Requirement:** `sjuryggd` accepts a live media stream from the native host of sjurygg2go: WebM with VP8 and Opus,
> or MP4 with H.264 and Opus. It casts the stream as live HLS. The stream comes only from the native host connection
> and goes to `ffmpeg` through a pipe.
> **Acceptance:** A capture of a local test video plays on the fake receiver with less than 10 s of delay. When the
> native host closes the stream, the session ends with a reason.
> **Tests:** (planned) IT-WEB-040

### 9.5 YouTube

> **REQ-WEB-050 (SHOULD)** — YouTube on Google Cast.
> **Requirement:** For a YouTube video and a Google Cast device, `sjuryggd` starts the YouTube app of the device. It
> gives the app the video ID and the start position. For this, it sends the video ID and an ID of the device to
> `youtube.com` through an interface that Google does not document. It uses no Google account. When the interface
> fails, the cast fails with an error that says that YouTube casts can stop working without notice.
> **Acceptance:** DT-WEB-050 on a real Google Cast device, with approval (REQ-TST-030). A fake `youtube.com`
> that refuses the request gives the error.
> **Tests:** DT-WEB-050, `ut_web_050_arguments`, `ut_web_050_lounge_requests`, `it_web_050_youtube_item`,
> `it_web_050_failed_youtube_launch_then_a_file`, `it_web_050_cast_youtube`
> **Rationale:** The interface is undocumented and can change without notice. The requirement is SHOULD for this reason.

### 9.6 The queue question

> **REQ-WEB-060 (MUST)** — The caller starts the dialog.
> **Requirement:** When a web cast goes to a device that plays a queue, `sjuryggd` shows no dialog. The caller starts
> the sjurygg dialog (REQ-CST-021). "Remember my choice" is the one setting of REQ-SET-002, for all callers.
> **Acceptance:** A web cast to a playing device, with the setting "ask", gives the reply that asks the caller. The
> daemon starts no window. A stored choice applies to a web cast.
> **Tests:** `ut_web_060_print_choice_arguments`, `ut_web_060_stored_choice`, `it_web_060_qt_print_choice_contract`, MV-WEB-060 with `tests/a11y/print-choice.sh` (the
> dialog of the caller), `it_web_060_cast_url_ask_on_a_busy_device`

### 9.7 Later release

> **REQ-WEB-080 (MAY)** — DASH with cookies, and web videos that need a conversion.
> **Requirement:** A later release lets `sjuryggd` cast a DASH manifest that needs cookies, and a web video that
> needs a conversion. Until then, `sjuryggd` refuses them with an error that names the reason.
> **Acceptance:** Until the later release, such a cast fails with an error. No `ffmpeg` process has a network input.
> **Tests:** (planned) IT-WEB-080

> **REQ-WEB-090 (MAY)** — YouTube on FCast.
> **Requirement:** A later release lets `sjuryggd` cast a YouTube video to an FCast device. It fetches the stream
> URLs with `yt-dlp` and casts them. `yt-dlp` must be recent and runs with network access, in its own sandbox. Without
> `yt-dlp`, the cast fails with an error that tells the user how to install it.
> **Acceptance:** Until the later release, a YouTube cast to an FCast device fails with an error.
> **Tests:** (planned) IT-WEB-090

## 10. Notification, player window, MPRIS and dialogs

> **REQ-UI-001 (MUST)** — Notification.
> **Requirement:** During a cast, a notification shows device, title, position in the queue and the buttons Pause,
> Next and Stop. A click on the notification opens the player window (mockup 4).
> **Acceptance:** Matches mockup 4 on GNOME and KDE.
> **Tests:** `ut_ui_001_hostile_text_is_cleaned`, `it_ui_001_portal_notification_follows_the_session`, `it_ui_001_hostile_title_is_cleaned`, `it_ui_001_fdo_when_the_registry_refuses`, `it_ui_001_recast_keeps_two_notifications_apart`, `it_ui_001_server_error_tries_again`, `it_ui_001_click_opens_the_player`, (planned) MV-UI-001

> **REQ-UI-002 (MUST)** — Window mode setting.
> **Requirement:** By default only the notification shows. With the setting "Open player window when casting", the
> window also opens.
> **Acceptance:** As stated.
> **Tests:** `it_ui_002_setting_opens_the_player_at_the_start`, `it_ui_001_click_opens_the_player` (the default), (planned) MV-UI-002

> **REQ-UI-010 (MUST)** — Player window, GNOME.
> **Requirement:** A GTK4 and libadwaita window shows the controls of mockup 6: device picker, title, transcode
> state and position bar. It also shows previous, pause, next, stop, volume, subtitle picker and the queue.
> **Acceptance:** Matches mockup 6.
> **Tests:** `ut_ui_010_controls_follow_the_state`, `ut_ui_010_time_format`, `ut_ui_010_queue_model`, `ut_ui_010_tick`, `ut_ui_010_status_of`, `ut_ui_030_error_text`, (planned) MV-UI-010

> **REQ-UI-011 (MUST)** — Player window, KDE.
> **Requirement:** A Qt 6 and Kirigami window gives the same controls in Breeze style (mockup 7).
> **Acceptance:** Matches mockup 7.
> **Tests:** `it_ui_011_window_shows_the_session`, (planned) MV-UI-011

> **REQ-UI-012 (MUST)** — Choice of window.
> **Requirement:** sjurygg opens the Qt window on KDE Plasma and the GTK window on all other desktops. If `sjurygg-qt` is not installed, sjurygg uses the GTK window.
> **Acceptance:** As stated.
> **Tests:** `ut_ui_012_ui_program`, `ut_ui_012_player_by_desktop`, `prefs_starts_the_window_of_the_desktop`, `test_ui_012_ask_program_of_the_desktop`

> **REQ-UI-020 (MUST)** — MPRIS.
> **Requirement:** During a cast, the daemon exports an MPRIS player per device, with the bus name
> `org.mpris.MediaPlayer2.<app-id>.<device>`. It supports play, pause, next,
> previous, stop, seek, volume and metadata.
> **Acceptance:** The GNOME Shell media control and `playerctl` control the cast.
> **Tests:** `ui_020_bus_name`, `it_ui_020_playerctl_controls_the_session` (IT-UI-020), `it_cst_001_cast_next_stop_end_to_end`, `it_ui_020_new_player_takes_the_name`, `it_cst_021_cast_right_after_stop_starts_a_new_session`

> **REQ-UI-030 (MUST)** — Error messages.
> **Requirement:** Each error message says what happened, the probable cause, and one action (mockup 5).
> **Acceptance:** Each message in mockup 5 has these three parts.
> **Tests:** `it_ui_030_failed_session_shows_the_reason`, (planned) MV-UI-030

> **REQ-UI-040 (MUST)** — Device picker.
> **Requirement:** For entries without a submenu (Thunar, Open With, CLI without `--device`), a small dialog lists the
> devices and "Add device by address or QR…". The added devices and the devices that sjurygg found are in two groups.
> **Acceptance:** As stated.
> **Tests:** `ui_040_rows_are_sorted_and_labelled`, `ui_040_added_device_is_first_and_shows_its_address`, `ui_040_no_devices_no_rows`, `ui_040_command_line`, `ui_040_explain`, `ui_040_files_text`, `ui_040_cast_target_rule`, (planned) MV-UI-040

## 11. Settings and preferences

> **REQ-SET-001 (MUST)** — Preferences window.
> **Requirement:** A preferences window has the groups Playback, Conversion, Devices and Network (mockup 8, part B). On
> GNOME it uses libadwaita, on KDE Kirigami.
> **Acceptance:** Matches mockup 8.
> **Tests:** `ut_set_001_values_from_get_settings`, `ut_set_001_widget_values_to_set_setting`, `ut_set_001_device_limits`, `ut_set_001_refused_text_has_the_range`, `it_set_001_qt_preferences`, `it_set_001_self_check_needs_the_fake_devices`, (planned) MV-SET-001, with the AT-SPI tool `tests/a11y/run.sh`

> **REQ-SET-002 (MUST)** — Device already playing.
> **Requirement:** A setting with the values Ask, Add to queue and Replace. The default is Ask.
> **Acceptance:** As stated.
> **Tests:** `ut_set_002_already_playing_default_ask`

> **REQ-SET-003 (MUST)** — Image time.
> **Requirement:** A setting with the values Manually and After N seconds. N is 1 to 3600. The default is After 8
> seconds. A new value applies to the next cast.
> **Acceptance:** As stated.
> **Tests:** `ut_set_003_image_advance_default_8_seconds`, `set_key_range_checks`

> **REQ-SET-004 (MUST)** — Image transition.
> **Requirement:** A setting selects the transition between two images of a slideshow (REQ-CST-023). The values are
> None, Fade, Fade through black, Slide and Wipe. The default is Fade. A transition takes 1 second. With None, the
> next image replaces the image at once. The setting has no effect with "Manually" of REQ-SET-003. A new value
> applies to the next cast.
> **Acceptance:** With Fade, a frame from the middle of the transition contains the two images. With None, each frame
> contains only one image. The preferences window shows the five values. After a new install, it shows Fade.
> **Tests:** `ut_set_004_image_transition_default_fade`, `ut_set_004_image_transition_key`, `ut_set_004_session_gets_the_transition`, `ut_set_004_transition_choices`, `it_set_001_qt_preferences`,
> `ut_set_004_show_arguments`, `it_set_004_transitions`

> **REQ-SET-010 (MUST)** — GNOME Settings, Apps.
> **Requirement:** sjurygg shows in GNOME Settings › Apps with its permissions. The "Open" button there opens the
> preferences window.
> **Acceptance:** Matches mockup 8, part A.
> **Tests:** (planned) MV-SET-010
> **Rationale:** GNOME Settings compiles its panels in and has no plugin interface. An app cannot add its own settings
> there.

> **REQ-SET-020 (MUST)** — Storage.
> **Requirement:** sjurygg stores settings and manual devices, with their FCast pins, in one file under
> `$XDG_CONFIG_HOME/sjurygg/`. It stores no other state.
> **Acceptance:** After a cast, no file outside that folder and the temporary folder of REQ-MED-011 changed.
> **Tests:** `ut_set_020_defaults_from_empty_file`, `ut_set_020_toml_round_trip`, `ut_set_020_unknown_keys_tolerated`, `ut_set_020_store_writes_and_reads_back`, `ut_set_020_manual_device_name_is_optional`, `dsc_011_mdns_fingerprint_is_not_stored`

## 12. Command line

> **REQ-CLI-001 (MUST)** — Commands.
> **Requirement:** The `sjurygg` command has the sub-commands `devices`, `cast <files…> [--device <name>]
> [--append|--replace] [--wait]`, `pause`, `resume`, `next`, `previous`, `stop`, `seek <time>`, `volume <0-100>`,
> `status`, `add-device <address|fcast-link>`, `remove-device <id>` and `prefs`. With `--wait`, `cast` shows each error
> of the session on standard error, with the texts of the player window, and returns when the session ends.
> **Acceptance:** Each sub-command works against the daemon and returns exit code 0 on success. `cast --wait` returns 1
> when the session had an error.
> **Tests:** `cli_001_all_subcommands_parse`, `it_cli_001_against_fake_daemon`, `it_cli_001_cast_wait`,
> `it_cli_001_last_error_comes_before_the_end`

> **REQ-CLI-002 (MUST)** — Machine output.
> **Requirement:** `devices` and `status` accept `--json`.
> **Acceptance:** The output parses as JSON.
> **Tests:** `cli_002_devices_json_parses`

## 13. Languages and accessibility

> **REQ-L10N-001 (MUST)** — Languages.
> **Requirement:** All user text is in English, German and Traditional Chinese (zh-TW), through gettext.
> **Acceptance:** With `LANG=de_DE.UTF-8` and `LANG=zh_TW.UTF-8`, no English text shows in any mockup screen.
> **Tests:** `ci_l10n_001_pot_and_translations_are_complete`, `l10n_001_languages_follow_gettext`, `l10n_001_reads_a_mo_file`, (planned) MV-L10N-001

> **REQ-L10N-010 (MUST)** — Keyboard and screen reader.
> **Requirement:** Every control in the windows and dialogs works with the keyboard and has an accessible name.
> **Acceptance:** MV-L10N-010 with Orca passes.
> **Tests:** (planned) MV-L10N-010, with the AT-SPI tool `tests/a11y/run.sh` (names and Tab order)

## 14. Packaging and installation

> **REQ-PKG-001 (MUST)** — Gentoo.
> **Requirement:** An ebuild in an overlay installs the daemon, the CLI, both front-ends and all file-manager
> integrations into the system folders.
> **Acceptance:** `emerge` on a Gentoo machine gives a working "Cast to Device" in Nautilus.
> **Tests:** MV-PKG-001 (manual: `emerge` of `media-video/sjurygg` from the overlay `wireless` as root). The project
> of the overlay does the build check.

> **REQ-PKG-002 (MUST)** — Flatpak.
> **Requirement:** A Flatpak for Flathub. The app offers "Install file-manager integration", because Flatpak cannot
> export file-manager plugins. The step copies the Python extension and the Dolphin service menu. For Thunar it
> shows a text to copy. The Flatpak uses only these permissions: `--share=network`,
> `xdg-data/nautilus-python/extensions:create`, `xdg-data/nemo-python/extensions:create`,
> `xdg-data/caja-python/extensions:create` and `xdg-data/kio/servicemenus:create`. It uses portals for notifications
> and the suspend inhibit.
> **Acceptance:** After the install step, Nautilus shows "Cast to Device".
> **Tests:** (planned) MV-PKG-002
> **Rationale:** Flatpak exports only a fixed list of folders. The Flathub linter flags only bare XDG roots, and the
> Flathub app Packet installs a Nautilus extension the same way. Flathub review can still question a permission.

> **REQ-PKG-003 (MUST)** — Distribution packages.
> **Requirement:** CI builds `.deb`, `.rpm` and an AUR `PKGBUILD`.
> **Acceptance:** Each package installs in a clean container of its distribution.
> **Tests:** CI-PKG-003: `sh packaging/ci/packages.sh deb|rpm|arch` (Debian 13, Fedora 45, Arch Linux containers).
> `.github/workflows/release.yml` runs it for each `v*` tag.

> **REQ-PKG-004 (MUST)** — Tarball.
> **Requirement:** A tarball with the binaries and an `install.sh` that installs into `~/.local`.
> **Acceptance:** `install.sh` and `install.sh --uninstall` leave no file behind.
> **Tests:** `packaging/test_install.sh` (CI-PKG-004 runs it)

## 15. Test strategy

> **REQ-TST-001 (MUST)** — Fake receivers.
> **Requirement:** The repository holds a fake Google Cast receiver and uses the FCast desktop receiver. Integration
> tests run against them without a real device.
> **Acceptance:** `cargo test --features it` passes with no device on the network.
> **Tests:** (planned) CI-TST-001

> **REQ-TST-010 (MUST)** — Gate before merge.
> **Requirement:** `cargo fmt --check`, `cargo clippy -D warnings`, unit tests, integration tests and the STE lint of
> the documents pass before a branch lands on `main`.
> **Acceptance:** As stated.
> **Tests:** (planned) CI-TST-010

> **REQ-TST-030 (MUST)** — Real-device tests need approval.
> **Requirement:** A test that casts to a real device runs only after a maintainer approves that run. Read-only probes (discovery, status) need no approval.
> **Acceptance:** No `DT-` test runs without an approval linked in its log.
> **Tests:** (planned) MV-TST-030

## 16. Relay device (later release)

> **REQ-RLY-001 (MUST)** — Room for a relay.
> **Requirement:** The architecture separates "where the file is served from" from "which device plays it". A later
> release can then run `sjuryggd` in server mode on an always-on Linux box that serves the files.
> **Acceptance:** The architecture document names the interface a relay implements.
> **Tests:** (planned) MV-RLY-001

