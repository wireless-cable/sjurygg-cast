//! The windows of KDE Plasma: `sjurygg-qt --player [[--] DEVICE-ID]` (REQ-UI-011, mockup 7), `--preferences`
//! (REQ-SET-001, mockup 8 part B) and `--ask-queue` (REQ-CST-021, REQ-WEB-060, mockup 3). The command lines are the
//! same as those of `sjurygg-gtk`. A library with a small `main.rs`, so that the `it` test links the cxx-qt code too.

// The bridge macro makes `unsafe extern "C++"` blocks; no other module of this crate uses `unsafe`.
#[allow(unsafe_code)]
mod bridge;
pub mod player;
pub mod prefs;
pub mod queue;

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use cxx_qt_lib::{QGuiApplication, QQmlApplicationEngine, QString, QUrl};
use sjurygg_ui_model::queue::Ask;

const DOMAIN: &str = sjurygg_dbus::TEXT_DOMAIN;
const USAGE: &str = "usage: sjurygg-qt --player [[--] DEVICE-ID]\n       sjurygg-qt --preferences\n       \
                     sjurygg-qt --ask-queue --device DEVICE-ID -- FILE...\n       \
                     sjurygg-qt --ask-queue --device DEVICE-ID --print-choice";

/// The device of the command line, for `Player.start`.
static DEVICE: OnceLock<String> = OnceLock::new();

/// The hidden first argument `--self-check`: the window prints the values that it shows, then ends (`it` test).
static SELF_CHECK: AtomicBool = AtomicBool::new(false);
/// `--self-check-cancel` instead: the self-check of the queue dialog presses Cancel.
static SELF_CHECK_CANCEL: AtomicBool = AtomicBool::new(false);

/// The window loaded: the `start` of its object ran. False when QML failed, for example without Kirigami.
static LOADED: AtomicBool = AtomicBool::new(false);

fn tr(s: &str) -> String {
    gettextrs::dgettext(DOMAIN, s)
}

#[derive(Debug, PartialEq, Eq)]
enum Mode {
    /// The player window, with the session of the device when it has one.
    Player(Option<String>),
    Preferences,
    /// The dialog of mockup 3 alone.
    Ask(Ask),
}

/// The mode of the command line. A device ID never starts with `-` unless it comes after `--`.
fn parse(args: &[String]) -> Result<Mode, String> {
    match args.split_first() {
        Some((first, rest)) if first == "--player" => match rest {
            [] => Ok(Mode::Player(None)),
            [d] if !d.starts_with('-') => Ok(Mode::Player(Some(d.clone()))),
            [dd, d] if dd == "--" => Ok(Mode::Player(Some(d.clone()))),
            _ => Err(USAGE.into()),
        },
        Some((first, [])) if first == "--preferences" => Ok(Mode::Preferences),
        Some((first, rest)) if first == "--ask-queue" => sjurygg_ui_model::queue::parse(rest)
            .map(Mode::Ask)
            .ok_or_else(|| USAGE.into()),
        _ => Err(USAGE.into()),
    }
}

/// `%U` gives URIs, `%F` and the CLI give paths: a `file://` URI of both, as GIO makes in `sjurygg-gtk`. An argument
/// with a URI scheme stays as it is. The daemon checks each URI (trust boundary B1).
fn to_uris(files: &[String]) -> Vec<String> {
    let scheme = |s: &str| {
        s.len() > 1
            && s.starts_with(|c: char| c.is_ascii_alphabetic())
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    };
    files
        .iter()
        .map(|a| {
            if a.split_once(':').is_some_and(|(s, _)| scheme(s)) {
                return a.clone();
            }
            let path = std::path::absolute(a).unwrap_or_else(|_| a.into());
            let url = QUrl::from_local_file(&QString::from(&path.to_string_lossy().into_owned()));
            String::from_utf8_lossy(url.to_encoded().as_slice()).into_owned()
        })
        .collect()
}

