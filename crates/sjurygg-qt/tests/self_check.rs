//! The Qt windows against a fake daemon on a private bus, without a screen (`offscreen`). Each window prints the values
//! that it shows (`--self-check`). A QML warning on stderr fails the test: a binding to a property name that the Rust
//! object does not have gives one. IT-UI-011: the player window. IT-SET-001: the preferences window. IT-CST-021: the
//! queue dialog alone.
#![cfg(feature = "it")]

use std::collections::HashMap;
use std::io::BufRead;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sjurygg_dbus::{DeviceRow, keys};
use zbus::fdo;
use zbus::object_server::SignalEmitter;
use zbus::{OwnedObjectPath, OwnedVariant, Variant};

type R = Result<(), Box<dyn std::error::Error>>;

const DAEMON_PATH: &str = "/io/github/wireless_cable/Sjurygg";

/// B3: a device name and a title with markup and "&". The window shows them as they are.
const HOSTILE: &str = "<b>x</b> & y";

/// The calls that change something, in the order the fake daemon got them.
type Calls = Arc<Mutex<Vec<String>>>;

struct FakeDaemon {
    calls: Calls,
    devices: Vec<DeviceRow>,
    /// `SetSetting` gives an error.
    refuse: bool,
}

fn device(id: &str, name: &str, address: &str) -> DeviceRow {
    DeviceRow {
        id: id.into(),
        name: name.into(),
        protocol: "fcast".into(),
        addresses: vec![address.into()],
        playing: false,
    }
}

fn record(calls: &Calls, call: String) {
    if let Ok(mut c) = calls.lock() {
        c.push(call);
    }
}

#[zbus::interface(name = "io.github.wireless_cable.Sjurygg.Daemon1")]
impl FakeDaemon {
    #[zbus(signal)]
    async fn devices_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    fn list_devices(&self) -> Vec<DeviceRow> {
        self.devices.clone()
    }

    async fn remove_device(
        &mut self,
        id: String,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        self.devices.retain(|d| d.id != id);
        record(&self.calls, format!("RemoveDevice {id}"));
        Ok(Self::devices_changed(&em).await?)
    }

    fn get_settings(&self) -> HashMap<String, OwnedVariant> {
        let v = |v: Variant<'_>| OwnedVariant::try_from(v).unwrap_or_else(|_| unreachable!());
        HashMap::from([
            (keys::ALREADY_PLAYING.into(), v(Variant::from("ask"))),
            (keys::OPEN_WINDOW.into(), v(Variant::from(false))),
            (keys::IMAGE_ADVANCE.into(), v(Variant::from(8u32))),
            (keys::IMAGE_TRANSITION.into(), v(Variant::from("wipe"))),
            (keys::GPU.into(), v(Variant::from("cpu_only"))),
            (keys::BURN_IN.into(), v(Variant::from(true))),
            (keys::PORT.into(), v(Variant::from(48123u16))),
        ])
    }

    fn get_device_limits(&self) -> HashMap<String, (u32, u64)> {
        HashMap::from([("cast:1".into(), (1080, 8_000_000))])
    }

    /// Each stored setting also brings an announce of a new device, whose name sorts first.
    async fn set_setting(
        &mut self,
        key: String,
        value: Variant<'_>,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let text = match value {
            Variant::Bool(b) => b.to_string(),
            Variant::Str(s) => s.to_string(),
            v => format!("{v:?}"),
        };
        record(&self.calls, format!("SetSetting {key}={text}"));
        if self.refuse {
            return Err(fdo::Error::InvalidArgs("refused".into()));
        }
        self.devices.push(device("fcast:new", "!", "172.20.0.66"));
        Ok(Self::devices_changed(&em).await?)
    }

    fn cast(&self, uris: Vec<String>, device_id: String, mode: String) -> OwnedObjectPath {
        record(
            &self.calls,
            format!("Cast {} {device_id} {mode}", uris.join(" ")),
        );
        OwnedObjectPath::try_from(sjurygg_dbus::session_path(2)).unwrap_or_else(|_| unreachable!())
    }
}

struct FakeSession;

