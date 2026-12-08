//! MPRIS players of REQ-UI-020 (ARCHITECTURE.md §3.1): one player per session, with the bus name
//! `org.mpris.MediaPlayer2.<app-id>.<device>`. MPRIS fixes the object path, so each player has its own connection on
//! the same tokio runtime. It uses zbus directly: `mpris-server` 0.11 pulls zbus 6 with its own executor.

use std::collections::HashMap;
use std::sync::Mutex;

use sjurygg_core::session::State;
use sjurygg_dbus::APP_ID;
use sjurygg_dbus::zbus::object_server::SignalEmitter;
use sjurygg_dbus::zbus::{self, Connection, fdo, interface};
use sjurygg_dbus::zbus::{ObjectPath, OwnedObjectPath, OwnedVariant, Variant};
use tokio::sync::{mpsc, watch};

use crate::bus::Bus;
use crate::sessions::{SessionCommand, SessionState};

const PATH: &str = "/org/mpris/MediaPlayer2";
/// MPRIS counts in microseconds.
const US: f64 = 1_000_000.0;

/// The bus name for a device. The ID comes from the network (trust boundary B3): only `[A-Za-z0-9_]` stays, cut to 64
/// characters, and an FNV-1a hash of the whole ID keeps two IDs apart that look the same after the cut.
pub fn bus_name(device_id: &str) -> String {
    let mut clean: String = device_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .take(64)
        .collect();
    if !clean.starts_with(|c: char| c.is_ascii_alphabetic()) {
        clean.insert(0, 'd');
    }
    let hash = device_id.bytes().fold(0x811c_9dc5_u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    });
    format!("org.mpris.MediaPlayer2.{APP_ID}.{clean}_{hash:08x}")
}

/// Exports the player while the session lives. Returns when the session ends; the name goes with the connection.
pub async fn serve(
    bus: Bus,
    device_id: String,
    device_name: String,
    mut state: watch::Receiver<SessionState>,
    commands: mpsc::Sender<SessionCommand>,
) {
    let player = Player {
        state: state.clone(),
        commands,
        volume: Mutex::new(1.0),
        device: device_name,
    };
    let conn = match build(&bus, &device_id, player).await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("no MPRIS player for {device_id}: {e}");
            return;
        }
    };
    let mut last = Shown::of(&state.borrow_and_update());
    loop {
        if state.changed().await.is_err() || state.borrow().state.is_terminal() {
            break;
        }
        let now = Shown::of(&state.borrow_and_update());
        if now != last
            && let Err(e) = emit(&conn, &last, &now).await
        {
            tracing::debug!("MPRIS property change not sent: {e}");
        }
        last = now;
    }
}

/// A recast to the same device starts the new session while the old player can still hold the name. The new player
/// takes the name (`ReplaceExisting`), and each player lets the next one take it (`AllowReplacement`). The old player
/// ends with its session. A retry would fail when the old session needs longer than the retry time to stop.
async fn build(bus: &Bus, device_id: &str, player: Player) -> zbus::Result<Connection> {
    use zbus::fdo::{RequestNameFlags as F, RequestNameReply};
    let conn = bus
        .builder()
        .serve_at(PATH, Root)
        .serve_at(PATH, player)
        .build()
        .await?;
    let flags = F::ALLOW_REPLACEMENT | F::REPLACE_EXISTING | F::DO_NOT_QUEUE;
    match conn
        .request_name_with_flags(bus_name(device_id), flags)
        .await?
    {
        RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner => Ok(conn),
        r => Err(zbus::Error::Failure(format!("the name is not ours: {r:?}"))),
    }
}

/// The values that send `PropertiesChanged`. The position does not (MPRIS: clients read it).
#[derive(PartialEq)]
struct Shown {
    status: &'static str,
    item: Option<usize>,
    title: String,
    length: Option<i64>,
    next: bool,
    previous: bool,
    seek: bool,
}

impl Shown {
    fn of(s: &SessionState) -> Self {
        let length = s
            .duration
            .filter(|d| d.is_finite() && *d > 0.0)
            .map(|d| (d * US) as i64);
        Shown {
            status: playback_status(s.state),
            item: s.current,
            title: s
                .current
                .and_then(|i| s.queue.get(i))
                .map(|q| q.title.clone())
                .unwrap_or_default(),
            length,
            next: s.current.is_some_and(|i| i + 1 < s.queue.len()),
            previous: s.current.is_some_and(|i| i > 0),
            // An image has no duration: no seek, no length.
            seek: length.is_some(),
        }
    }
}

