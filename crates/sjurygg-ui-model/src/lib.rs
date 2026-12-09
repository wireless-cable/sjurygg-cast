//! The logic of the player window: GTK (REQ-UI-010, mockup 6) and Qt (REQ-UI-011, mockup 7). No toolkit here, so
//! the unit tests need no display.

pub mod firewall;
pub mod follow;
pub mod prefs;
pub mod queue;

use sjurygg_dbus::Error;

/// Marks a string for `po/extract.py` where `tr` gets a constant, not a literal.
const fn n_(s: &'static str) -> &'static str {
    s
}

/// The text of a D-Bus error for the user (REQ-UI-030 form). `tr` translates.
pub fn explain(e: &Error, tr: impl Fn(&str) -> String) -> String {
    match e {
        Error::AskUser => tr("The device plays a queue."),
        Error::InvalidUri(u) => format!("{}: {u}", tr("Not a readable file or folder")),
        Error::UnknownDevice(_) => tr("The device is gone. Pick another device."),
        // UrlRefused: only sjurygg2go calls CastUrl, the windows never get it.
        Error::InvalidArgument(a) | Error::UrlRefused(a) => format!("{}: {a}", tr("Not valid")),
        // Only sjurygg2go calls CastYouTube. The text is fixed English.
        Error::YouTubeUnavailable(a) | Error::Unsupported(a) => a.clone(),
        Error::NotManual(_) => tr("The device was found on the network."),
        Error::SettingsFile(_) => tr("The settings file is not valid. Fix or remove it."),
        Error::Unavailable(_) | Error::ZBus(_) => tr(NOT_RUNNING),
    }
}

/// The text when the daemon does not answer.
pub const NOT_RUNNING: &str =
    n_("sjurygg does not answer. Start the sjurygg service, then try again.");

/// The title of the empty window when the daemon has no session.
pub const NOTHING_CASTING: &str = n_("Nothing is casting");

/// The text below [`NOTHING_CASTING`].
pub const CAST_HINT: &str = n_("Cast files from the file manager, then they show here.");

/// The line below the title while the daemon converts the file.
pub const CONVERTING: &str = n_("Converting for this TV");

/// The button of the error `FfmpegMissing` (REQ-UI-030, mockup 5).
pub const HOW_TO_INSTALL_FFMPEG: &str = n_("How to install ffmpeg");

/// The title of the dialog of [`HOW_TO_INSTALL_FFMPEG`].
pub const INSTALL_FFMPEG: &str = n_("Install ffmpeg");

/// The text of the dialog of [`HOW_TO_INSTALL_FFMPEG`].
pub const FFMPEG_WHY: &str = n_(
    "sjurygg uses ffmpeg to convert files that the TV cannot play. Install the ffmpeg package of your system, then \
     cast the file again. No restart of sjurygg is necessary.",
);

/// The notes of two systems in the dialog. Fedora: `ffmpeg-free` has no HEVC decoder and no libx264, RPM Fusion has
/// the full one. README.md "How to install ffmpeg" has the details; FFMPEG_DETAILS links to it.
pub const FFMPEG_GENTOO: &str = n_("Gentoo (USE x264 or vaapi):");
pub const FFMPEG_FEDORA: &str = n_("Fedora (enable RPM Fusion first):");

/// The commands of the dialog, each below the name of its system. The notes are translated, the commands are not.
pub fn ffmpeg_commands(tr: impl Fn(&str) -> String) -> String {
    format!(
        "Debian, Ubuntu:\n  sudo apt install ffmpeg\n\
         Arch Linux:\n  sudo pacman -S ffmpeg\n\
         {}\n  sudo emerge --ask media-video/ffmpeg\n\
         {}\n  sudo dnf swap ffmpeg-free ffmpeg --allowerasing\n\n",
        tr(FFMPEG_GENTOO),
        tr(FFMPEG_FEDORA)
    )
}

/// The last line of the commands.
pub const FFMPEG_DETAILS: &str =
    n_("Details: https://github.com/wireless-cable/sjurygg-cast#how-to-install-ffmpeg");

use std::collections::HashMap;

use sjurygg_dbus::SessionStatus;
use sjurygg_dbus::zbus::OwnedVariant;
#[cfg(test)]
use sjurygg_dbus::zbus::Variant;

/// What the controls show for one session status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Controls {
    /// The play button: `true` shows "Resume", `false` "Pause".
    pub resume: bool,
    pub play_pause: bool,
    pub previous: bool,
    pub next: bool,
    pub stop: bool,
    pub seek: bool,
    pub volume: bool,
    pub subtitles: bool,
}

