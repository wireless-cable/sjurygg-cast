//! The D-Bus contract between sjuryggd and its clients (ARCHITECTURE.md §4): names, value types, errors and the
//! client proxies.

use serde::{Deserialize, Serialize};
use zbus::proxy;
use zbus::{OwnedObjectPath, OwnedVariant, Type};

pub use sjurygg_core::settings::{AlreadyPlaying as CastMode, ImageTransition, Protocol};
pub use zbus;

#[cfg(test)]
mod build_commit;
pub mod peer;
pub use peer::connect;

/// Bus name and application ID. Defined in ARCHITECTURE.md §4. The `proxy`
/// and `DBusError` attributes below need literals; the test `names_follow_app_id` keeps them equal to this value.
pub const APP_ID: &str = "io.github.wireless_cable.Sjurygg";
/// The gettext domain of all sjurygg programs (REQ-L10N-001).
pub const TEXT_DOMAIN: &str = "sjurygg";

/// The version and the commit of the build, for `--version` of all programs: `0.1.0 (cf13ab8)`,
/// `0.1.0 (cf13ab8-dirty)` or `0.1.0 (unknown)`.
pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("SJURYGG_COMMIT"), ")");

/// The folders where sjurygg looks for its programs: the folder of the running program, then the absolute entries of
/// `PATH`. An empty or relative entry of `PATH` does not count.
pub fn search_dirs() -> Vec<std::path::PathBuf> {
    let here = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(std::path::Path::to_path_buf));
    dirs_of(here, &std::env::var_os("PATH").unwrap_or_default())
}

fn dirs_of(here: Option<std::path::PathBuf>, path: &std::ffi::OsStr) -> Vec<std::path::PathBuf> {
    here.into_iter()
        .chain(std::env::split_paths(path).filter(|d| d.is_absolute()))
        .collect()
}

/// The first program `name` in `dirs`: a file that the user can run (an execute bit on Unix).
pub fn locate_in(name: &str, dirs: &[std::path::PathBuf]) -> Option<std::path::PathBuf> {
    dirs.iter().map(|d| d.join(name)).find(|p| runnable(p))
}

#[cfg(unix)]
fn runnable(p: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn runnable(p: &std::path::Path) -> bool {
    p.is_file()
}

/// The program `name` of sjurygg ([`search_dirs`]). When there is none, `name`: the start then fails with an error
/// that names the program.
pub fn locate(name: &str) -> std::path::PathBuf {
    locate_in(name, &search_dirs()).unwrap_or_else(|| name.into())
}

/// REQ-UI-012: the program of the player window in `dirs` ([`search_dirs`]). `sjurygg-qt` on KDE Plasma (`desktop`,
/// the value of `XDG_CURRENT_DESKTOP`, has `KDE` between colons), else `sjurygg-gtk`. When `sjurygg-qt` is not
/// installed, also `sjurygg-gtk`.
pub fn ui_program(desktop: &str, dirs: &[std::path::PathBuf]) -> std::path::PathBuf {
    let kde = desktop.split(':').any(|d| d.eq_ignore_ascii_case("KDE"));
    kde.then(|| locate_in("sjurygg-qt", dirs))
        .flatten()
        .or_else(|| locate_in("sjurygg-gtk", dirs))
        .unwrap_or_else(|| "sjurygg-gtk".into())
}

/// The folder of the `.mo` files. The first one that has a `sjurygg.mo`: `<bin>/../share/locale` (the `~/.local`
/// install of `install.sh`), then `$XDG_DATA_HOME/locale` (`install.sh` with an absolute `XDG_DATA_HOME`). Else the
/// folder of the build (`SJURYGG_LOCALEDIR`), else `/usr/share/locale`.
pub fn locale_dir() -> std::path::PathBuf {
    let next_to_bin = std::env::current_exe()
        .ok()
        .and_then(|e| Some(e.parent()?.parent()?.join("share/locale")));
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .filter(|d| d.is_absolute())
        .map(|d| d.join("locale"));
    next_to_bin
        .into_iter()
        .chain(data_home)
        .find(|d| has_mo(d))
        .unwrap_or_else(|| {
            option_env!("SJURYGG_LOCALEDIR")
                .unwrap_or("/usr/share/locale")
                .into()
        })
}

/// True when `dir` has `<lang>/LC_MESSAGES/sjurygg.mo` for a language. The translations of another program alone do
/// not count.
fn has_mo(dir: &std::path::Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|langs| {
        langs
            .flatten()
            .any(|l| l.path().join("LC_MESSAGES/sjurygg.mo").is_file())
    })
}

/// Object path of `Daemon1`. It also holds the `org.freedesktop.DBus.ObjectManager` for the sessions.
pub const DAEMON_PATH: &str = "/io/github/wireless_cable/Sjurygg";
pub const DAEMON_INTERFACE: &str = "io.github.wireless_cable.Sjurygg.Daemon1";
pub const SESSION_INTERFACE: &str = "io.github.wireless_cable.Sjurygg.Session1";