async fn emit(conn: &Connection, last: &Shown, now: &Shown) -> zbus::Result<()> {
    let iface = conn.object_server().interface::<_, Player>(PATH).await?;
    let p = iface.get().await;
    let em = iface.signal_emitter();
    if last.status != now.status {
        p.playback_status_changed(em).await?;
    }
    if (&last.item, &last.title, last.length) != (&now.item, &now.title, now.length) {
        p.metadata_changed(em).await?;
    }
    if last.next != now.next {
        p.can_go_next_changed(em).await?;
    }
    if last.previous != now.previous {
        p.can_go_previous_changed(em).await?;
    }
    if last.seek != now.seek {
        p.can_seek_changed(em).await?;
    }
    Ok(())
}

fn playback_status(s: State) -> &'static str {
    match s {
        State::Loading | State::Playing | State::Buffering => "Playing",
        State::Paused { .. } | State::Reconnecting { .. } => "Paused",
        State::Connecting { .. } | State::ItemError | State::Stopped | State::Failed => "Stopped",
    }
}

fn track_id(i: usize) -> String {
    format!("/io/github/wireless_cable/Sjurygg/track/{i}")
}

struct Root;

#[interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    fn raise(&self) {}
    fn quit(&self) {}
    #[zbus(property)]
    fn can_quit(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn can_raise(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn identity(&self) -> String {
        "sjurygg".into()
    }
    /// The only `.desktop` file of sjurygg: the shell takes the name and the icon from it.
    #[zbus(property)]
    fn desktop_entry(&self) -> String {
        format!("{APP_ID}.Picker")
    }
    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }
    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }
}

struct Player {
    state: watch::Receiver<SessionState>,
    commands: mpsc::Sender<SessionCommand>,
    /// The last volume that a client set. The device does not report it.
    volume: Mutex<f64>,
    device: String,
}

impl Player {
    async fn send(&self, c: SessionCommand) -> fdo::Result<()> {
        self.commands
            .send(c)
            .await
            .map_err(|_| fdo::Error::Failed("the session ended".into()))
    }

    fn secs(&self) -> f64 {
        self.state.borrow().position
    }

    async fn seek_to(&self, secs: f64, emitter: &SignalEmitter<'_>) -> fdo::Result<()> {
        // The session clamps the same way. Past the end is the last second, not Next.
        // No finite duration (an image): no seek, as in `Shown::of`.
        let Some(d) = self
            .state
            .borrow()
            .duration
            .filter(|d| d.is_finite() && *d > 0.0)
        else {
            return Ok(());
        };
        let secs = secs.clamp(0.0, (d - 1.0).max(0.0));
        self.send(SessionCommand::Seek(secs)).await?;
        let _ = Self::seeked(emitter, (secs * US) as i64).await;
        Ok(())
    }
}