/// The program: `main.rs` calls it.
pub fn main() -> std::process::ExitCode {
    let mut args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    if args == ["--version"] {
        println!("sjurygg-qt {}", sjurygg_dbus::VERSION);
        return std::process::ExitCode::SUCCESS;
    }
    if args
        .first()
        .is_some_and(|a| a == "--self-check" || a == "--self-check-cancel")
    {
        SELF_CHECK_CANCEL.store(args.remove(0) == "--self-check-cancel", Ordering::Relaxed);
        SELF_CHECK.store(true, Ordering::Relaxed);
    }
    let mode = match parse(&args) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("sjurygg-qt: {e}");
            return std::process::ExitCode::from(2);
        }
    };
    // The QML file and the bus name of the one window of its kind. The dialog has no bus name: each caller gets its
    // own dialog, as with `sjurygg-gtk`.
    let (qml, bus) = match &mode {
        Mode::Player(device) => {
            let _ = DEVICE.set(device.clone().unwrap_or_default());
            ("Main.qml", Some(player::BUS_NAME))
        }
        Mode::Preferences => ("PrefsWindow.qml", Some(prefs::BUS_NAME)),
        Mode::Ask(ask) => {
            let ask = match ask.clone() {
                Ask::Cast { device, files } => Ask::Cast {
                    device,
                    files: to_uris(&files),
                },
                print => print,
            };
            if let Ok(mut m) = queue::MODE.lock() {
                *m = Some(ask);
            }
            ("QueueWindow.qml", None)
        }
    };
    // Translations: errors here only leave the English text. Qt sets the locale when the application starts.
    let _ = gettextrs::bindtextdomain(DOMAIN, sjurygg_dbus::locale_dir());
    let _ = gettextrs::bind_textdomain_codeset(DOMAIN, "UTF-8");
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("sjurygg-qt: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    // A second start gives its device to the open window and stops. Without a bus, the window starts and shows
    // that sjurygg does not answer.
    let instance = match bus {
        Some(name) => match rt.block_on(player::single_instance(
            name,
            DEVICE.get().map_or("", String::as_str),
        )) {
            Ok(Some(conn)) => Some(conn),
            Ok(None) => return std::process::ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("sjurygg-qt: {name}: {e}");
                None
            }
        },
        None => None,
    };
    let _ = player::RUNTIME.set(rt);
    // The Qt thread runs in the context of the runtime until the end of `main`, also while Qt drops the window
    // objects. zbus spawns a task when the last copy of a proxy with a signal subscription goes (it removes the match
    // rule): without a runtime, that panics, and a panic in a cxx-qt destructor aborts the program.
    let _runtime = player::RUNTIME.get().map(|rt| rt.enter());
    let mut app = QGuiApplication::new();
    let mut engine = QQmlApplicationEngine::new();
    if let Some(engine) = engine.as_mut() {
        engine.load(&QUrl::from(
            format!("qrc:/qt/qml/io/github/wireless_cable/Sjurygg/qml/{qml}").as_str(),
        ));
    }
    // Without the window (QML failed, for example without Kirigami or qqc2-desktop-style), end at once: the bus name
    // goes, and the user sees the error of a failed start.
    if !LOADED.load(Ordering::Relaxed) {
        eprintln!(
            "sjurygg-qt: the window did not load. Install Kirigami 6 and qqc2-desktop-style."
        );
        return std::process::ExitCode::FAILURE;
    }
    let code = app.as_mut().map(|a| a.exec());
    drop(instance);
    if matches!(mode, Mode::Ask(_)) {
        // `--print-choice`: stdout holds only the word. The exit status is 1 when the daemon did not answer, or the
        // cast failed.
        let outcome = queue::OUTCOME.lock().map(|o| *o).unwrap_or_default();
        if let Some(word) = outcome.word {
            println!("{word}");
        }
        if outcome.failed {
            return std::process::ExitCode::FAILURE;
        }
    }
    match code {
        Some(0) => std::process::ExitCode::SUCCESS,
        _ => std::process::ExitCode::FAILURE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    /// The files of the crate folder and its subfolders, without the `target` folder.
    fn crate_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                if !path.ends_with("target") {
                    crate_files(&path, out);
                }
            } else {
                out.push(path);
            }
        }
    }

    /// ARCHITECTURE rule 6: no file of this crate has a hand-written unsafe block, function, impl or trait. Only
    /// `bridge.rs` has `unsafe extern` blocks: the input of the cxx-qt bridge macro. One line lifts the `unsafe_code`
    /// lint, for `mod bridge`. The crate has no C or C++ file of its own.
    #[test]
    fn only_the_bridge_macro_has_unsafe() {
        // Built from parts, so that this test does not find its own text. Spaces are removed before the search.
        let word = ["un", "safe"].concat();
        let banned: Vec<String> = ["{", "fn", "impl", "trait"]
            .iter()
            .map(|t| format!("{word}{t}"))
            .collect();
        let extern_block = format!("{word}extern");
        let lifts = [format!("allow({word}_code"), format!("expect({word}_code")];
        let mut files = Vec::new();
        crate_files(std::path::Path::new(env!("CARGO_MANIFEST_DIR")), &mut files);
        let (mut externs, mut lifted) = (0, Vec::new());
        for path in &files {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default();
            assert!(
                !matches!(ext, "c" | "cc" | "cpp" | "cxx" | "h" | "hh" | "hpp"),
                "{}: C or C++ code of its own",
                path.display()
            );
            if ext != "rs" {
                continue;
            }
            let text = std::fs::read_to_string(path).unwrap_or_default();
            let bridge = path.ends_with("src/bridge.rs");
            for (n, line) in text.lines().enumerate() {
                let code: String = line
                    .split("//")
                    .next()
                    .unwrap_or_default()
                    .split_whitespace()
                    .collect();
                let at = format!("{}:{}: {line}", path.display(), n + 1);
                assert!(!banned.iter().any(|b| code.contains(b.as_str())), "{at}");
                if code.contains(&extern_block) {
                    assert!(bridge, "{at}");
                    externs += 1;
                }
                if lifts.iter().any(|l| code.contains(l.as_str())) {
                    lifted.push(at);
                }
            }
        }
        // Controls: the search found the macro input and the one lift in lib.rs.
        assert!(externs > 0, "no {extern_block} in src/bridge.rs: {files:?}");
        assert_eq!(lifted.len(), 1, "{lifted:?}");
        assert!(lifted[0].contains("src/lib.rs:"), "{lifted:?}");
    }

    /// B3: a QML text that shows data of the daemon (device names, titles, track labels, errors) is plain text. Each
    /// `text:` line with such data has `textFormat: Text.PlainText` in the same object.
    #[test]
    fn daemon_text_is_plain() {
        let files = [
            ("Main.qml", include_str!("../qml/Main.qml")),
            ("PrefsWindow.qml", include_str!("../qml/PrefsWindow.qml")),
            ("QueueWindow.qml", include_str!("../qml/QueueWindow.qml")),
        ];
        let data = [
            "player.error",
            "player.title",
            "modelData",
            "player.devices",
            "player.subtitles",
            "player.queue[",
            "player.firewall",
            "prefs.device",
            "removeDialog.deviceName",
            "dialog.heading",
            "dialog.body",
            "dialog.error",
        ];
        let indent = |l: &str| l.len() - l.trim_start().len();
        let mut checked = 0;
        for (name, qml) in files {
            let lines: Vec<&str> = qml.lines().collect();
            for (n, line) in lines.iter().enumerate() {
                let t = line.trim_start();
                if !t.contains("text:") || !data.iter().any(|d| t.contains(d)) {
                    continue;
                }
                let at = format!("{name}:{}: {t}", n + 1);
                assert!(
                    t.starts_with("text:"),
                    "{at}: only a plain `text:` with textFormat may show daemon data"
                );
                // The lines of the same object: the same indent, up to the first line with a smaller one.
                let i = indent(line);
                let same = |r: &mut dyn Iterator<Item = &&str>| {
                    r.take_while(|l| l.trim().is_empty() || indent(l) >= i)
                        .any(|l| {
                            indent(l) == i
                                && [
                                    "textFormat: Text.PlainText",
                                    "textFormat: TextEdit.PlainText",
                                ]
                                .contains(&l.trim())
                        })
                };
                let plain = same(&mut lines[n + 1..].iter()) || same(&mut lines[..n].iter().rev());
                assert!(plain, "{at}: no textFormat: Text.PlainText");
                checked += 1;
            }
        }
        // Control: in the player the error banner, the title, the combo box entries, the queue rows and the firewall
        // dialog (6). In the preferences the Remove dialog, the device name and its second line (3). In the queue
        // dialog the heading, the body and the error (3).
        assert_eq!(checked, 12);
    }

    /// The command lines of `sjurygg-gtk` for the player, the preferences and the queue dialog.
    #[test]
    fn arguments() {
        let player = |d: Option<&str>| Ok(Mode::Player(d.map(str::to_owned)));
        assert_eq!(parse(&args(&["--player"])), player(None));
        assert_eq!(
            parse(&args(&["--player", "cast:tv"])),
            player(Some("cast:tv"))
        );
        assert_eq!(
            parse(&args(&["--player", "--", "-odd"])),
            player(Some("-odd"))
        );
        assert_eq!(parse(&args(&["--preferences"])), Ok(Mode::Preferences));
        assert_eq!(
            parse(&args(&[
                "--ask-queue",
                "--device",
                "cast:a",
                "--",
                "/a.mkv"
            ])),
            Ok(Mode::Ask(Ask::Cast {
                device: "cast:a".into(),
                files: args(&["/a.mkv"])
            }))
        );
        assert_eq!(
            parse(&args(&[
                "--ask-queue",
                "--device",
                "cast:a",
                "--print-choice"
            ])),
            Ok(Mode::Ask(Ask::Print {
                device: "cast:a".into()
            }))
        );
        for bad in [
            &[][..],
            &["--picker"],
            &["--player", "-x"],
            &["--player", "a", "b"],
            &["--preferences", "x"],
            &["--ask-queue"],
            &[
                "--ask-queue",
                "--device",
                "cast:a",
                "--print-choice",
                "/a.mkv",
            ],
        ] {
            assert!(parse(&args(bad)).is_err(), "{bad:?}");
        }
    }

    /// Paths become `file://` URIs with percent escapes, as GIO makes them; a URI stays.
    #[test]
    fn ut_cst_021_file_uris() -> std::io::Result<()> {
        let cwd = std::env::current_dir()?;
        let relative = QUrl::from_local_file(&QString::from(
            &cwd.join("c#d.mkv").to_string_lossy().into_owned(),
        ));
        assert_eq!(
            to_uris(&args(&[
                "/tmp/a b%.mkv",
                "file:///x%20y.mkv",
                "c#d.mkv",
                "sftp://h/e.mkv"
            ])),
            [
                "file:///tmp/a%20b%25.mkv".to_owned(),
                "file:///x%20y.mkv".into(),
                String::from_utf8_lossy(relative.to_encoded().as_slice()).into_owned(),
                "sftp://h/e.mkv".into(),
            ]
        );
        assert!(to_uris(&args(&["c#d.mkv"]))[0].ends_with("/c%23d.mkv"));
        Ok(())
    }
}