/// Object path of session `n`.
pub fn session_path(n: u32) -> String {
    format!("{DAEMON_PATH}/session/{n}")
}

/// Longest address in a device label, in characters. Each IPv6 address fits; only a long host name is cut.
const LABEL_ADDRESS_CHARS: usize = 40;

/// One row of `ListDevices`: signature `(sssasb)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct DeviceRow {
    pub id: String,
    /// Sanitised: no control or format characters, no run of blank characters, at most 64 characters (trust boundary B3).
    pub name: String,
    /// `cast`, `fcast` or `unknown`.
    pub protocol: String,
    /// The preferred address first (REQ-DSC-003).
    pub addresses: Vec<String>,
    /// The device plays a sjurygg queue.
    pub playing: bool,
}

impl DeviceRow {
    /// The protocol for the user: "Google Cast", "FCast", or `None` for a device of unknown protocol. Product names:
    /// not translated.
    pub fn protocol_label(&self) -> Option<&'static str> {
        match self.protocol.as_str() {
            "cast" => Some("Google Cast"),
            "fcast" => Some("FCast"),
            _ => None,
        }
    }

    /// A device that the user added (REQ-DSC-010). The daemon gives only these the prefix `manual:`.
    pub fn is_manual(&self) -> bool {
        self.id.starts_with("manual:")
    }

    /// The host name or the IP address of a device that the user added, as the daemon uses it. `None` for a discovered
    /// device: its address comes from the network and proves nothing.
    pub fn added_address(&self) -> Option<&str> {
        self.addresses
            .first()
            .filter(|_| self.is_manual())
            .map(String::as_str)
    }

    /// The label after the name in the menus and the picker (REQ-FMI-003): `FCast · 172.20.0.7 · playing`. Any host on
    /// the network can announce the name of an added device, so an added device also shows its address. Empty when
    /// there is nothing to show. `tr` translates. The Python extension has the same rule.
    pub fn label_detail(&self, tr: impl Fn(&str) -> String) -> String {
        let address = self.added_address().map(|a| {
            if a.chars().count() <= LABEL_ADDRESS_CHARS {
                return a.to_owned();
            }
            a.chars()
                .take(LABEL_ADDRESS_CHARS - 1)
                .chain(['…'])
                .collect()
        });
        self.protocol_label()
            .map(str::to_owned)
            .into_iter()
            .chain(address)
            .chain(self.playing.then(|| tr("playing")))
            .collect::<Vec<_>>()
            .join(" · ")
    }

    /// The order by name (case-insensitive), then by ID.
    pub fn sort_key(&self) -> (String, String) {
        (self.name.to_lowercase(), self.id.clone())
    }
}

/// The two groups of the menus and the picker (REQ-FMI-003): the devices that the user added, then the discovered ones.
/// Each group has the order of [`DeviceRow::sort_key`]. A separator is between them only when both have a device. The
/// Python extension has the same rule.
pub fn menu_groups(devices: &[DeviceRow]) -> [Vec<&DeviceRow>; 2] {
    let mut all: Vec<&DeviceRow> = devices.iter().collect();
    all.sort_by_cached_key(|d| d.sort_key());
    let (added, found) = all.into_iter().partition(|d| d.is_manual());
    [added, found]
}

/// The text of a protocol in `DeviceRow::protocol`.
pub fn protocol_name(p: Option<Protocol>) -> &'static str {
    match p {
        Some(Protocol::Cast) => "cast",
        Some(Protocol::Fcast) => "fcast",
        None => "unknown",
    }
}

/// The `mode` argument of `Cast`.
pub fn cast_mode_name(m: CastMode) -> &'static str {
    match m {
        CastMode::Ask => "ask",
        CastMode::Append => "append",
        CastMode::Replace => "replace",
    }
}

pub fn parse_cast_mode(s: &str) -> Option<CastMode> {
    [CastMode::Ask, CastMode::Append, CastMode::Replace]
        .into_iter()
        .find(|&m| cast_mode_name(m) == s)
}

/// The value of [`keys::IMAGE_TRANSITION`].
pub fn image_transition_name(t: ImageTransition) -> &'static str {
    match t {
        ImageTransition::None => "none",
        ImageTransition::Fade => "fade",
        ImageTransition::FadeBlack => "fade_black",
        ImageTransition::Slide => "slide",
        ImageTransition::Wipe => "wipe",
    }
}

pub fn parse_image_transition(s: &str) -> Option<ImageTransition> {
    [
        ImageTransition::None,
        ImageTransition::Fade,
        ImageTransition::FadeBlack,
        ImageTransition::Slide,
        ImageTransition::Wipe,
    ]
    .into_iter()
    .find(|&t| image_transition_name(t) == s)
}

