//! sjurygg: the command line of REQ-CLI-001. It talks only to sjuryggd over D-Bus (ARCHITECTURE.md §2.1, rule 2).

use std::collections::HashMap;
use std::io::Write;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use futures_util::StreamExt;
use serde_json::json;
use sjurygg_dbus::zbus::OwnedVariant;
use sjurygg_dbus::zbus::{self, Connection, fdo};
use sjurygg_dbus::{
    CastMode, DAEMON_PATH, Daemon1Proxy, DeviceRow, Error, SESSION_INTERFACE, Session1Proxy,
};

#[derive(Parser)]
#[command(
    name = "sjurygg",
    version = sjurygg_dbus::VERSION,
    about = "Cast local files to Google Cast and FCast devices"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List the devices.
    Devices {
        #[arg(long)]
        json: bool,
    },
    /// Cast files or folders to a device.
    ///
    /// When the device plays a queue and the session has a display, a dialog asks: add the files to the queue, or
    /// replace it. Use --append or --replace to cast with no dialog.
    Cast {
        #[arg(required = true)]
        files: Vec<PathBuf>,
        /// Device name or ID. Not needed when there is only one device. Without it, several devices and a graphical
        /// session, the device picker opens.
        #[arg(long)]
        device: Option<String>,
        /// When the device plays a queue: add the files at the end.
        #[arg(long, conflicts_with = "replace")]
        append: bool,
        /// When the device plays a queue: replace it and play now.
        #[arg(long)]
        replace: bool,
        /// Show each error of the session on standard error and return when the session ends. Exit code 1 when
        /// the session had an error.
        #[arg(long)]
        wait: bool,
    },
    Pause(Target),
    Resume(Target),
    Next(Target),
    Previous(Target),
    Stop(Target),
    /// Go to a time: seconds, MM:SS or HH:MM:SS.
    Seek {
        time: String,
        #[command(flatten)]
        target: Target,
    },
    /// Set the volume of the device, from 0 to 100.
    Volume {
        #[arg(value_parser = clap::value_parser!(u8).range(0..=100))]
        level: u8,
        #[command(flatten)]
        target: Target,
    },
    /// Show the sessions.
    Status {
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        target: Target,
    },
    /// Add a device by IP address, host name or fcast:// link. Prints the device ID.
    AddDevice {
        address: String,
    },
    /// Remove a device that was added by hand. Takes the device ID of `sjurygg devices`.
    RemoveDevice {
        id: String,
    },
    /// Open the preferences window.
    Prefs,
}

#[derive(Args)]
struct Target {
    /// Device name or ID of the session. Not needed when only one session runs.
    #[arg(long)]
    device: Option<String>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Cmd::Prefs = cli.cmd {
        return report(open_prefs(&desktop(), &sjurygg_dbus::search_dirs()));
    }
    let r = match sjurygg_dbus::connect().await {
        Ok(conn) => {
            let graphical = ["WAYLAND_DISPLAY", "DISPLAY"]
                .iter()
                .any(|v| std::env::var_os(v).is_some_and(|s| !s.is_empty()));
            run(
                cli.cmd,
                &conn,
                graphical,
                &mut std::io::stdout(),
                &mut std::io::stderr(),
            )
            .await
        }
        Err(e) if cfg!(windows) => Err(format!("no connection to sjuryggd: {e}")),
        Err(e) => Err(format!("no session bus: {e}")),
    };
    report(r)
}

fn report(r: Result<(), String>) -> ExitCode {
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("sjurygg: {e}");
            ExitCode::FAILURE
        }
    }
}

fn explain(e: Error) -> String {
    match e {
        Error::AskUser => "the device plays a queue. Use --append or --replace.".into(),
        Error::InvalidUri(u) => format!("not a readable file or folder: {u}"),
        Error::UnknownDevice(d) => format!("no device {d}"),
        Error::InvalidArgument(a) => format!("invalid value: {a}"),
        Error::UrlRefused(r) => format!("the URL is refused: {r}"),
        Error::YouTubeUnavailable(r) | Error::Unsupported(r) => r,
        Error::NotManual(d) => {
            format!("{d} was found on the network and is not stored: nothing to remove")
        }
        Error::SettingsFile(e) => format!("the settings file is not valid, fix or remove it: {e}"),
        Error::Unavailable(p) => format!("the daemon part {p} does not answer"),
        Error::ZBus(e) => format!("cannot reach sjuryggd: {e}"),
    }
}