#[zbus::interface(name = "io.github.wireless_cable.Sjurygg.Session1")]
impl FakeSession {
    #[zbus(property)]
    fn device(&self) -> String {
        "cast:1".into()
    }
    #[zbus(property)]
    fn state(&self) -> String {
        "paused".into()
    }
    #[zbus(property)]
    fn position(&self) -> f64 {
        751.0
    }
    #[zbus(property)]
    fn duration(&self) -> f64 {
        6302.0
    }
    #[zbus(property)]
    fn item(&self) -> String {
        HOSTILE.into()
    }
    #[zbus(property)]
    fn queue(&self) -> Vec<String> {
        vec![HOSTILE.into(), "ep02.mkv".into(), "ep03.mkv".into()]
    }
    #[zbus(property)]
    fn text_tracks(&self) -> Vec<(String, String)> {
        vec![("1".into(), "ep01.de.srt".into())]
    }
    #[zbus(property)]
    fn transcode(&self) -> bool {
        true
    }
}

/// The private bus; it goes at the end of the test.
struct Bus(Child);

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A bus with `tests/a11y/session.conf`, which has no service folder: no call starts the installed sjuryggd (D-Bus
/// activation).
fn private_bus() -> Result<(Bus, String), Box<dyn std::error::Error>> {
    let conf = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/a11y/session.conf");
    let mut child = Command::new("dbus-daemon")
        .arg(format!("--config-file={conf}"))
        .args(["--nofork", "--print-address"])
        .stdout(Stdio::piped())
        .spawn()?;
    let mut address = String::new();
    std::io::BufReader::new(child.stdout.take().ok_or("no stdout")?).read_line(&mut address)?;
    Ok((Bus(child), address.trim().to_owned()))
}

/// The private bus with the fake daemon and one session of `cast:1`. The connection serves while it is open.
async fn fake_daemon(
    refuse: bool,
) -> Result<(Bus, String, zbus::Connection, Calls), Box<dyn std::error::Error>> {
    let devices = vec![
        device("cast:1", HOSTILE, "172.20.0.5"),
        device("manual:self-check.invalid", "Office", "172.20.0.9"),
    ];
    fake_daemon_with(refuse, devices).await
}

async fn fake_daemon_with(
    refuse: bool,
    devices: Vec<DeviceRow>,
) -> Result<(Bus, String, zbus::Connection, Calls), Box<dyn std::error::Error>> {
    let (bus, address) = private_bus()?;
    let calls = Calls::default();
    let daemon = zbus::connection::Builder::address(address.as_str())
        .serve_at(
            DAEMON_PATH,
            FakeDaemon {
                calls: calls.clone(),
                devices,
                refuse,
            },
        )
        .serve_at(DAEMON_PATH, fdo::ObjectManager)
        .serve_at(sjurygg_dbus::session_path(1).as_str(), FakeSession)
        .name(sjurygg_dbus::APP_ID)
        .build()
        .await?;
    // Control: the bus cannot start a real sjuryggd.
    let conn = zbus::connection::Builder::address(address.as_str())
        .build()
        .await?;
    let activatable = fdo::DBusProxy::new(&conn)
        .await?
        .list_activatable_names()
        .await?;
    assert!(
        !activatable
            .iter()
            .any(|n| n.as_str().starts_with(sjurygg_dbus::APP_ID)),
        "{activatable:?}"
    );
    Ok((bus, address, daemon, calls))
}

/// Runs `sjurygg-qt ARGS` on the bus. Returns the exit status, stdout and stderr. A QML warning fails the test.
async fn run_qt(
    address: &str,
    args: &[&str],
) -> Result<(std::process::ExitStatus, String, String), Box<dyn std::error::Error>> {
    // stdout and stderr go to files: after a timeout, the test shows stderr. Each run has its own files.
    static RUN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = RUN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
    let (log, out) = (
        dir.join(format!("qt-{}-{n}.err", std::process::id())),
        dir.join(format!("qt-{}-{n}.out", std::process::id())),
    );
    let run = tokio::process::Command::new(env!("CARGO_BIN_EXE_sjurygg-qt"))
        .args(args)
        .env("DBUS_SESSION_BUS_ADDRESS", address)
        .env("QT_QPA_PLATFORM", "offscreen")
        .env("QT_QUICK_CONTROLS_STYLE", "org.kde.desktop")
        .env("LANGUAGE", "C")
        .env("LC_ALL", "C.UTF-8")
        .stdout(std::fs::File::create(&out)?)
        .stderr(std::fs::File::create(&log)?)
        .kill_on_drop(true)
        .status();
    let status = tokio::time::timeout(Duration::from_secs(60), run)
        .await
        .map_err(|_| {
            format!(
                "{args:?}: no end in 60 s:\n{}",
                std::fs::read_to_string(&log).unwrap_or_default()
            )
        })??;
    let (out, err) = (
        std::fs::read_to_string(&out)?,
        std::fs::read_to_string(&log)?,
    );
    for line in err.lines() {
        assert!(
            !line.contains("qrc:/") && !line.contains("Error:"),
            "QML warning: {line}\n{err}"
        );
    }
    Ok((status, out, err))
}

/// Runs `sjurygg-qt --self-check ARGS` on the bus; it must end with exit code 0. Returns stdout and the values of the
/// `check` line.
async fn self_check(
    address: &str,
    args: &[&str],
) -> Result<(String, serde_json::Value, String), Box<dyn std::error::Error>> {
    let all: Vec<&str> = ["--self-check"].iter().chain(args).copied().collect();
    let (status, out, err) = run_qt(address, &all).await?;
    assert!(status.success(), "{args:?}: {status}\n{err}");
    let json = err_line(&err, "qml: check ")?;
    Ok((out, json, err))
}

/// The JSON after `prefix` on a line of stderr.
fn err_line(err: &str, prefix: &str) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let json = err
        .lines()
        .find_map(|l| l.strip_prefix(prefix))
        .ok_or_else(|| format!("no line {prefix:?}:\n{err}"))?;
    Ok(serde_json::from_str(json)?)
}