/// Keys of `GetSettings` and `SetSetting`. Manual devices change only through `AddDevice` and `RemoveDevice`.
pub mod keys {
    /// `s`: `ask`, `append` or `replace` (REQ-SET-002).
    pub const ALREADY_PLAYING: &str = "already_playing";
    /// `u`: 0 means "Manually", else seconds from 1 to [`IMAGE_SECONDS_MAX`] (REQ-SET-003).
    pub const IMAGE_ADVANCE: &str = "image_advance";
    pub const IMAGE_SECONDS_MAX: u32 = 3600;
    /// `s`: `none`, `fade`, `fade_black`, `slide` or `wipe` (REQ-SET-004).
    pub const IMAGE_TRANSITION: &str = "image_transition";
    /// `q`: from [`PORT_MIN`] to 65535 (REQ-NET-005).
    pub const PORT: &str = "port";
    pub const PORT_MIN: u16 = 1024;
    /// `b` (REQ-UI-002).
    pub const OPEN_WINDOW: &str = "open_window";
    /// `s`: `auto` or `cpu_only` (REQ-MED-012).
    pub const GPU: &str = "gpu";
    /// `b` (REQ-MED-022).
    pub const BURN_IN: &str = "burn_in";
    /// `SetDeviceLimit` (REQ-MED-013): 0 means no limit, else the height in lines from [`LIMIT_HEIGHT_MIN`] to
    /// [`LIMIT_HEIGHT_MAX`] and the bit rate in bit/s from [`LIMIT_BITRATE_MIN`] to [`LIMIT_BITRATE_MAX`].
    pub const LIMIT_HEIGHT_MIN: u32 = 144;
    pub const LIMIT_HEIGHT_MAX: u32 = 4320;
    pub const LIMIT_BITRATE_MIN: u64 = 100_000;
    pub const LIMIT_BITRATE_MAX: u64 = 1_000_000_000;
    /// The most devices with a limit in the settings file.
    pub const MAX_LIMITS: usize = 256;
}

/// D-Bus errors of sjuryggd. The error name is the code that a client translates (ARCHITECTURE.md §8.1). The
/// message is the argument.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "io.github.wireless_cable.Sjurygg.Error")]
pub enum Error {
    #[zbus(error)]
    ZBus(zbus::Error),
    /// The device plays a sjurygg queue. Ask the user, then call `Cast` again with `append` or `replace`
    /// (REQ-CST-021).
    AskUser,
    /// Argument: the refused URI. Only `file://` URIs of readable regular files or folders (trust boundary B1).
    InvalidUri(String),
    /// Argument: why `CastUrl` refused the web URL (REQ-WEB-001), a fixed English text. Never the URL itself: its
    /// query can hold a signed token.
    UrlRefused(String),
    /// Argument: the device ID.
    UnknownDevice(String),
    /// Argument: what is wrong.
    InvalidArgument(String),
    /// Argument: the device ID. `RemoveDevice` removes only a manual device. A discovered device gets this error.
    NotManual(String),
    /// The settings file did not parse at start. The daemon does not write over it. Argument: the parse error.
    SettingsFile(String),
    /// A daemon part does not answer. Argument: which part.
    Unavailable(String),
    /// `CastYouTube` (REQ-WEB-050): the YouTube lounge interface refused or failed. Argument: a fixed English text
    /// that says that YouTube casts can stop working without notice. Never a token.
    YouTubeUnavailable(String),
    /// The device cannot do this, for example `CastYouTube` to an FCast device (REQ-WEB-090). Argument: why, in
    /// English.
    Unsupported(String),
}

#[proxy(
    interface = "io.github.wireless_cable.Sjurygg.Daemon1",
    default_service = "io.github.wireless_cable.Sjurygg",
    default_path = "/io/github/wireless_cable/Sjurygg"
)]
pub trait Daemon1 {
    fn list_devices(&self) -> Result<Vec<DeviceRow>, Error>;
    /// `mode`: see [`cast_mode_name`]. Returns the session object path.
    fn cast(&self, uris: &[&str], device_id: &str, mode: &str) -> Result<OwnedObjectPath, Error>;
    /// A manual address (`host`, `host:port`, `[v6]:port`, with an optional `cast://` or `fcast://` prefix) or an
    /// `fcast://r/…` link. Returns the device ID.
    /// REQ-WEB-001 (sjurygg2go): `kind` is `file` or `hls`; `headers`: `Cookie`, `Referer`, `Origin`,
    /// `User-Agent`; `options`: `title` (s), `page_url` (s), `start` (d).
    fn cast_url(
        &self,
        url: &str,
        kind: &str,
        headers: std::collections::HashMap<&str, &str>,
        options: std::collections::HashMap<&str, zbus::Variant<'_>>,
        device_id: &str,
        mode: &str,
    ) -> Result<OwnedObjectPath, Error>;
    /// REQ-WEB-050 (sjurygg2go): `video_id` is 11 characters of `A-Z a-z 0-9 _ -`; `options`: `title` (s),
    /// `start` (d). Google Cast only.
    #[zbus(name = "CastYouTube")]
    fn cast_youtube(
        &self,
        video_id: &str,
        options: std::collections::HashMap<&str, zbus::Variant<'_>>,
        device_id: &str,
        mode: &str,
    ) -> Result<OwnedObjectPath, Error>;
    fn add_device(&self, address_or_link: &str) -> Result<String, Error>;
    fn remove_device(&self, device_id: &str) -> Result<(), Error>;
    fn get_settings(&self) -> Result<std::collections::HashMap<String, OwnedVariant>, Error>;
    fn set_setting(&self, key: &str, value: &zbus::Variant<'_>) -> Result<(), Error>;
    /// REQ-MED-013: the quality limit of one device. 0 means no limit (see [`keys::LIMIT_HEIGHT_MIN`]). Two zeros
    /// remove the limit.
    fn set_device_limit(
        &self,
        device_id: &str,
        max_height: u32,
        max_bitrate: u64,
    ) -> Result<(), Error>;
    /// The limits by device ID: `(max_height, max_bitrate)`, 0 means no limit.
    fn get_device_limits(&self) -> Result<std::collections::HashMap<String, (u32, u64)>, Error>;
    #[zbus(signal)]
    fn devices_changed(&self) -> zbus::Result<()>;
}

/// In its own module: the proxy macro names the signal type after the D-Bus signal `Error`.
pub mod session {
    use zbus::proxy;