/// `graphical`: the session has a display, so a window can ask (picker, mockup 3). `out` and `err`: standard output
/// and standard error.
async fn run(
    cmd: Cmd,
    conn: &Connection,
    graphical: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<(), String> {
    let daemon = Daemon1Proxy::new(conn)
        .await
        .map_err(|e| explain(e.into()))?;
    let w = |r: std::io::Result<()>| r.map_err(|e| e.to_string());
    match cmd {
        Cmd::Devices { json } => {
            let rows = daemon.list_devices().await.map_err(explain)?;
            if json {
                w(writeln!(
                    out,
                    "{}",
                    serde_json::to_string(&rows).map_err(|e| e.to_string())?
                ))?;
            }
            for r in rows.iter().filter(|_| !json) {
                let playing = if r.playing { ", playing" } else { "" };
                w(writeln!(
                    out,
                    "{}\t{}{playing}\t{}",
                    r.name, r.protocol, r.id
                ))?;
            }
        }
        Cmd::Cast {
            files,
            device,
            append,
            replace,
            wait,
        } => {
            let rows = daemon.list_devices().await.map_err(explain)?;
            let id = match cast_target(&rows, device.as_deref(), graphical)? {
                CastTo::Device(id) => id,
                CastTo::Picker => return open_picker(&files, append, replace),
            };
            let uris = files
                .iter()
                .map(|f| path_to_uri(f))
                .collect::<Result<Vec<_>, _>>()?;
            let uris: Vec<&str> = uris.iter().map(String::as_str).collect();
            let mode = match (append, replace) {
                (true, _) => CastMode::Append,
                (_, true) => CastMode::Replace,
                _ => CastMode::Ask,
            };
            // Before the call: an error that the session sends before the reply is not lost.
            let signals = match wait {
                true => Some(daemon_signals(conn).await?),
                false => None,
            };
            let path = match daemon
                .cast(&uris, &id, sjurygg_dbus::cast_mode_name(mode))
                .await
            {
                // REQ-CST-021: in a graphical session the dialog of mockup 3 asks (Dolphin starts the CLI with no
                // terminal). `--wait` follows the session in the terminal, so it keeps the error.
                Err(e) if opens_dialog(&e, graphical, wait) => {
                    return match open_ask_queue(&id, &files) {
                        Ok(r) => r,
                        // No dialog: add the files at the end of the queue, as the Nautilus extension does. The user
                        // loses nothing that plays, and Dolphin (no terminal) does not cast nothing.
                        Err(e) => {
                            w(writeln!(
                                err,
                                "sjurygg: {e}; the files go to the end of the queue"
                            ))?;
                            daemon
                                .cast(&uris, &id, "append")
                                .await
                                .map(|_| ())
                                .map_err(explain)
                        }
                    };
                }
                r => r.map_err(explain)?,
            };
            if let Some(signals) = signals {
                let name = rows
                    .iter()
                    .find(|r| r.id == id)
                    .map_or(id.as_str(), |r| r.name.as_str());
                let errors = wait_for_end(conn, signals, path.as_str(), name, err).await?;
                if errors > 0 {
                    return Err(format!("the session had {errors} error(s)"));
                }
            }
        }
        Cmd::AddDevice { address } => {
            let id = daemon.add_device(&address).await.map_err(explain)?;
            w(writeln!(out, "{id}"))?;
        }
        Cmd::RemoveDevice { id } => daemon.remove_device(&id).await.map_err(explain)?,
        Cmd::Status { json, target } => {
            let sessions = find_sessions(conn, &daemon, target.device.as_deref()).await?;
            let mut list = Vec::new();
            for (path, device) in sessions {
                let s = session(conn, &path).await?;
                let v = json!({
                    "device": device,
                    "state": s.state().await.map_err(|e| e.to_string())?,
                    "position": s.position().await.map_err(|e| e.to_string())?,
                    "duration": s.duration().await.map_err(|e| e.to_string())?,
                    "item": s.item().await.map_err(|e| e.to_string())?,
                    "queue": s.queue().await.map_err(|e| e.to_string())?,
                    "transcode": s.transcode().await.map_err(|e| e.to_string())?,
                });
                if !json {
                    w(writeln!(out, "{}", status_line(&v)))?;
                }
                list.push(v);
            }
            if json {
                w(writeln!(out, "{}", serde_json::Value::Array(list)))?;
            }
        }
        cmd => control(conn, &daemon, cmd).await?,
    }
    Ok(())
}

type Signals = tokio::sync::mpsc::UnboundedReceiver<zbus::Message>;

/// All signals of the daemon (the session `Error` and `PropertiesChanged`, and `InterfacesRemoved`), and
/// `NameOwnerChanged` of the daemon name. A task moves them into an unbounded channel at once: a full match-rule
/// queue stops zbus from receiving, also the reply to `Cast`.
async fn daemon_signals(conn: &Connection) -> Result<Signals, String> {
    let e = |e: zbus::Error| e.to_string();
    let daemon = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(sjurygg_dbus::APP_ID)
        .build()
        .map_err(e)?;
    let owner = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.DBus")
        .member("NameOwnerChanged")
        .arg(0, sjurygg_dbus::APP_ID)
        .build()
        .map_err(e)?;
    let mut all = futures_util::stream::select(
        zbus::MessageStream::for_match_rule(daemon, conn, NonZeroUsize::new(256))
            .await
            .map_err(e)?,
        zbus::MessageStream::for_match_rule(owner, conn, NonZeroUsize::new(8))
            .await
            .map_err(e)?,
    );
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(Ok(m)) = all.next().await {
            if tx.send(m).is_err() {
                break;
            }
        }
    });
    Ok(rx)
}