#[interface(name = "org.mpris.MediaPlayer2.Player")]
impl Player {
    async fn play(&self) -> fdo::Result<()> {
        self.send(SessionCommand::Resume).await
    }
    async fn pause(&self) -> fdo::Result<()> {
        self.send(SessionCommand::Pause).await
    }
    async fn play_pause(&self) -> fdo::Result<()> {
        // In Reconnecting the client shows Paused: the toggle resumes.
        let c = if matches!(
            self.state.borrow().state,
            State::Paused { .. } | State::Reconnecting { .. }
        ) {
            SessionCommand::Resume
        } else {
            SessionCommand::Pause
        };
        self.send(c).await
    }
    async fn stop(&self) -> fdo::Result<()> {
        self.send(SessionCommand::Stop).await
    }
    async fn next(&self) -> fdo::Result<()> {
        self.send(SessionCommand::Next).await
    }
    async fn previous(&self) -> fdo::Result<()> {
        self.send(SessionCommand::Previous).await
    }
    /// `offset` in microseconds from the position.
    async fn seek(
        &self,
        offset: i64,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        self.seek_to(self.secs() + offset as f64 / US, &emitter)
            .await
    }
    /// MPRIS: ignored when the track ID is not the current item.
    async fn set_position(
        &self,
        track: ObjectPath<'_>,
        position: i64,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let current = self.state.borrow().current.map(track_id);
        if current.as_deref() != Some(track.as_str()) || position < 0 {
            return Ok(());
        }
        self.seek_to(position as f64 / US, &emitter).await
    }
    fn open_uri(&self, _uri: String) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported(
            "sjurygg casts local files only".into(),
        ))
    }
    #[zbus(signal)]
    async fn seeked(emitter: &SignalEmitter<'_>, position: i64) -> zbus::Result<()>;

    #[zbus(property)]
    fn playback_status(&self) -> String {
        playback_status(self.state.borrow().state).into()
    }
    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedVariant> {
        let s = self.state.borrow();
        let shown = Shown::of(&s);
        let mut m = HashMap::new();
        let mut put = |k: &str, v: Variant<'_>| {
            if let Ok(v) = OwnedVariant::try_from(v) {
                m.insert(k.to_owned(), v);
            }
        };
        let id = s
            .current
            .map(track_id)
            .unwrap_or_else(|| "/org/mpris/MediaPlayer2/TrackList/NoTrack".into());
        if let Ok(p) = OwnedObjectPath::try_from(id) {
            put("mpris:trackid", Variant::from(p));
        }
        if let Some(l) = shown.length {
            put("mpris:length", Variant::from(l));
        }
        put("xesam:title", Variant::from(shown.title));
        // The shell shows the artist under the title: the device that plays.
        put("xesam:artist", Variant::from(vec![self.device.clone()]));
        m
    }
    #[zbus(property)]
    fn volume(&self) -> f64 {
        self.volume.lock().map(|v| *v).unwrap_or(1.0)
    }
    /// A user action (REQ-CST-007).
    #[zbus(property)]
    async fn set_volume(&self, v: f64) {
        if !v.is_finite() {
            return;
        }
        let v = v.clamp(0.0, 1.0);
        if let Ok(mut old) = self.volume.lock() {
            *old = v;
        }
        let _ = self.commands.send(SessionCommand::SetVolume(v)).await;
    }
    #[zbus(property(emits_changed_signal = "false"))]
    fn position(&self) -> i64 {
        (self.secs() * US) as i64
    }
    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        Shown::of(&self.state.borrow()).next
    }
    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        Shown::of(&self.state.borrow()).previous
    }
    #[zbus(property)]
    fn can_play(&self) -> bool {
        !self.state.borrow().state.is_terminal()
    }
    #[zbus(property)]
    fn can_pause(&self) -> bool {
        !self.state.borrow().state.is_terminal()
    }
    #[zbus(property)]
    fn can_seek(&self) -> bool {
        Shown::of(&self.state.borrow()).seek
    }
    #[zbus(property(emits_changed_signal = "const"))]
    fn can_control(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// REQ-UI-020, trust boundary B3: a valid, stable, unique name from any device ID.
    #[test]
    fn ui_020_bus_name() {
        let n = bus_name("cast:Living-Room-TV.local");
        assert!(n.starts_with(
            "org.mpris.MediaPlayer2.io.github.wireless_cable.Sjurygg.cast_Living_Room_TV_local_"
        ));
        assert_eq!(n, bus_name("cast:Living-Room-TV.local"), "stable");
        assert_ne!(bus_name("cast:a.b"), bus_name("cast:a_b"), "unique");
        let long = format!("fcast:{}", "x".repeat(300));
        for id in [
            "9abc",
            "",
            "fcast:\u{202e}TV ;$(id)",
            &long,
            "manual:[fe80::1]:8009",
        ] {
            let n = bus_name(id);
            assert!(
                zbus::names::WellKnownName::try_from(n.as_str()).is_ok(),
                "{n}"
            );
            assert!(n.len() <= 255);
        }
    }
}

#[cfg(all(test, feature = "it"))]
mod it {
    use super::*;
    use crate::dbus_api::it::bare_bus;
    use crate::sessions::QueueItem;
    use std::time::Duration;

    type R = Result<(), Box<dyn std::error::Error>>;

    fn playerctl(addr: &str, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
        let out = std::process::Command::new("playerctl")
            .env("DBUS_SESSION_BUS_ADDRESS", addr)
            .args(args)
            .output()?;
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    }

    /// The signal `Seeked` has no direction in its XML. Open: busctl (systemd 262) still warns on `busctl tree` of
    /// the MPRIS name, because the last method (`OpenUri`) has an `in` argument and no MPRIS method has an `out` one.
    #[test]
    fn introspection_has_no_signal_arg_direction_in() {
        use zbus::object_server::Interface;
        let (_tx, st) = watch::channel(state(State::Playing, None));
        let (commands, _rx) = mpsc::channel(1);
        let p = Player {
            state: st,
            commands,
            volume: Mutex::new(1.0),
            device: "TV".into(),
        };
        let mut xml = String::new();
        p.introspect_to_writer(&mut xml, 0);
        Root.introspect_to_writer(&mut xml, 0);
        let signals: Vec<&str> = xml
            .split("<signal ")
            .skip(1)
            .filter_map(|s| s.split("</signal>").next())
            .collect();
        assert!(!signals.is_empty(), "the control: Seeked is in the XML");
        assert!(signals.iter().all(|s| !s.contains("direction=")), "{xml}");
    }