    #[proxy(
        interface = "io.github.wireless_cable.Sjurygg.Session1",
        default_service = "io.github.wireless_cable.Sjurygg"
    )]
    pub trait Session1 {
        fn pause(&self) -> Result<(), crate::Error>;
        fn resume(&self) -> Result<(), crate::Error>;
        fn next(&self) -> Result<(), crate::Error>;
        fn previous(&self) -> Result<(), crate::Error>;
        fn stop(&self) -> Result<(), crate::Error>;
        fn seek(&self, seconds: f64) -> Result<(), crate::Error>;
        /// `level` from 0.0 to 1.0.
        fn set_volume(&self, level: f64) -> Result<(), crate::Error>;
        /// An ID from `TextTracks`, or the empty string for no text track.
        fn set_text_track(&self, id: &str) -> Result<(), crate::Error>;
        fn set_burn_in(&self, on: bool) -> Result<(), crate::Error>;
        /// REQ-NET-010: opens the daemon's own port in the firewalld zone of the last `FetchBlocked` of this session.
        /// polkit asks for the password: the call can take a minute. False: polkit refused, another open runs, or
        /// no zone.
        fn open_firewall_port(&self) -> Result<bool, crate::Error>;

        /// The ID of the device that the session casts to. Not in ARCHITECTURE.md §4.2: the CLI needs it to find the
        /// session of a device.
        #[zbus(property)]
        fn device(&self) -> zbus::Result<String>;
        /// See [`SessionStatus::state`].
        #[zbus(property)]
        fn state(&self) -> zbus::Result<String>;
        #[zbus(property)]
        fn position(&self) -> zbus::Result<f64>;
        #[zbus(property)]
        fn duration(&self) -> zbus::Result<f64>;
        #[zbus(property)]
        fn item(&self) -> zbus::Result<String>;
        #[zbus(property)]
        fn queue(&self) -> zbus::Result<Vec<String>>;
        /// Pairs of (ID, label).
        #[zbus(property)]
        fn text_tracks(&self) -> zbus::Result<Vec<(String, String)>>;
        #[zbus(property)]
        fn transcode(&self) -> zbus::Result<bool>;

        /// The client shows the translated text for `code`.
        #[zbus(signal)]
        fn error(&self, code: &str, args: Vec<&str>) -> zbus::Result<()>;
        /// REQ-WEB-002: `reason` and the last position, before the object goes away.
        #[zbus(signal)]
        fn ended(&self, reason: &str, last_position: f64) -> zbus::Result<()>;
    }
}
pub use session::Session1Proxy;

/// The properties of `Session1`. The session task publishes it on a `watch` channel (ARCHITECTURE.md §3.2).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionStatus {
    /// One of `connecting`, `loading`, `playing`, `paused`, `buffering`, `item_error`, `reconnecting`, `stopped`,
    /// `failed` (ARCHITECTURE.md §3.6).
    pub state: String,
    pub position: f64,
    pub duration: f64,
    /// Title of the current item.
    pub item: String,
    pub queue: Vec<String>,
    pub text_tracks: Vec<(String, String)>,
    pub transcode: bool,
    /// Why the session ended: see `Session1.Ended`. Empty while it runs.
    pub end: String,
}

/// A `Session1.Error` for the user (REQ-UI-030, mockup 5): what happened and the probable cause, and one action
/// button.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorText {
    pub text: String,
    pub action: ErrorAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorAction {
    /// "How to install ffmpeg": a dialog with the commands.
    InstallFfmpeg,
    /// "Open port…": a dialog with [`firewall_commands`], and "Open Port" through the daemon when firewalld can open
    /// it (REQ-NET-010, REQ-NET-011).
    OpenPort,
    /// "Close": the banner goes. The daemon already loads the next item after an item error, so mockup 5's
    /// "Skip to next" would skip a second item.
    Dismiss,
}