/// `cast --wait` (REQ-CLI-001): writes each `Error` of the session at `path` to `err`, with the texts of the player
/// window, until the session object goes away or its state is `stopped` or `failed`. Returns the number of errors.
async fn wait_for_end(
    conn: &Connection,
    mut signals: Signals,
    path: &str,
    device: &str,
    err: &mut impl Write,
) -> Result<usize, String> {
    let s = session(conn, path).await?;
    let mut errors = 0;
    // The queue in the order of the signals. The property only fills it when no signal gave it yet.
    let mut queue = None::<Vec<String>>;
    while let Some(m) = signals.recv().await {
        let h = m.header();
        let (iface, member) = (
            h.interface().map(|i| i.to_string()).unwrap_or_default(),
            h.member().map(|m| m.to_string()).unwrap_or_default(),
        );
        let at = h.path().map(|p| p.as_str() == path).unwrap_or(false);
        match (iface.as_str(), member.as_str()) {
            (SESSION_INTERFACE, "Error") if at => {
                let Ok((code, args)) = m.body().deserialize::<(String, Vec<String>)>() else {
                    continue;
                };
                // The rule of the player window (an item after this one), for the failed item: `ItemFailed` names it
                // in `args[0]`. The current item is no help here: the daemon can be at the next item already, and
                // the CLI has no status from before the error.
                if queue.is_none() {
                    queue = Some(s.queue().await.unwrap_or_default());
                }
                let queue = queue.as_deref().unwrap_or(&[]);
                let has_next = args
                    .first()
                    .and_then(|failed| queue.iter().position(|t| t == failed))
                    .is_some_and(|i| i + 1 < queue.len());
                let text = sjurygg_dbus::error_text(&code, &args, device, has_next, str::to_owned);
                writeln!(err, "sjurygg: {}", text.text).map_err(|e| e.to_string())?;
                if code == "FetchBlocked" {
                    // REQ-NET-011: the commands. Only a probable cause: the cast can still start, so it is no error.
                    // The commands are for Linux firewalls: on Windows only the text.
                    if cfg!(unix)
                        && let Some((port, zone)) = sjurygg_dbus::fetch_blocked_args(&args)
                    {
                        for (firewall, lines) in sjurygg_dbus::firewall_commands(port, zone) {
                            writeln!(err, "  {firewall}:").map_err(|e| e.to_string())?;
                            for l in lines.lines() {
                                writeln!(err, "    {l}").map_err(|e| e.to_string())?;
                            }
                        }
                    }
                } else {
                    errors += 1;
                }
            }
            ("org.freedesktop.DBus.Properties", "PropertiesChanged") if at => {
                let Ok((_, changed, _)) =
                    m.body()
                        .deserialize::<(String, HashMap<String, OwnedVariant>, Vec<String>)>()
                else {
                    continue;
                };
                let text = |k: &str| String::try_from(changed.get(k)?.try_clone().ok()?).ok();
                if let Some(q) = changed
                    .get("Queue")
                    .and_then(|v| Vec::try_from(v.try_clone().ok()?).ok())
                {
                    queue = Some(q);
                }
                if matches!(text("State").as_deref(), Some("stopped" | "failed")) {
                    return Ok(errors);
                }
            }
            // A new owner is a new daemon: this session is gone too.
            ("org.freedesktop.DBus", "NameOwnerChanged") => {
                return Err("sjuryggd left the bus before the session ended".into());
            }
            ("org.freedesktop.DBus.ObjectManager", "InterfacesRemoved") => {
                let gone = m
                    .body()
                    .deserialize::<(zbus::OwnedObjectPath, Vec<String>)>()
                    .is_ok_and(|(p, _)| p.as_str() == path);
                if gone {
                    return Ok(errors);
                }
            }
            _ => {}
        }
    }
    // The connection closed: on Windows (named pipe, no bus) this is how the end of the daemon shows.
    Err("the connection to sjuryggd closed before the session ended".into())
}

/// The session commands: `pause` … `volume`.
async fn control(conn: &Connection, daemon: &Daemon1Proxy<'_>, cmd: Cmd) -> Result<(), String> {
    let device = match &cmd {
        Cmd::Pause(t) | Cmd::Resume(t) | Cmd::Next(t) | Cmd::Previous(t) | Cmd::Stop(t) => {
            t.device.clone()
        }
        Cmd::Seek { target, .. } | Cmd::Volume { target, .. } => target.device.clone(),
        _ => None,
    };
    let sessions = find_sessions(conn, daemon, device.as_deref()).await?;
    let [(path, _)] = sessions.as_slice() else {
        return Err(match sessions.len() {
            0 => "no session runs".into(),
            _ => "several sessions run. Use --device.".into(),
        });
    };
    let s = session(conn, path).await?;
    let r = match cmd {
        Cmd::Pause(_) => s.pause().await,
        Cmd::Resume(_) => s.resume().await,
        Cmd::Next(_) => s.next().await,
        Cmd::Previous(_) => s.previous().await,
        Cmd::Stop(_) => s.stop().await,
        Cmd::Seek { time, .. } => {
            s.seek(parse_time(&time).ok_or(format!("not a time: {time}"))?)
                .await
        }
        Cmd::Volume { level, .. } => s.set_volume(f64::from(level) / 100.0).await,
        _ => Ok(()),
    };
    r.map_err(explain)
}

async fn session<'a>(conn: &Connection, path: &'a str) -> Result<Session1Proxy<'a>, String> {
    Session1Proxy::builder(conn)
        .path(path)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .map_err(|e| e.to_string())
}