    fn state(state: State, duration: Option<f64>) -> SessionState {
        let item = |t: &str| QueueItem {
            path: format!("/m/{t}").into(),
            web: None,
            title: t.into(),
        };
        SessionState {
            state,
            end: None,
            queue: vec![item("ep01.mkv"), item("ep02.mkv")],
            current: Some(0),
            position: 75.0,
            duration,
            error: None,
            inhibit: true,
            transcode: false,
            text_tracks: Vec::new(),
        }
    }

    /// Polls `ok` for up to 2 s.
    async fn until(
        what: &str,
        mut ok: impl FnMut() -> Result<bool, Box<dyn std::error::Error>>,
    ) -> R {
        for _ in 0..100 {
            if ok()? {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Err(format!("timeout: {what}").into())
    }

    async fn next_command(rx: &mut mpsc::Receiver<SessionCommand>) -> Option<SessionCommand> {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .ok()
            .flatten()
    }

    /// REQ-UI-020, IT-UI-020: playerctl lists, reads and controls the player of a session; the name goes when the
    /// session ends.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_ui_020_playerctl_controls_the_session() -> R {
        let (bus, _dir) = bare_bus()?;
        let addr = bus.address.clone();
        let (state_tx, state_rx) = watch::channel(state(State::Playing, Some(600.0)));
        let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
        let task = tokio::spawn(serve(
            Bus::Address(addr.clone()),
            "cast:Living-Room".into(),
            "Living Room".into(),
            state_rx,
            cmd_tx,
        ));
        let name = bus_name("cast:Living-Room");
        let short = name
            .trim_start_matches("org.mpris.MediaPlayer2.")
            .to_owned();
        until("the player is listed", || {
            Ok(!playerctl(&addr, &["-l"])?.is_empty())
        })
        .await?;
        assert_eq!(playerctl(&addr, &["-l"])?, short);
        let watcher = zbus::connection::Builder::address(addr.as_str())
            .build()
            .await?;
        let rule = |member: &'static str| -> zbus::Result<zbus::MatchRule<'static>> {
            zbus::MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .member(member)
                .build()
        };
        let mut seeked =
            zbus::MessageStream::for_match_rule(rule("Seeked")?, &watcher, None).await?;
        let mut changed =
            zbus::MessageStream::for_match_rule(rule("PropertiesChanged")?, &watcher, None).await?;
        let next_signal = async |s: &mut zbus::MessageStream| {
            tokio::time::timeout(Duration::from_secs(2), futures_util::StreamExt::next(s))
                .await
                .ok()
                .flatten()
                .and_then(Result::ok)
        };
        let p = |args: &[&str]| {
            let mut a = vec!["-p", short.as_str()];
            a.extend_from_slice(args);
            playerctl(&addr, &a)
        };
        assert_eq!(p(&["status"])?, "Playing");
        assert_eq!(
            p(&[
                "metadata",
                "--format",
                "{{title}}|{{mpris:length}}|{{artist}}|{{mpris:trackid}}"
            ])?,
            "ep01.mkv|600000000|Living Room|'/io/github/wireless_cable/Sjurygg/track/0'"
        );
        let desktop = watcher
            .call_method(
                Some(name.as_str()),
                PATH,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.mpris.MediaPlayer2", "DesktopEntry"),
            )
            .await?;
        assert_eq!(
            String::try_from(desktop.body().deserialize::<OwnedVariant>()?)?,
            "io.github.wireless_cable.Sjurygg.Picker"
        );
        p(&["play-pause"])?;
        assert!(matches!(
            next_command(&mut cmd_rx).await,
            Some(SessionCommand::Pause)
        ));
        p(&["next"])?;
        assert!(matches!(
            next_command(&mut cmd_rx).await,
            Some(SessionCommand::Next)
        ));
        p(&["position", "10"])?;
        assert!(
            matches!(next_command(&mut cmd_rx).await, Some(SessionCommand::Seek(s)) if s == 10.0)
        );
        let m = next_signal(&mut seeked).await.ok_or("no Seeked")?;
        assert_eq!(m.body().deserialize::<i64>()?, 10_000_000);
        // A relative seek is the method Seek, from the position of the session (75 s).
        p(&["position", "5+"])?;
        assert!(
            matches!(next_command(&mut cmd_rx).await, Some(SessionCommand::Seek(s)) if s == 80.0)
        );
        let m = next_signal(&mut seeked).await.ok_or("no Seeked")?;
        assert_eq!(m.body().deserialize::<i64>()?, 80_000_000);
        // Past the end: the last second, as the session clamps. Seeked has the clamped value.
        p(&["position", "700"])?;
        assert!(
            matches!(next_command(&mut cmd_rx).await, Some(SessionCommand::Seek(s)) if s == 599.0)
        );
        let m = next_signal(&mut seeked).await.ok_or("no Seeked")?;
        assert_eq!(m.body().deserialize::<i64>()?, 599_000_000);
        p(&["volume", "0.4"])?;
        assert!(
            matches!(next_command(&mut cmd_rx).await, Some(SessionCommand::SetVolume(v)) if v == 0.4)
        );

        state_tx.send(state(State::Paused { inhibit: true }, Some(600.0)))?;
        // The Volume change came first; a later one has the status.
        let mut props = HashMap::new();
        for _ in 0..3 {
            let m = next_signal(&mut changed)
                .await
                .ok_or("no PropertiesChanged")?;
            let (iface, p, _): (String, HashMap<String, OwnedVariant>, Vec<String>) =
                m.body().deserialize()?;
            assert_eq!(iface, "org.mpris.MediaPlayer2.Player");
            if p.contains_key("PlaybackStatus") {
                props = p;
                break;
            }
        }
        assert_eq!(
            props
                .get("PlaybackStatus")
                .map(|v| String::try_from(v.clone())),
            Some(Ok("Paused".into()))
        );
        assert!(
            !props.contains_key("Position"),
            "MPRIS: no change signal for the position"
        );
        assert_eq!(p(&["status"])?, "Paused");
        // Paused: playerctl adds no time since its read, so the position is exact.
        assert_eq!(p(&["position"])?.parse::<f64>()?, 75.0);
        p(&["play-pause"])?;
        assert!(matches!(
            next_command(&mut cmd_rx).await,
            Some(SessionCommand::Resume)
        ));

        // Reconnecting shows Paused: the toggle resumes.
        state_tx.send(state(State::Playing, Some(600.0)))?;
        until("Playing", || Ok(p(&["status"])? == "Playing")).await?;
        state_tx.send(state(State::Reconnecting { attempt: 1 }, Some(600.0)))?;
        until("Reconnecting is Paused", || Ok(p(&["status"])? == "Paused")).await?;
        p(&["play-pause"])?;
        assert!(matches!(
            next_command(&mut cmd_rx).await,
            Some(SessionCommand::Resume)
        ));

        // An image: no length, no seek.
        state_tx.send(state(State::Playing, None))?;
        until("no length", || {
            Ok(p(&["metadata", "mpris:length"])?.is_empty())
        })
        .await?;
        p(&["position", "10"])?;
        assert!(
            next_command(&mut cmd_rx).await.is_none(),
            "no seek in an image"
        );

        drop(state_tx);
        tokio::time::timeout(Duration::from_secs(2), task).await??;
        until("the name goes with the session", || {
            Ok(playerctl(&addr, &["-l"])?.is_empty())
        })
        .await
    }

    /// REQ-UI-020: a recast to the same device starts the new player while the old player still holds the name.
    /// The new player takes the name, and keeps it when the old one ends.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_ui_020_new_player_takes_the_name() -> R {
        let (bus, _dir) = bare_bus()?;
        let addr = bus.address.clone();
        let player = |s: State| {
            let (tx, rx) = watch::channel(state(s, Some(600.0)));
            let (cmd_tx, cmd_rx) = mpsc::channel(8);
            let task = tokio::spawn(serve(
                Bus::Address(addr.clone()),
                "cast:tv".into(),
                "TV".into(),
                rx,
                cmd_tx,
            ));
            (tx, cmd_rx, task)
        };
        let status = || playerctl(&addr, &["status"]);
        let (old_tx, _old_rx, old) = player(State::Paused { inhibit: false });
        until("the old player", || Ok(status()? == "Paused")).await?;
        let (_new_tx, _new_rx, _new) = player(State::Playing);
        until("the new player has the name", || Ok(status()? == "Playing")).await?;
        old_tx.send(state(State::Stopped, Some(600.0)))?;
        tokio::time::timeout(Duration::from_secs(2), old).await??;
        assert_eq!(
            status()?,
            "Playing",
            "the end of the old player keeps the name"
        );
        assert_eq!(playerctl(&addr, &["-l"])?.lines().count(), 1);
        Ok(())
    }
}