/// Puts the values in place of the `{name}` fields of `template`, in one pass: a value that has `{name}` in it stays
/// as it is. A field without a value stays too.
pub fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let field = &rest[open + 1..];
        match field
            .find('}')
            .and_then(|close| Some((close, values.iter().find(|(k, _)| *k == &field[..close])?)))
        {
            Some((close, (_, v))) => {
                out.push_str(v);
                rest = &field[close + 1..];
            }
            None => {
                out.push('{');
                rest = field;
            }
        }
    }
    out.push_str(rest);
    out
}

/// `args` come from the daemon: titles and device text (B3). They go into the text as plain text. `has_next`: the
/// queue has an item after the current one, so the daemon goes on with it after an item error.
pub fn error_text(
    code: &str,
    args: &[String],
    device: &str,
    has_next: bool,
    tr: impl Fn(&str) -> String,
) -> ErrorText {
    let arg = |i: usize| args.get(i).map(String::as_str).unwrap_or("");
    let (text, action) = match code {
        "FfmpegMissing" => (
            fill(
                &tr("sjurygg cannot convert {title} for this TV. ffmpeg is not installed."),
                &[("title", arg(0))],
            ),
            ErrorAction::InstallFfmpeg,
        ),
        // REQ-ARC-007: fail closed. The reason tells why the sandbox does not work.
        "SandboxMissing" => (
            fill(
                &tr(
                    "sjurygg cannot examine or convert {title}, because the sandbox of ffmpeg does not work ({reason}). sjurygg does not run ffmpeg without its sandbox. Install the bubblewrap package. On Ubuntu 24.04 and later, AppArmor can block bwrap. For the steps that permit it, see https://github.com/wireless-cable/sjurygg-cast#when-the-sandbox-of-ffmpeg-does-not-work",
                ),
                &[("title", arg(0)), ("reason", arg(1))],
            ),
            ErrorAction::Dismiss,
        ),
        "ItemFailed" => {
            let then = if has_next {
                tr("sjurygg continues with the next item.")
            } else {
                tr("The queue is at its end.")
            };
            let text = fill(
                &tr("The TV refused {title} ({reason}). Probably the TV cannot play this format."),
                &[("title", arg(0)), ("reason", arg(1))],
            );
            (format!("{text} {then}"), ErrorAction::Dismiss)
        }
        // The device stopped an item that played.
        "ItemStopped" => {
            let then = if has_next {
                tr("sjurygg continues with the next item.")
            } else {
                tr("The queue is at its end.")
            };
            let text = fill(
                &tr("{device} stopped {title} ({reason})."),
                &[("device", device), ("title", arg(0)), ("reason", arg(1))],
            );
            (format!("{text} {then}"), ErrorAction::Dismiss)
        }
        "DeviceLost" => (
            fill(
                &tr(
                    "Connection to {device} lost after 3 tries ({reason}). Make sure that the TV is on, then cast again.",
                ),
                &[("device", device), ("reason", arg(0))],
            ),
            ErrorAction::Dismiss,
        ),
        "FetchBlocked" => (
            fill(
                &tr(
                    "{device} cannot reach this PC. The TV did not fetch the file within 10 s. Probably a firewall blocks port {port}/tcp.",
                ),
                &[("device", device), ("port", arg(0))],
            ),
            ErrorAction::OpenPort,
        ),
        // REQ-DSC-011: the receiver of a link or QR pin announced another fingerprint, and the connect failed.
        "KeyChanged" => (
            fill(
                &tr(
                    "{device} has a new key, and sjurygg does not trust it. Probably the TV app was installed again. To trust the new key, run {command}. Then add the device again from its link or QR code, and cast again. If you did not install the TV app again, another device on the network may pretend to be the TV: then do not remove the device.",
                ),
                &[
                    ("device", device),
                    ("command", &remove_device_command(arg(0))),
                ],
            ),
            ErrorAction::Dismiss,
        ),
        "ConnectFailed" => (
            fill(
                &tr(
                    "sjurygg cannot connect to {device} ({reason}). Make sure that the TV is on, then cast again.",
                ),
                &[("device", device), ("reason", arg(0))],
            ),
            ErrorAction::Dismiss,
        ),
        other => (
            fill(
                &tr("Error {code} ({reason}). Cast again. If the error stays, restart sjurygg."),
                &[("code", other), ("reason", &args.join(", "))],
            ),
            ErrorAction::Dismiss,
        ),
    };
    ErrorText { text, action }
}

/// `sjurygg remove-device <ID>` for a POSIX shell: the ID in single quotes. The ID comes from the network (trust
/// boundary B3), so a `'` in it ends the quotes and comes back as `'\''`.
fn remove_device_command(id: &str) -> String {
    format!("sjurygg remove-device '{}'", id.replace('\'', "'\\''"))
}