/// The sessions as (object path, device ID), from the object manager at the daemon path.
async fn find_sessions(
    conn: &Connection,
    daemon: &Daemon1Proxy<'_>,
    device: Option<&str>,
) -> Result<Vec<(String, String)>, String> {
    let id = match device {
        Some(d) => Some(pick_device(
            &daemon.list_devices().await.map_err(explain)?,
            Some(d),
        )?),
        None => None,
    };
    let om = fdo::ObjectManagerProxy::builder(conn)
        .destination(sjurygg_dbus::APP_ID)
        .path(DAEMON_PATH)
        .build()
        .await
        .map_err(|e| e.to_string())?;
    let objects = om
        .get_managed_objects()
        .await
        .map_err(|e| explain(Error::ZBus(e.into())))?;
    let mut out: Vec<(String, String)> = objects
        .into_iter()
        .filter_map(|(path, ifaces)| {
            let props: &HashMap<String, OwnedVariant> = ifaces.get(SESSION_INTERFACE)?;
            let dev = String::try_from(props.get("Device")?.try_clone().ok()?).ok()?;
            Some((path.to_string(), dev))
        })
        .filter(|(_, d)| id.as_ref().is_none_or(|id| id == d))
        .collect();
    out.sort();
    Ok(out)
}

#[derive(Debug, PartialEq, Eq)]
enum CastTo {
    Device(String),
    Picker,
}

/// REQ-UI-040: without `--device`, several devices and a graphical session, the picker asks. Else as
/// [`pick_device`]: the only device, or an error.
fn cast_target(rows: &[DeviceRow], want: Option<&str>, graphical: bool) -> Result<CastTo, String> {
    if want.is_none() && rows.len() > 1 && graphical {
        return Ok(CastTo::Picker);
    }
    pick_device(rows, want).map(CastTo::Device)
}

/// A device by ID, else by name. With no argument, the only device.
fn pick_device(rows: &[DeviceRow], want: Option<&str>) -> Result<String, String> {
    let Some(want) = want else {
        return match rows {
            [only] => Ok(only.id.clone()),
            [] => Err("no device found".into()),
            _ => Err("several devices. Use --device <name>. See: sjurygg devices".into()),
        };
    };
    if let Some(r) = rows.iter().find(|r| r.id == want) {
        return Ok(r.id.clone());
    }
    match rows
        .iter()
        .filter(|r| r.name == want)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [r] => Ok(r.id.clone()),
        [] => Err(format!("no device {want}")),
        _ => Err(format!("several devices have the name {want}. Use the ID.")),
    }
}

/// An absolute `file://` URI. Bytes other than unreserved characters and `/` are percent-encoded.
fn path_to_uri(p: &Path) -> Result<String, String> {
    let abs = std::path::absolute(p).map_err(|e| format!("{}: {e}", p.display()))?;
    #[cfg(unix)]
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(abs.as_os_str()).to_vec();
    // ponytail: `C:\a b` and `\\?\C:\a b` become `/C:/a%20b`; a name that is not Unicode loses
    // characters. UNC paths (`\\server\share`) are not supported: the daemon refuses them too.
    #[cfg(windows)]
    let bytes = {
        let s = abs.to_string_lossy().replace('\\', "/");
        let s = s.strip_prefix("//?/").unwrap_or(&s);
        let b = s.as_bytes();
        if !(b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/') {
            return Err(format!(
                "{}: sjurygg on Windows casts only files on a drive (C:\\...), not on a network path",
                p.display()
            ));
        }
        format!("/{s}").into_bytes()
    };
    let mut uri = String::from("file://");
    for (i, &b) in bytes.iter().enumerate() {
        // The `:` of the drive letter stays: `file:///C:/…`.
        let drive = cfg!(windows) && i == 2 && b == b':';
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) || drive {
            uri.push(char::from(b));
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    Ok(uri)
}

/// Seconds, `MM:SS` or `HH:MM:SS`. The last part can have a fraction.
fn parse_time(s: &str) -> Option<f64> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() > 3 {
        return None;
    }
    let (last, whole) = parts.split_last()?;
    let mut total = 0.0;
    for p in whole {
        let n: u32 = p.parse().ok()?;
        total = total * 60.0 + f64::from(n);
    }
    let sec: f64 = last.parse().ok()?;
    let ok = sec.is_finite() && sec >= 0.0 && (whole.is_empty() || sec < 60.0);
    ok.then_some(total * 60.0 + sec)
}

fn status_line(v: &serde_json::Value) -> String {
    let t = |k: &str| {
        let s = v[k].as_f64().unwrap_or(0.0) as u64;
        format!("{}:{:02}", s / 60, s % 60)
    };
    format!(
        "{}: {} {}/{} {}",
        v["device"].as_str().unwrap_or(""),
        v["state"].as_str().unwrap_or(""),
        t("position"),
        t("duration"),
        v["item"].as_str().unwrap_or("")
    )
}

/// ponytail: the GTK picker on every desktop, also KDE Plasma, until `sjurygg-qt` has one (REQ-UI-012).
fn open_picker(files: &[PathBuf], append: bool, replace: bool) -> Result<(), String> {
    let program = sjurygg_dbus::locate("sjurygg-gtk");
    let mode = match (append, replace) {
        (true, _) => Some("--append"),
        (_, true) => Some("--replace"),
        _ => None,
    };
    let status = std::process::Command::new(&program)
        .arg("--picker")
        .args(mode)
        .arg("--")
        .args(files)
        .status()
        .map_err(|e| format!("cannot start {}: {e}", program.display()))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{} ended with {status}", program.display()))
    }
}

/// REQ-CST-021: the dialog of mockup 3 asks when the device plays a queue and a window can show. `--wait` follows the
/// session in the terminal, so it keeps the error.
fn opens_dialog(e: &Error, graphical: bool, wait: bool) -> bool {
    matches!(e, Error::AskUser) && graphical && !wait
}