fn calls(c: &Calls) -> Vec<String> {
    c.lock().map(|c| c.clone()).unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn it_ui_011_window_shows_the_session() -> R {
    let (_bus, address, _daemon, _) = fake_daemon(false).await?;
    let (_, v, _) = self_check(&address, &["--player", "cast:1"]).await?;
    let want = serde_json::json!({
        "window": format!("sjurygg — {HOSTILE}"),
        "device": HOSTILE,
        "title": HOSTILE,
        "transcode": "Converting for this TV",
        "position": "00:12:31",
        "duration": "01:45:02",
        "play": "Resume",
        "stopEnabled": true,
        "subtitle": "Off",
        "subtitleCount": 2,
        "queue": "Queue · 3",
        "queueRows": 3
    });
    assert_eq!(v, want);
    Ok(())
}

/// The preferences window shows the values of the daemon and the device limits. A toggle sends `SetSetting`.
/// The Remove dialog removes the device that it names, also when the rows move while it is open.
#[tokio::test(flavor = "multi_thread")]
async fn it_set_001_qt_preferences() -> R {
    let (_bus, address, _daemon, c) = fake_daemon(false).await?;
    let (_, v, err) = self_check(&address, &["--preferences"]).await?;
    let want = serde_json::json!({
        "window": "Preferences",
        "openWindow": false,
        "alreadyPlaying": "Ask",
        "images": "After some seconds",
        "imageSeconds": true,
        "imageTransition": "Wipe",
        "transitionEnabled": true,
        "gpu": "CPU only",
        "burnIn": true,
        "port": "48123",
        "devices": [HOSTILE, "Office"],
        "subtitles": ["max 1080p · max 8 Mbit/s", "172.20.0.9 · No limit"],
        "banner": false
    });
    assert_eq!(v, want);
    // The Remove dialog of "Office" was open while a new device moved its row: "Office" goes.
    assert_eq!(err_line(&err, "qml: check-remove ")?, "Remove Office?");
    assert_eq!(
        calls(&c),
        [
            "SetSetting open_window=true",
            "RemoveDevice manual:self-check.invalid"
        ]
    );
    // REQ-SET-004: "Manually" turns the transition off.
    assert_eq!(
        err_line(&err, "qml: check-manual ")?,
        serde_json::json!({"imageSeconds": false, "transitionEnabled": false})
    );
    // REQ-L10N-010: the device rows are Tab stops, and an open row has its controls in the Tab order.
    let tabs = err_line(&err, "qml: check-tabs ")?;
    assert_eq!(
        tabs,
        serde_json::json!([
            "Open player window when casting",
            "alreadyPlayingBox",
            "imagesBox",
            "8",
            "transitionBox",
            "gpuBox",
            "Burn in picture subtitles",
            "device 0",
            "device 1",
            "height 1",
            "0",
            "Remove this device",
            "addField",
            "48123",
            "Open player window when casting",
            "alreadyPlayingBox"
        ])
    );
    Ok(())
}

/// The self-check of the preferences changes nothing on a daemon with other devices than the fake one, and ends with
/// an error: `--self-check` in the session of a user must not remove a device.
#[tokio::test(flavor = "multi_thread")]
async fn it_set_001_self_check_needs_the_fake_devices() -> R {
    // The window sorts by name: "Office" and "Studio" are the second device.
    let first = || device("cast:1", "Attic", "172.20.0.5");
    let office = || device("manual:172.20.0.9", "Office", "172.20.0.9");
    let renamed = || device("manual:self-check.invalid", "Studio", "172.20.0.9");
    for devices in [
        vec![first()],
        vec![first(), office()],
        vec![
            first(),
            office(),
            device("fcast:2", "Workshop", "172.20.0.6"),
        ],
        vec![first(), renamed()],
    ] {
        let (_bus, address, _daemon, c) = fake_daemon_with(false, devices).await?;
        let (status, _, err) = run_qt(&address, &["--self-check", "--preferences"]).await?;
        assert_eq!(calls(&c), Vec::<String>::new());
        assert_eq!(status.code(), Some(1), "{err}");
        assert!(err.contains("qml: check-failed: not the fake"), "{err}");
    }
    Ok(())
}

/// `--print-choice`: the dialog text, the word on stdout, and "Remember my choice" in the setting. `-- FILES`: the
/// cast with the choice.
#[tokio::test(flavor = "multi_thread")]
async fn it_cst_021_qt_queue_dialog() -> R {
    let (_bus, address, _daemon, c) = fake_daemon(false).await?;
    let (out, v, _) = self_check(
        &address,
        &["--ask-queue", "--device", "cast:1", "--print-choice"],
    )
    .await?;
    let want = serde_json::json!({
        "heading": format!("{HOSTILE} is playing"),
        "body": format!("{HOSTILE} is on the TV. What should happen with the new file?"),
        "add": true,
        "remember": true,
        "send": "Send",
        // Add, then Replace; Remember, then Send; Send, then Cancel (the button order of KDE).
        "tabs": ["Add to the queue", "Replace and play now", "Send", "Cancel"]
    });
    assert_eq!(v, want);
    assert_eq!(out, "append\n");
    assert_eq!(calls(&c), ["SetSetting already_playing=append"]);

    let (out, v, _) = self_check(
        &address,
        &[
            "--ask-queue",
            "--device",
            "cast:1",
            "--",
            "/tmp/a b.mkv",
            "file:///c.mkv",
        ],
    )
    .await?;
    assert_eq!(
        v["body"],
        format!("{HOSTILE} is on the TV. What should happen with the 2 new files?")
    );
    assert_eq!(out, "");
    assert_eq!(
        calls(&c)[1..],
        [
            "Cast file:///tmp/a%20b.mkv file:///c.mkv cast:1 append",
            "SetSetting already_playing=append"
        ]
    );
    Ok(())
}

/// The rest of the `--print-choice` contract (REQ-WEB-060): Cancel gives `cancel`; a refused setting keeps the word
/// and shows the error; no daemon gives no word and exit code 1; wrong arguments give exit code 2.
#[tokio::test(flavor = "multi_thread")]
async fn it_web_060_qt_print_choice_contract() -> R {
    const PRINT: [&str; 4] = ["--ask-queue", "--device", "cast:1", "--print-choice"];
    let (_bus, address, _daemon, c) = fake_daemon(false).await?;
    let args: Vec<&str> = ["--self-check-cancel"]
        .iter()
        .chain(&PRINT)
        .copied()
        .collect();
    let (status, out, err) = run_qt(&address, &args).await?;
    assert!(status.success(), "{status}\n{err}");
    assert_eq!(out, "cancel\n");
    assert_eq!(calls(&c), Vec::<String>::new());

    let (_bus, address, _daemon, c) = fake_daemon(true).await?;
    let args: Vec<&str> = ["--self-check"].iter().chain(&PRINT).copied().collect();
    let (status, out, err) = run_qt(&address, &args).await?;
    assert!(status.success(), "{status}\n{err}");
    assert_eq!(out, "append\n");
    assert_eq!(calls(&c), ["SetSetting already_playing=append"]);
    assert!(err.contains("qml: check-error "), "{err}");

    // A bus with no daemon: the call fails at once (no D-Bus activation on this bus).
    let (_bus, address) = private_bus()?;
    let (status, out, err) = run_qt(&address, &args).await?;
    assert_eq!(status.code(), Some(1), "{err}");
    assert_eq!(out, "");
    assert!(err.contains("qml: check-error "), "{err}");

    let (status, out, _) = run_qt(
        &address,
        &[
            "--ask-queue",
            "--device",
            "cast:1",
            "--print-choice",
            "/a.mkv",
        ],
    )
    .await?;
    assert_eq!((status.code(), out.as_str()), (Some(2), ""));
    Ok(())
}