/// A firewalld zone name as the daemon sends it: ASCII letters, digits, `_` and `-`, at most 96 characters. firewalld
/// allows more (any Unicode letter, one `/`): such a zone gets no offer and no `--zone` in the commands.
pub fn firewall_zone_ok(zone: &str) -> bool {
    !zone.is_empty()
        && zone.len() <= 96
        && zone
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// The `FetchBlocked` args of the daemon: `[port]` or `[port, "firewalld", zone]`. `None` when the port is not a
/// number: then no client shows commands. The zone is `Some` only for an offer with a valid zone name.
pub fn fetch_blocked_args(args: &[String]) -> Option<(u16, Option<&str>)> {
    let port = args.first()?.parse::<u16>().ok()?;
    let zone = match args {
        [_, f, z, ..] if f == "firewalld" && firewall_zone_ok(z) => Some(z.as_str()),
        _ => None,
    };
    Some((port, zone))
}

/// REQ-NET-011: the commands that open `port` for TCP, one for each firewall: (firewall, command lines). With a
/// zone, the firewalld lines name it. The nftables line puts the rule first in the chain `input` of the table
/// `inet filter`, before a drop rule: the names of the table and the chain differ between rule sets.
pub fn firewall_commands(port: u16, zone: Option<&str>) -> [(&'static str, String); 3] {
    let z = zone.map(|z| format!(" --zone={z}")).unwrap_or_default();
    [
        (
            "firewalld",
            format!(
                "sudo firewall-cmd{z} --add-port={port}/tcp\nsudo firewall-cmd{z} --permanent --add-port={port}/tcp"
            ),
        ),
        ("ufw", format!("sudo ufw allow {port}/tcp")),
        (
            "nftables",
            format!("sudo nft insert rule inet filter input tcp dport {port} accept"),
        ),
    ]
}

/// The firewalld commands that close `port` again.
pub fn firewall_close_commands(port: u16, zone: Option<&str>) -> String {
    let z = zone.map(|z| format!(" --zone={z}")).unwrap_or_default();
    format!(
        "sudo firewall-cmd{z} --remove-port={port}/tcp\nsudo firewall-cmd{z} --permanent --remove-port={port}/tcp"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::DBusError;
    use zbus::proxy::Defaults;

    /// UT-UI-012: the Qt window on KDE Plasma only, and the GTK window when sjurygg-qt is not installed.
    /// UT-UI-012: the folders of `PATH` that count. Unix paths: "/usr/bin" is not absolute on Windows.
    #[cfg(unix)]
    #[test]
    fn ut_ui_012_search_dirs() {
        let path =
            std::env::join_paths(["/usr/bin", "", "rel/bin", "/opt/x/bin"]).unwrap_or_default();
        assert_eq!(
            dirs_of(Some("/here".into()), &path),
            ["/here", "/usr/bin", "/opt/x/bin"].map(std::path::PathBuf::from)
        );
        assert!(dirs_of(None, std::ffi::OsStr::new("")).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn ut_ui_012_ui_program() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("sjurygg-ut-ui-012-{}", std::process::id()));
        let (both, gtk, plain) = (root.join("both"), root.join("gtk"), root.join("plain"));
        for d in [&both, &gtk, &plain] {
            std::fs::create_dir_all(d)?;
        }
        let file = |p: std::path::PathBuf, mode: u32| -> std::io::Result<()> {
            std::fs::write(&p, "")?;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode))
        };
        file(both.join("sjurygg-qt"), 0o755)?;
        file(both.join("sjurygg-gtk"), 0o755)?;
        file(gtk.join("sjurygg-gtk"), 0o755)?;
        // A file without an execute bit is not a program.
        file(plain.join("sjurygg-qt"), 0o644)?;
        file(plain.join("sjurygg-gtk"), 0o755)?;
        let checks = [
            ("KDE", vec![both.clone()], both.join("sjurygg-qt")),
            ("kde", vec![both.clone()], both.join("sjurygg-qt")),
            ("ubuntu:KDE", vec![both.clone()], both.join("sjurygg-qt")),
            ("GNOME", vec![both.clone()], both.join("sjurygg-gtk")),
            ("", vec![both.clone()], both.join("sjurygg-gtk")),
            // Not a desktop name of its own.
            ("KDEX", vec![both.clone()], both.join("sjurygg-gtk")),
            // The fallback: sjurygg-qt is not installed.
            ("KDE", vec![gtk.clone()], gtk.join("sjurygg-gtk")),
            // The first folder wins (next to the program, then PATH).
            (
                "KDE",
                vec![gtk.clone(), both.clone()],
                both.join("sjurygg-qt"),
            ),
            (
                "GNOME",
                vec![gtk.clone(), both.clone()],
                gtk.join("sjurygg-gtk"),
            ),
            // sjurygg-qt without an execute bit does not count.
            ("KDE", vec![plain.clone()], plain.join("sjurygg-gtk")),
            (
                "KDE",
                vec![plain.clone(), both.clone()],
                both.join("sjurygg-qt"),
            ),
            // Nothing found: the name, for an error that names the program.
            ("KDE", vec![root.join("none")], "sjurygg-gtk".into()),
        ];
        let result: Vec<_> = checks
            .iter()
            .map(|(d, dirs, _)| ui_program(d, dirs))
            .collect();
        std::fs::remove_dir_all(&root)?;
        for ((desktop, dirs, want), got) in checks.iter().zip(result) {
            assert_eq!(&got, want, "{desktop:?} {dirs:?}");
        }
        Ok(())
    }

    /// REQ-NET-011: the firewall message has the device and the port, and the commands have the port.
    #[test]
    fn ut_net_011_firewall_text_and_commands() {
        let a = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let e = error_text(
            "FetchBlocked",
            &a(&["47800"]),
            "Living Room TV",
            true,
            str::to_owned,
        );
        assert_eq!(
            e.text,
            "Living Room TV cannot reach this PC. The TV did not fetch the file within 10 s. Probably a firewall \
             blocks port 47800/tcp."
        );
        assert_eq!(e.action, ErrorAction::OpenPort);
        let c = firewall_commands(47800, None);
        assert_eq!(
            c.each_ref().map(|(f, _)| *f),
            ["firewalld", "ufw", "nftables"]
        );
        assert_eq!(
            c[0].1,
            "sudo firewall-cmd --add-port=47800/tcp\nsudo firewall-cmd --permanent --add-port=47800/tcp"
        );
        assert_eq!(c[1].1, "sudo ufw allow 47800/tcp");
        assert_eq!(
            c[2].1,
            "sudo nft insert rule inet filter input tcp dport 47800 accept"
        );
        assert_eq!(
            firewall_commands(47800, Some("home"))[0].1,
            "sudo firewall-cmd --zone=home --add-port=47800/tcp\nsudo firewall-cmd --zone=home --permanent \
             --add-port=47800/tcp"
        );
        assert_eq!(
            firewall_close_commands(47800, Some("home")),
            "sudo firewall-cmd --zone=home --remove-port=47800/tcp\nsudo firewall-cmd --zone=home --permanent \
             --remove-port=47800/tcp"
        );
        // The args come from the daemon; a port that is no number gives no commands, a bad zone no zone.
        assert_eq!(fetch_blocked_args(&a(&["47800"])), Some((47800, None)));
        assert_eq!(
            fetch_blocked_args(&a(&["47800", "firewalld", "home"])),
            Some((47800, Some("home")))
        );
        for bad in ["", "a b", "x;rm", "a/b", "zöne", &"z".repeat(97)] {
            assert_eq!(
                fetch_blocked_args(&a(&["47800", "firewalld", bad])),
                Some((47800, None)),
                "{bad}"
            );
        }
        assert_eq!(fetch_blocked_args(&a(&["4780; rm"])), None);
        assert_eq!(fetch_blocked_args(&a(&["70000"])), None);
        assert_eq!(fetch_blocked_args(&[]), None);
    }

    /// REQ-UI-030: each message says what happened, the probable cause and one action.
    #[test]
    fn ut_ui_030_error_text() {
        let a = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let e = error_text(
            "FfmpegMissing",
            &a(&["clip.avi"]),
            "TV",
            true,
            str::to_owned,
        );
        assert_eq!(
            e.text,
            "sjurygg cannot convert clip.avi for this TV. ffmpeg is not installed."
        );
        assert_eq!(e.action, ErrorAction::InstallFfmpeg);
        // REQ-ARC-007: the text tells why and how to fix it.
        let e = error_text(
            "SandboxMissing",
            &a(&["clip.avi", "bwrap is not installed"]),
            "TV",
            true,
            str::to_owned,
        );
        assert!(
            e.text.starts_with(
                "sjurygg cannot examine or convert clip.avi, because the sandbox of ffmpeg does not work (bwrap \
                 is not installed)."
            ) && e.text.contains("Install the bubblewrap package")
                && e.text.contains("AppArmor"),
            "{}",
            e.text
        );
        assert_eq!(e.action, ErrorAction::Dismiss);
        let failed = |next| {
            error_text(
                "ItemFailed",
                &a(&["clip.avi", "LOAD_FAILED"]),
                "TV",
                next,
                str::to_owned,
            )
        };
        assert_eq!(
            failed(true).text,
            "The TV refused clip.avi (LOAD_FAILED). Probably the TV cannot play this format. sjurygg continues \
             with the next item."
        );
        assert!(
            failed(false)
                .text
                .ends_with("this format. The queue is at its end.")
        );
        assert_eq!(failed(true).action, ErrorAction::Dismiss);
        let e = error_text(
            "DeviceLost",
            &a(&["reset"]),
            "Office monitor",
            true,
            str::to_owned,
        );
        assert!(e.text.starts_with("Connection to Office monitor lost"));
        assert_eq!(e.action, ErrorAction::Dismiss);
        assert!(
            error_text("ConnectFailed", &a(&["refused"]), "TV", true, str::to_owned)
                .text
                .contains("cannot connect to TV (refused)")
        );
        // REQ-DSC-011: the text names the command with the device ID, quoted for the shell.
        assert_eq!(
            error_text(
                "KeyChanged",
                &a(&["manual:172.20.0.7:46899"]),
                "Desk TV",
                true,
                str::to_owned
            )
            .text,
            "Desk TV has a new key, and sjurygg does not trust it. Probably the TV app was installed again. To trust the new key, run sjurygg remove-device 'manual:172.20.0.7:46899'. Then add the device again from its link or QR code, and cast again. If you did not install the TV app again, another device on the network may pretend to be the TV: then do not remove the device."
        );
        assert!(
            error_text("KeyChanged", &a(&["fcast:a'b"]), "TV", true, str::to_owned)
                .text
                .contains("sjurygg remove-device 'fcast:a'\\''b'.")
        );
        assert_eq!(
            error_text("NewCode", &a(&["x", "y"]), "TV", true, str::to_owned).text,
            "Error NewCode (x, y). Cast again. If the error stays, restart sjurygg."
        );
        // One pass: a value with a field in it stays as it is. Missing args do not panic.
        assert!(
            error_text(
                "ItemFailed",
                &a(&["{reason}", "r"]),
                "TV",
                true,
                str::to_owned
            )
            .text
            .starts_with("The TV refused {reason} (r).")
        );
        let _ = error_text("ItemFailed", &[], "TV", false, str::to_owned);
        assert_eq!(fill("{a}{b}{", &[("a", "{b}")]), "{b}{b}{");
    }

    #[test]
    fn names_follow_app_id() {
        assert_eq!(DAEMON_PATH, format!("/{}", APP_ID.replace('.', "/")));
        assert_eq!(DAEMON_INTERFACE, format!("{APP_ID}.Daemon1"));
        assert_eq!(SESSION_INTERFACE, format!("{APP_ID}.Session1"));
        for (iface, dest) in [
            (Daemon1Proxy::INTERFACE, Daemon1Proxy::DESTINATION),
            (Session1Proxy::INTERFACE, Session1Proxy::DESTINATION),
        ] {
            assert_eq!(
                dest.as_ref().map(|d| d.to_string()).as_deref(),
                Some(APP_ID)
            );
            let iface = iface.as_ref().map(|i| i.to_string());
            assert!(iface.is_some_and(|i| i == DAEMON_INTERFACE || i == SESSION_INTERFACE));
        }
        assert_eq!(
            Daemon1Proxy::PATH
                .as_ref()
                .map(|p| p.to_string())
                .as_deref(),
            Some(DAEMON_PATH)
        );
        assert_eq!(
            Error::AskUser.name().as_str(),
            format!("{APP_ID}.Error.AskUser")
        );
        assert_eq!(
            Error::YouTubeUnavailable(String::new()).name().as_str(),
            format!("{APP_ID}.Error.YouTubeUnavailable")
        );
        assert_eq!(
            Error::Unsupported(String::new()).name().as_str(),
            format!("{APP_ID}.Error.Unsupported")
        );
        assert_eq!(session_path(3), format!("{DAEMON_PATH}/session/3"));
    }

    #[test]
    fn device_row_signature() {
        assert_eq!(DeviceRow::SIGNATURE.to_string(), "(sssasb)");
    }

    /// Only an added device shows an address: the first one, cut when it is a long host name.
    #[test]
    fn fmi_003_label_detail_shows_the_address_of_an_added_device() {
        let detail = |id: &str, protocol: &str, addresses: &[&str]| {
            DeviceRow {
                id: id.into(),
                name: "TV".into(),
                protocol: protocol.into(),
                addresses: addresses.iter().map(|&a| a.into()).collect(),
                playing: true,
            }
            .label_detail(|s| format!("<{s}>"))
        };
        assert_eq!(
            detail("fcast:TV", "fcast", &["172.20.0.7"]),
            "FCast · <playing>"
        );
        assert_eq!(
            detail("manual:tv.lan", "unknown", &["tv.lan", "172.20.0.7"]),
            "tv.lan · <playing>"
        );
        assert_eq!(detail("manual:x", "cast", &[]), "Google Cast · <playing>");
        let v6 = "fd00:1111:2222:3333:4444:5555:6666:7777";
        assert_eq!(
            detail("manual:x", "cast", &[v6]),
            format!("Google Cast · {v6} · <playing>")
        );
        assert_eq!(
            detail("manual:x", "cast", &[&"a".repeat(41)]),
            format!("Google Cast · {}… · <playing>", "a".repeat(39))
        );
    }

    #[test]
    fn cast_mode_round_trip() {
        for m in [CastMode::Ask, CastMode::Append, CastMode::Replace] {
            assert_eq!(parse_cast_mode(cast_mode_name(m)), Some(m));
        }
        assert_eq!(parse_cast_mode("Replace"), None);
    }

    #[test]
    fn error_from_method_error_keeps_code() -> Result<(), Box<dyn std::error::Error>> {
        let msg = zbus::message::Message::method_call("/", "x").build(&())?;
        let name = "io.github.wireless_cable.Sjurygg.Error.InvalidUri".try_into()?;
        let e = Error::from(zbus::Error::MethodError(name, Some("http://x".into()), msg));
        assert!(
            matches!(e, Error::InvalidUri(ref u) if u == "http://x"),
            "{e:?}"
        );
        Ok(())
    }
}