/// The value of `XDG_CURRENT_DESKTOP`, for [`sjurygg_dbus::ui_program`].
fn desktop() -> String {
    std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default()
}

/// `sjurygg-gtk --ask-queue` (`sjurygg-qt` on KDE Plasma, REQ-UI-012): the dialog of mockup 3 casts the files to `id`
/// (REQ-CST-021). The outer `Err`: the program did not start. The inner one: it ended with an error.
fn open_ask_queue(id: &str, files: &[PathBuf]) -> Result<Result<(), String>, String> {
    let program = sjurygg_dbus::ui_program(&desktop(), &sjurygg_dbus::search_dirs());
    let status = std::process::Command::new(&program)
        .args(["--ask-queue", "--device", id, "--"])
        .args(files)
        .status()
        .map_err(|e| format!("cannot start {}: {e}", program.display()))?;
    Ok(if status.success() {
        Ok(())
    } else {
        Err(format!("{} ended with {status}", program.display()))
    })
}

/// The preferences window of the desktop (REQ-UI-012): `sjurygg-qt --preferences` on KDE Plasma, else
/// `sjurygg-gtk --preferences`. `desktop`: the value of `XDG_CURRENT_DESKTOP`. `dirs`: `sjurygg_dbus::search_dirs`.
fn open_prefs(desktop: &str, dirs: &[PathBuf]) -> Result<(), String> {
    let program = sjurygg_dbus::ui_program(desktop, dirs);
    let status = std::process::Command::new(&program)
        .arg("--preferences")
        .status()
        .map_err(|e| format!("cannot start {}: {e}", program.display()))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{} ended with {status}", program.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `sjurygg prefs` starts the preferences window of the desktop: `sjurygg-qt` on KDE Plasma, else `sjurygg-gtk`.
    #[cfg(unix)]
    #[test]
    fn prefs_starts_the_window_of_the_desktop() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("sjurygg-prefs-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let log = dir.join("log");
        for name in ["sjurygg-gtk", "sjurygg-qt"] {
            let p = dir.join(name);
            std::fs::write(
                &p,
                format!("#!/bin/sh\necho \"{name} $*\" >> '{}'\n", log.display()),
            )?;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755))?;
        }
        // Another test thread can fork while a script is open for writing; the child holds it until its exec, and
        // the start fails with ETXTBSY ("Text file busy"). Try again then.
        let start = |desktop: &str| {
            let mut r = open_prefs(desktop, std::slice::from_ref(&dir));
            for _ in 0..50 {
                if !r.as_ref().is_err_and(|e| e.contains("os error 26")) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
                r = open_prefs(desktop, std::slice::from_ref(&dir));
            }
            r
        };
        let r = (start("GNOME"), start("KDE"));
        let text = std::fs::read_to_string(&log);
        std::fs::remove_dir_all(&dir)?;
        assert_eq!(r, (Ok(()), Ok(())));
        assert_eq!(
            text?,
            "sjurygg-gtk --preferences\nsjurygg-qt --preferences\n"
        );
        Ok(())
    }

    fn row(id: &str, name: &str) -> DeviceRow {
        DeviceRow {
            id: id.into(),
            name: name.into(),
            protocol: "cast".into(),
            addresses: vec!["172.20.0.5".into()],
            playing: false,
        }
    }

    #[test]
    fn cli_001_all_subcommands_parse() {
        for args in [
            &["sjurygg", "devices", "--json"][..],
            &[
                "sjurygg", "cast", "a.mkv", "b.mkv", "--device", "TV", "--append",
            ],
            &["sjurygg", "cast", "a.mkv", "--replace"],
            &["sjurygg", "pause"],
            &["sjurygg", "resume", "--device", "TV"],
            &["sjurygg", "next"],
            &["sjurygg", "previous"],
            &["sjurygg", "stop"],
            &["sjurygg", "seek", "1:30"],
            &["sjurygg", "volume", "40"],
            &["sjurygg", "status", "--json"],
            &["sjurygg", "add-device", "172.20.0.5:8009"],
            &["sjurygg", "remove-device", "fcast:TV"],
            &["sjurygg", "prefs"],
        ] {
            assert!(Cli::try_parse_from(args).is_ok(), "{args:?}");
        }
        for args in [
            &["sjurygg", "cast"][..],
            &["sjurygg", "cast", "a.mkv", "--append", "--replace"],
            &["sjurygg", "volume", "101"],
        ] {
            assert!(Cli::try_parse_from(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn pick_device_by_id_name_or_only_one() {
        let one = [row("cast:1", "TV")];
        assert_eq!(pick_device(&one, None), Ok("cast:1".into()));
        let two = [row("cast:1", "TV"), row("fcast:Desk", "Desk")];
        assert!(pick_device(&two, None).is_err());
        assert_eq!(pick_device(&two, Some("Desk")), Ok("fcast:Desk".into()));
        assert_eq!(pick_device(&two, Some("cast:1")), Ok("cast:1".into()));
        assert!(pick_device(&two, Some("Kitchen")).is_err());
        let same = [row("cast:1", "TV"), row("cast:2", "TV")];
        assert!(pick_device(&same, Some("TV")).is_err());
        assert!(pick_device(&[], None).is_err());
    }

    #[test]
    fn path_to_uri_encodes() -> Result<(), String> {
        assert_eq!(
            path_to_uri(Path::new("/m/ep 01 ä%.mkv"))?,
            "file:///m/ep%2001%20%C3%A4%25.mkv"
        );
        let rel = path_to_uri(Path::new("x.mkv"))?;
        assert!(
            rel.starts_with("file:///") && rel.ends_with("/x.mkv"),
            "{rel}"
        );
        Ok(())
    }

    #[test]
    fn parse_time_forms() {
        assert_eq!(parse_time("90"), Some(90.0));
        assert_eq!(parse_time("12.5"), Some(12.5));
        assert_eq!(parse_time("1:30"), Some(90.0));
        assert_eq!(parse_time("1:02:03"), Some(3723.0));
        for bad in ["", "1:60", "-5", "a", "1:2:3:4", "inf", "NaN"] {
            assert_eq!(parse_time(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn cli_002_devices_json_parses() -> Result<(), serde_json::Error> {
        let text = serde_json::to_string(&[row("cast:1", "TV")])?;
        let v: serde_json::Value = serde_json::from_str(&text)?;
        assert_eq!(v[0]["id"], "cast:1");
        assert_eq!(v[0]["addresses"][0], "172.20.0.5");
        assert_eq!(v[0]["playing"], false);
        Ok(())
    }

    /// REQ-UI-040: the picker only for several devices, no `--device`, and a graphical session.
    #[test]
    fn ui_040_cast_target_rule() {
        let one = [row("cast:1", "TV")];
        let two = [row("cast:1", "TV"), row("cast:2", "Kitchen")];
        let dev = |id: &str| Ok(CastTo::Device(id.into()));
        assert_eq!(cast_target(&one, None, true), dev("cast:1"));
        assert_eq!(cast_target(&one, None, false), dev("cast:1"));
        assert_eq!(cast_target(&two, None, true), Ok(CastTo::Picker));
        assert!(
            cast_target(&two, None, false).is_err_and(|e| e.contains("several devices")),
            "no graphical session: the old error"
        );
        assert_eq!(cast_target(&two, Some("Kitchen"), true), dev("cast:2"));
        assert!(cast_target(&[], None, true).is_err_and(|e| e == "no device found"));
        assert!(cast_target(&[], None, false).is_err_and(|e| e == "no device found"));
    }

    #[test]
    fn ut_cst_021_cli_opens_dialog() {
        assert!(opens_dialog(&Error::AskUser, true, false));
        assert!(!opens_dialog(&Error::AskUser, false, false), "no display");
        assert!(!opens_dialog(&Error::AskUser, true, true), "--wait");
        assert!(!opens_dialog(
            &Error::UnknownDevice("x".into()),
            true,
            false
        ));
    }
}

/// IT-CLI-001: the CLI against a fake daemon on a private bus.
#[cfg(all(test, feature = "it"))]
mod it {
    use super::*;
    use std::io::BufRead;
    use std::sync::{Arc, Mutex};
    use zbus::OwnedObjectPath;

    type R = Result<(), Box<dyn std::error::Error>>;
    type Calls = Arc<Mutex<Vec<String>>>;

    struct FakeDaemon(Calls);

    #[zbus::interface(name = "io.github.wireless_cable.Sjurygg.Daemon1")]
    impl FakeDaemon {
        fn list_devices(&self) -> Vec<DeviceRow> {
            vec![DeviceRow {
                id: "cast:1".into(),
                name: "TV".into(),
                protocol: "cast".into(),
                addresses: vec!["172.20.0.5".into()],
                playing: true,
            }]
        }
        fn cast(
            &self,
            uris: Vec<String>,
            device_id: String,
            mode: String,
        ) -> Result<OwnedObjectPath, Error> {
            if mode == "ask" {
                return Err(Error::AskUser);
            }
            self.0
                .lock()
                .map_err(|_| Error::Unavailable("lock".into()))?
                .push(format!("cast {uris:?} {device_id} {mode}"));
            OwnedObjectPath::try_from(sjurygg_dbus::session_path(1)).map_err(Error::ZBus)
        }
        fn add_device(&self, address: String) -> String {
            format!("manual:{address}")
        }
        fn remove_device(&self, device_id: String) -> Result<(), Error> {
            if device_id == "cast:1" {
                return Err(Error::NotManual(device_id));
            }
            self.0
                .lock()
                .map_err(|_| Error::Unavailable("lock".into()))?
                .push(format!("remove {device_id}"));
            Ok(())
        }
    }

    struct FakeSession(Calls);

    #[zbus::interface(name = "io.github.wireless_cable.Sjurygg.Session1")]
    impl FakeSession {
        fn pause(&self) {
            if let Ok(mut c) = self.0.lock() {
                c.push("pause".into());
            }
        }
        fn set_volume(&self, level: f64) {
            if let Ok(mut c) = self.0.lock() {
                c.push(format!("volume {level}"));
            }
        }
        #[zbus(property)]
        fn device(&self) -> String {
            "cast:1".into()
        }
        #[zbus(property)]
        fn state(&self) -> String {
            "playing".into()
        }
        #[zbus(property)]
        fn position(&self) -> f64 {
            75.0
        }
        #[zbus(property)]
        fn duration(&self) -> f64 {
            600.0
        }
        #[zbus(property)]
        fn item(&self) -> String {
            "ep01.mkv".into()
        }
        #[zbus(property)]
        fn queue(&self) -> Vec<String> {
            vec!["ep01.mkv".into()]
        }
        #[zbus(property)]
        fn transcode(&self) -> bool {
            false
        }
    }

    struct Bus(std::process::Child);

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    async fn cli(conn: &Connection, args: &[&str]) -> Result<String, String> {
        cli_err(conn, args).await.0
    }

    /// The result with standard output, and standard error.
    async fn cli_err(conn: &Connection, args: &[&str]) -> (Result<String, String>, String) {
        let cli = match Cli::try_parse_from(std::iter::once("sjurygg").chain(args.iter().copied()))
        {
            Ok(c) => c,
            Err(e) => return (Err(e.to_string()), String::new()),
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        // No window from a test: the dialog and the picker would open on the screen of the user.
        let r = run(cli.cmd, conn, false, &mut out, &mut err).await;
        let err = String::from_utf8_lossy(&err).into_owned();
        (
            r.and_then(|()| String::from_utf8(out).map_err(|e| e.to_string())),
            err,
        )
    }

    fn private_bus() -> Result<(Bus, String), Box<dyn std::error::Error>> {
        let mut child = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .stdout(std::process::Stdio::piped())
            .spawn()?;
        let mut address = String::new();
        std::io::BufReader::new(child.stdout.take().ok_or("no stdout")?).read_line(&mut address)?;
        Ok((Bus(child), address.trim().to_owned()))
    }

    /// The daemon of `cast --wait`. Device `cast:err`: before the reply to `Cast`, it sends 300 other signals, then `Error` ItemFailed for
    /// `a.mkv` and goes on with `b.mkv`. Then it removes the session object. Device `cast:ok`: it sets the state to
    /// `stopped`. Device `cast:gone`: the daemon leaves the bus.
    struct WaitDaemon;

    #[zbus::interface(name = "io.github.wireless_cable.Sjurygg.Daemon1")]
    impl WaitDaemon {
        fn list_devices(&self) -> Vec<DeviceRow> {
            ["err", "ok", "gone"]
                .map(|n| DeviceRow {
                    id: format!("cast:{n}"),
                    name: format!("TV {n}"),
                    protocol: "cast".into(),
                    addresses: vec![],
                    playing: false,
                })
                .into()
        }
        async fn cast(
            &self,
            _uris: Vec<String>,
            device_id: String,
            _mode: String,
            #[zbus(connection)] conn: &Connection,
        ) -> Result<OwnedObjectPath, Error> {
            let path = sjurygg_dbus::session_path(1);
            let zerr = |e: zbus::Error| Error::ZBus(e);
            if device_id == "cast:err" {
                // More signals than the match-rule queue holds, before the reply.
                for _ in 0..300 {
                    conn.emit_signal(None::<()>, path.as_str(), SESSION_INTERFACE, "Noise", &())
                        .await
                        .map_err(zerr)?;
                }
                let args = vec!["a.mkv", "LOAD_FAILED"];
                conn.emit_signal(
                    None::<()>,
                    path.as_str(),
                    SESSION_INTERFACE,
                    "Error",
                    &("ItemFailed", args),
                )
                .await
                .map_err(zerr)?;
                let iface = conn
                    .object_server()
                    .interface::<_, WaitSession>(path.as_str())
                    .await
                    .map_err(zerr)?;
                iface.get_mut().await.1 = "b.mkv".into();
                iface
                    .get()
                    .await
                    .item_changed(iface.signal_emitter())
                    .await
                    .map_err(zerr)?;
            }
            let (conn, at) = (conn.clone(), path.clone());
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                if device_id == "cast:gone" && conn.is_bus() {
                    let _ = conn.release_name(sjurygg_dbus::APP_ID).await;
                } else if device_id == "cast:gone" {
                    // A peer connection (Windows): the daemon ends, so the connection closes.
                    let _ = conn.close().await;
                } else if device_id == "cast:err" {
                    let _ = conn
                        .object_server()
                        .remove::<WaitSession, _>(at.as_str())
                        .await;
                } else if let Ok(iface) = conn
                    .object_server()
                    .interface::<_, WaitSession>(at.as_str())
                    .await
                {
                    iface.get_mut().await.0 = "stopped".into();
                    let _ = iface
                        .get()
                        .await
                        .state_changed(iface.signal_emitter())
                        .await;
                }
            });
            OwnedObjectPath::try_from(path).map_err(Error::ZBus)
        }
    }

    /// State and item.
    struct WaitSession(String, String);

    #[zbus::interface(name = "io.github.wireless_cable.Sjurygg.Session1")]
    impl WaitSession {
        #[zbus(property)]
        fn state(&self) -> String {
            self.0.clone()
        }
        #[zbus(property)]
        fn item(&self) -> String {
            self.1.clone()
        }
        #[zbus(property)]
        fn queue(&self) -> Vec<String> {
            vec!["a.mkv".into(), "b.mkv".into()]
        }
    }

    /// REQ-CLI-001: `cast --wait` shows the error of the session on standard error (also an error that comes
    /// before the reply to `Cast`), returns at the end, and fails when the session had an error.
    #[tokio::test]
    async fn it_cli_001_cast_wait() -> R {
        for device in ["TV err", "TV ok", "TV gone"] {
            let (_bus, address) = private_bus()?;
            let _daemon = zbus::connection::Builder::address(address.as_str())
                .serve_at(DAEMON_PATH, WaitDaemon)
                .serve_at(DAEMON_PATH, fdo::ObjectManager)
                .serve_at(
                    sjurygg_dbus::session_path(1).as_str(),
                    WaitSession("playing".into(), "a.mkv".into()),
                )
                .name(sjurygg_dbus::APP_ID)
                .build()
                .await?;
            let conn = zbus::connection::Builder::address(address.as_str())
                .build()
                .await?;
            let args = [
                "cast",
                "/m/a.mkv",
                "--device",
                device,
                "--replace",
                "--wait",
            ];
            let run = cli_err(&conn, &args);
            let (r, err) = tokio::time::timeout(std::time::Duration::from_secs(5), run).await?;
            if device == "TV gone" {
                assert!(
                    r.as_ref().is_err_and(|e| e.contains("left the bus")),
                    "{r:?}"
                );
            } else if device == "TV err" {
                assert!(r.as_ref().is_err_and(|e| e.contains("1 error")), "{r:?}");
                assert!(
                    err.contains("a.mkv") && err.contains("LOAD_FAILED"),
                    "{err}"
                );
                assert!(
                    err.contains("sjurygg continues with the next item."),
                    "{err}"
                );
            } else {
                assert_eq!(r, Ok(String::new()), "{err}");
                assert_eq!(err, "");
            }
        }
        Ok(())
    }

    /// REQ-CLI-001 over a peer connection (the Windows transport): `cast --wait` returns at the end, and fails when
    /// the connection closes before the end.
    #[tokio::test]
    async fn it_cli_001_cast_wait_peer() -> R {
        for device in ["TV ok", "TV gone"] {
            let (a, b) = tokio::io::duplex(4096);
            let daemon = async {
                sjurygg_dbus::peer::server(a)?
                    .serve_at(DAEMON_PATH, WaitDaemon)
                    .serve_at(DAEMON_PATH, fdo::ObjectManager)
                    .serve_at(
                        sjurygg_dbus::session_path(1).as_str(),
                        WaitSession("playing".into(), "a.mkv".into()),
                    )
                    .build()
                    .await
            };
            let (_daemon, conn) = tokio::try_join!(daemon, sjurygg_dbus::peer::client(b))?;
            let args = [
                "cast",
                "/m/a.mkv",
                "--device",
                device,
                "--replace",
                "--wait",
            ];
            let run = cli_err(&conn, &args);
            let (r, err) = tokio::time::timeout(std::time::Duration::from_secs(5), run).await?;
            if device == "TV gone" {
                assert!(
                    r.as_ref()
                        .is_err_and(|e| e.contains("connection to sjuryggd closed")),
                    "{r:?}"
                );
            } else {
                assert_eq!(r, Ok(String::new()), "{err}");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn it_cli_001_against_fake_daemon() -> R {
        let mut child = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .stdout(std::process::Stdio::piped())
            .spawn()?;
        let mut address = String::new();
        std::io::BufReader::new(child.stdout.take().ok_or("no stdout")?).read_line(&mut address)?;
        let _bus = Bus(child);
        let calls = Calls::default();
        let _daemon = zbus::connection::Builder::address(address.trim())
            .serve_at(DAEMON_PATH, FakeDaemon(calls.clone()))
            .serve_at(DAEMON_PATH, fdo::ObjectManager)
            .serve_at(
                sjurygg_dbus::session_path(1).as_str(),
                FakeSession(calls.clone()),
            )
            .name(sjurygg_dbus::APP_ID)
            .build()
            .await?;
        let conn = zbus::connection::Builder::address(address.trim())
            .build()
            .await?;

        let v: serde_json::Value =
            serde_json::from_str(&cli(&conn, &["devices", "--json"]).await?)?;
        assert_eq!(v[0]["name"], "TV");
        assert_eq!(
            cli(&conn, &["devices"]).await?,
            "TV\tcast, playing\tcast:1\n"
        );
        assert_eq!(
            cli(&conn, &["add-device", "tv.lan"]).await?,
            "manual:tv.lan\n"
        );
        assert_eq!(cli(&conn, &["remove-device", "fcast:TV"]).await?, "");
        let r = cli(&conn, &["remove-device", "cast:1"]).await;
        assert!(
            r.as_ref().is_err_and(|e| e.contains("is not stored")),
            "{r:?}"
        );
        let r = cli(&conn, &["cast", "/m/a b.mkv"]).await;
        assert!(r.as_ref().is_err_and(|e| e.contains("--append")), "{r:?}");
        cli(
            &conn,
            &["cast", "/m/a b.mkv", "--device", "TV", "--replace"],
        )
        .await?;
        let v: serde_json::Value = serde_json::from_str(&cli(&conn, &["status", "--json"]).await?)?;
        assert_eq!(
            (v[0]["device"].as_str(), v[0]["position"].as_f64()),
            (Some("cast:1"), Some(75.0))
        );
        assert_eq!(
            cli(&conn, &["status"]).await?,
            "cast:1: playing 1:15/10:00 ep01.mkv\n"
        );
        cli(&conn, &["pause", "--device", "TV"]).await?;
        cli(&conn, &["volume", "40"]).await?;
        assert!(cli(&conn, &["pause", "--device", "Kitchen"]).await.is_err());
        let calls = calls.lock().map_err(|_| "lock")?.clone();
        assert_eq!(
            calls,
            vec![
                "remove fcast:TV".to_string(),
                "cast [\"file:///m/a%20b.mkv\"] cast:1 replace".into(),
                "pause".into(),
                "volume 0.4".into()
            ]
        );
        Ok(())
    }
}