/// The index of the current item in the queue. The daemon gives the title of the item, not its index.
/// ponytail: with two items of the same title, the first one is marked. Upgrade: an index property in `Session1`.
pub fn current(s: &SessionStatus) -> Option<usize> {
    if s.item.is_empty() {
        return None;
    }
    s.queue.iter().position(|t| *t == s.item)
}

fn terminal(state: &str) -> bool {
    matches!(state, "stopped" | "failed" | "")
}

pub fn controls(s: &SessionStatus) -> Controls {
    let live = !terminal(&s.state);
    let i = current(s);
    Controls {
        // As MPRIS: Reconnecting shows as paused, and the button resumes.
        resume: matches!(s.state.as_str(), "paused" | "reconnecting"),
        play_pause: matches!(
            s.state.as_str(),
            "playing" | "paused" | "buffering" | "loading" | "reconnecting"
        ),
        previous: live && i.is_some_and(|i| i > 0),
        next: live && i.is_some_and(|i| i + 1 < s.queue.len()),
        stop: live,
        // An image has no duration: no seek.
        seek: s.duration > 0.0 && matches!(s.state.as_str(), "playing" | "paused" | "buffering"),
        volume: live,
        subtitles: live && !s.text_tracks.is_empty(),
    }
}

/// `HH:MM:SS`, as in mockup 6. A value that is not finite or below 0 is 0.
pub fn time(secs: f64) -> String {
    let s = if secs.is_finite() && secs > 0.0 {
        secs as u64
    } else {
        0
    };
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// The queue rows: the title, and true for the current item.
pub fn queue_rows(s: &SessionStatus) -> Vec<(String, bool)> {
    let i = current(s);
    s.queue
        .iter()
        .enumerate()
        .map(|(n, t)| (t.clone(), Some(n) == i))
        .collect()
}

/// The subtitle choices: "Off" (`tr` translates it), then the labels. The ID of "Off" is the empty string.
pub fn subtitle_choices(s: &SessionStatus, tr: impl Fn(&str) -> String) -> Vec<(String, String)> {
    std::iter::once((String::new(), tr("Off")))
        .chain(s.text_tracks.iter().cloned())
        .collect()
}

/// New subtitle entries when the text tracks changed, or when the window has none yet (`ids` is empty): the entries
/// (track ID, label) and the entry to select. The selected track stays selected when it is still there, else "Off".
/// `selected`: the entry that the window selects now. `None`: the entries stay.
pub fn subtitle_update(
    old: &SessionStatus,
    new: &SessionStatus,
    ids: &[String],
    selected: Option<usize>,
    tr: impl Fn(&str) -> String,
) -> Option<(Vec<(String, String)>, usize)> {
    if old.text_tracks == new.text_tracks && !ids.is_empty() {
        return None;
    }
    let chosen = selected
        .and_then(|i| ids.get(i))
        .cloned()
        .unwrap_or_default();
    let choices = subtitle_choices(new, tr);
    let at = choices
        .iter()
        .position(|(id, _)| *id == chosen)
        .unwrap_or(0);
    Some((choices, at))
}

/// The position between two daemon updates: one tick adds a second while the device plays, up to the duration.
pub fn tick(state: &str, position: f64, duration: f64) -> f64 {
    if state != "playing" {
        return position;
    }
    let p = position + 1.0;
    if duration > 0.0 { p.min(duration) } else { p }
}

/// The queue has an item after the current one.
pub fn has_next(s: &SessionStatus) -> bool {
    current(s).is_some_and(|i| i + 1 < s.queue.len())
}

/// The status from the properties of `Session1` (`GetAll`, then the values of each `PropertiesChanged`). A missing
/// property or one of another type gets its default.
pub fn status_of(p: &HashMap<String, OwnedVariant>) -> SessionStatus {
    let s = |k: &str| {
        p.get(k)
            .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
            .unwrap_or_default()
    };
    let f = |k: &str| p.get(k).and_then(|v| f64::try_from(v).ok()).unwrap_or(0.0);
    SessionStatus {
        state: s("State"),
        position: f("Position"),
        duration: f("Duration"),
        item: s("Item"),
        queue: p
            .get("Queue")
            .and_then(|v| Vec::<String>::try_from(v.try_clone().ok()?).ok())
            .unwrap_or_default(),
        text_tracks: p
            .get("TextTracks")
            .and_then(|v| Vec::<(String, String)>::try_from(v.try_clone().ok()?).ok())
            .unwrap_or_default(),
        transcode: p
            .get("Transcode")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two notes go through `tr`; the commands stay as they are.
    #[test]
    fn ut_ui_030_ffmpeg_commands() {
        let text = ffmpeg_commands(|s| format!("[{s}]"));
        assert!(
            text.contains(
                "\n[Gentoo (USE x264 or vaapi):]\n  sudo emerge --ask media-video/ffmpeg\n"
            )
        );
        assert!(text.contains("\n[Fedora (enable RPM Fusion first):]\n  sudo dnf swap ffmpeg-free ffmpeg --allowerasing\n"));
        assert!(text.starts_with("Debian, Ubuntu:\n  sudo apt install ffmpeg\nArch Linux:\n"));
    }

    fn status(state: &str, item: &str, queue: &[&str], duration: f64) -> SessionStatus {
        SessionStatus {
            state: state.into(),
            position: 0.0,
            duration,
            item: item.into(),
            queue: queue.iter().map(|s| (*s).to_owned()).collect(),
            text_tracks: Vec::new(),
            transcode: false,
            ..Default::default()
        }
    }

    const Q: &[&str] = &["ep01.mkv", "ep02.mkv", "ep03.mkv"];

    /// REQ-UI-010: the buttons follow the state and the place in the queue.
    /// The subtitle entries change only with the tracks, and the chosen track stays chosen.
    #[test]
    fn ut_ui_010_subtitle_update() {
        let tr = |s: &str| s.to_owned();
        let mut old = status("playing", "a", &["a"], 1.0);
        old.text_tracks = vec![("1".into(), "de".into()), ("2".into(), "en".into())];
        let ids: Vec<String> = ["", "1", "2"].iter().map(|s| (*s).to_owned()).collect();
        // Same tracks, entries there: no change.
        assert_eq!(subtitle_update(&old, &old.clone(), &ids, Some(2), tr), None);
        // No entries yet: all of them, "Off" selected.
        let (e, at) = subtitle_update(&old, &old.clone(), &[], None, tr).unwrap_or_default();
        assert_eq!((e.len(), at), (3, 0));
        // A new track list that still has "2": "2" stays selected at its new index.
        let mut new = old.clone();
        new.text_tracks = vec![("2".into(), "en".into())];
        let (e, at) = subtitle_update(&old, &new, &ids, Some(2), tr).unwrap_or_default();
        assert_eq!((e[at].0.as_str(), at), ("2", 1));
        // The chosen track is gone: "Off".
        new.text_tracks = vec![("3".into(), "fr".into())];
        let (e, at) = subtitle_update(&old, &new, &ids, Some(2), tr).unwrap_or_default();
        assert_eq!((e[at].0.as_str(), at), ("", 0));
    }

    #[test]
    fn ut_ui_010_controls_follow_the_state() {
        let c = controls(&status("playing", "ep02.mkv", Q, 600.0));
        assert_eq!(
            c,
            Controls {
                resume: false,
                play_pause: true,
                previous: true,
                next: true,
                stop: true,
                seek: true,
                volume: true,
                subtitles: false,
            }
        );
        let c = controls(&status("paused", "ep01.mkv", Q, 600.0));
        assert!(c.resume && c.play_pause && !c.previous && c.next);
        let c = controls(&status("reconnecting", "ep03.mkv", Q, 600.0));
        assert!(c.resume && c.previous && !c.next && !c.seek);
        // An image: no seek.
        assert!(!controls(&status("playing", "ep01.mkv", Q, 0.0)).seek);
        let c = controls(&status("connecting", "", Q, 0.0));
        assert!(!c.play_pause && !c.previous && !c.next && c.stop);
        for end in ["stopped", "failed", ""] {
            let c = controls(&status(end, "ep02.mkv", Q, 600.0));
            assert!(
                !c.play_pause && !c.previous && !c.next && !c.stop && !c.volume,
                "{end}"
            );
        }
        let mut s = status("playing", "ep01.mkv", Q, 600.0);
        s.text_tracks = vec![("3".into(), "English".into())];
        assert!(controls(&s).subtitles);
    }

    #[test]
    fn ut_ui_010_time_format() {
        assert_eq!(time(751.9), "00:12:31");
        assert_eq!(time(6302.0), "01:45:02");
        assert_eq!(time(0.0), "00:00:00");
        assert_eq!(time(-3.0), "00:00:00");
        assert_eq!(time(f64::NAN), "00:00:00");
        assert_eq!(time(360_000.0), "100:00:00");
    }

    #[test]
    fn ut_ui_010_queue_model() {
        let s = status("playing", "ep02.mkv", Q, 600.0);
        assert_eq!(current(&s), Some(1));
        let rows = queue_rows(&s);
        let rows: Vec<(&str, bool)> = rows.iter().map(|(t, p)| (t.as_str(), *p)).collect();
        assert_eq!(
            rows,
            [("ep01.mkv", false), ("ep02.mkv", true), ("ep03.mkv", false)]
        );
        assert_eq!(current(&status("connecting", "", Q, 0.0)), None);
        assert_eq!(current(&status("playing", "gone.mkv", Q, 0.0)), None);
        let mut s = status("playing", "ep01.mkv", Q, 0.0);
        s.text_tracks = vec![("3".into(), "<b>English</b>".into())];
        assert_eq!(
            subtitle_choices(&s, |t| format!("[{t}]")),
            [
                (String::new(), "[Off]".to_owned()),
                ("3".into(), "<b>English</b>".into())
            ]
        );
    }

    #[test]
    fn ut_ui_010_tick() {
        assert_eq!(tick("playing", 10.0, 600.0), 11.0);
        assert_eq!(tick("playing", 599.5, 600.0), 600.0);
        assert_eq!(tick("paused", 10.0, 600.0), 10.0);
        assert_eq!(tick("playing", 10.0, 0.0), 11.0);
    }

    /// The status from a hand-built property map, as `GetAll` gives it.
    #[test]
    fn ut_ui_010_status_of() -> Result<(), Box<dyn std::error::Error>> {
        let v = |x: Variant<'_>| OwnedVariant::try_from(x);
        let p = HashMap::from([
            ("State".to_owned(), v(Variant::from("paused"))?),
            ("Position".to_owned(), v(Variant::from(12.5))?),
            ("Duration".to_owned(), v(Variant::from(600.0))?),
            ("Item".to_owned(), v(Variant::from("ep02.mkv"))?),
            (
                "Queue".to_owned(),
                v(Variant::from(vec!["ep01.mkv", "ep02.mkv"]))?,
            ),
            (
                "TextTracks".to_owned(),
                v(Variant::from(vec![("3".to_owned(), "English".to_owned())]))?,
            ),
            ("Transcode".to_owned(), v(Variant::from(true))?),
            // Another type: the default.
            ("Device".to_owned(), v(Variant::from(7u32))?),
        ]);
        let s = status_of(&p);
        assert_eq!(
            s,
            SessionStatus {
                state: "paused".into(),
                position: 12.5,
                duration: 600.0,
                item: "ep02.mkv".into(),
                queue: vec!["ep01.mkv".into(), "ep02.mkv".into()],
                text_tracks: vec![("3".into(), "English".into())],
                transcode: true,
                ..Default::default()
            }
        );
        assert!(!has_next(&s));
        let wrong = HashMap::from([("State".to_owned(), v(Variant::from(1u8))?)]);
        assert_eq!(status_of(&wrong), SessionStatus::default());
        Ok(())
    }
}
