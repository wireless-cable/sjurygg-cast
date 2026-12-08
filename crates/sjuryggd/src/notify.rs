//! The cast notification of REQ-UI-001: one notification for each session. ARCHITECTURE.md §3.1 (`notify`) has
//! the design and the reasons, §7 B3 the text rules.

use crate::l10n::tr;
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use futures_util::StreamExt;
use sjurygg_core::device::sanitize_device_text;
use sjurygg_core::session::State;
use sjurygg_dbus::APP_ID;
use sjurygg_dbus::zbus::{self, Connection, MatchRule, MessageStream};
use sjurygg_dbus::zbus::{OwnedVariant, Variant};
use tokio::sync::{mpsc, watch};

use crate::bus::Bus;
use crate::sessions::{ErrorInfo, SessionCommand, SessionState};
use sjurygg_core::session::SessionError;

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_IFACE: &str = "org.freedesktop.portal.Notification";
const REGISTRY_IFACE: &str = "org.freedesktop.host.portal.Registry";
const FDO: &str = "org.freedesktop.Notifications";
const FDO_PATH: &str = "/org/freedesktop/Notifications";
/// Time limit of each call. A server that does not answer loses this update, not the session.
const CALL_LIMIT: Duration = Duration::from_secs(5);
/// The most characters of the device name and of the title (trust boundary B3).
const MAX_NAME: usize = 64;
const MAX_TITLE: usize = 128;
/// The failed notification of each device, with the connection that showed it: the portal and the fdo server
/// remove a notification only for its own connection. A new cast to the device removes it, so errors do not stack.
/// A session also has at most one notification of a stopped item: a new one replaces it.
/// ponytail: one entry for each device that failed, until the next cast to it or the daemon end.
static FAILED: std::sync::Mutex<Vec<(String, Connection, Server)>> =
    std::sync::Mutex::new(Vec::new());

/// The source of the portal notification IDs: a recast to the same device must not remove the new notification.
static NEXT_ID: AtomicU32 = AtomicU32::new(0);

async fn limited<T>(f: impl Future<Output = zbus::Result<T>>) -> zbus::Result<T> {
    tokio::time::timeout(CALL_LIMIT, f)
        .await
        .map_err(|_| zbus::Error::Failure("no answer in 5 s".into()))?
}

/// The registry refusal is logged once for each daemon: it repeats for each session.
static REFUSAL_LOGGED: AtomicBool = AtomicBool::new(false);

/// Where the notifications go.
#[derive(Clone)]
pub struct Notifier {
    bus: Bus,
    /// sjurygg runs in Flatpak: the portal knows the app ID.
    flatpak: bool,
    /// The player window (`ui_program`): a click on the notification opens it.
    player: PathBuf,
}

impl Notifier {
    /// sjurygg runs in Flatpak when `flatpak_info` exists (`/.flatpak-info`). `desktop` (`XDG_CURRENT_DESKTOP`) and
    /// `dirs` (`sjurygg_dbus::search_dirs`) choose the Qt or the GTK player window (REQ-UI-012).
    pub fn new(bus: Bus, flatpak_info: &Path, desktop: &str, dirs: &[PathBuf]) -> Self {
        Self {
            bus,
            flatpak: flatpak_info.exists(),
            player: sjurygg_dbus::ui_program(desktop, dirs),
        }
    }
}

/// REQ-UI-001: the click opens the player window of the device (REQ-UI-010). The device ID is one argument after
/// `--`, never an option. A running player shows the device in its window: both windows keep one instance
/// (GApplication, the bus name `…Sjurygg.QtPlayer`).
fn open_player(program: &Path, device_id: &str, token: Option<&str>, running: &Arc<AtomicBool>) {
    // One player start at a time for each session: a second click while the first start runs does nothing.
    if running.swap(true, Ordering::Relaxed) {
        return;
    }
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(["--player", "--", device_id])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // The token lets the compositor give the focus to the window (xdg-activation).
    if let Some(t) = token {
        cmd.env("XDG_ACTIVATION_TOKEN", t)
            .env("DESKTOP_STARTUP_ID", t);
    }
    match cmd.spawn() {
        Ok(mut child) => {
            let running = running.clone();
            let program = program.to_owned();
            tokio::spawn(async move {
                match child.wait().await {
                    Ok(s) if !s.success() => tracing::warn!("{} --player: {s}", program.display()),
                    Ok(_) => {}
                    Err(e) => tracing::warn!("{} --player: {e}", program.display()),
                }
                running.store(false, Ordering::Relaxed);
            });
        }
        Err(e) => {
            running.store(false, Ordering::Relaxed);
            tracing::warn!("cannot start {}: {e}", program.display());
        }
    }
}

/// What the notification shows. A change sends the notification again.
#[derive(PartialEq, Debug)]
struct Shown {
    title: String,
    body: String,
    paused: bool,
    /// The session failed: the text of mockup 5, no buttons, and the notification stays after the session.
    failed: bool,
}

/// The texts are in the gettext domain `sjurygg` (REQ-L10N-001), in the language of the daemon's environment.
fn shown(device: &str, s: &SessionState) -> Option<Shown> {
    // REQ-UI-030: a session that fails shows why. Else a cast from the file manager fails with no message.
    if let (State::Failed, Some(e)) = (s.state, &s.error) {
        return Some(error_shown(
            device,
            s,
            e,
            tr("sjurygg cannot cast to {device}"),
        ));
    }
    if s.state.is_terminal() {
        return None;
    }
    let i = s.current?;
    let item = s.queue.get(i)?;
    Some(Shown {
        // `{device}` and `{title}` last: a device text with `{n}` in it stays as it is.
        title: tr("Casting to {device}").replace("{device}", &clean(device, MAX_NAME)),
        body: tr("{title} · {n} of {total}")
            .replace("{n}", &(i + 1).to_string())
            .replace("{total}", &s.queue.len().to_string())
            .replace("{title}", &clean(&item.title, MAX_TITLE)),
        paused: matches!(s.state, State::Paused { .. }),
        failed: false,
    })
}

/// The notification of error `e` of session `s`, with `title` (a `{device}` field in it gets the device name). It has
/// no buttons and stays after the session.
fn error_shown(device: &str, s: &SessionState, e: &ErrorInfo, title: String) -> Shown {
    let (code, args) = crate::manager::error_of(e, s);
    // B3: `clean` (with `sanitize_device_text`) cleans each part from outside and cuts it to MAX_DEVICE_TEXT. The
    // text around the parts is ours and is not cut, so the command of KeyChanged stays whole.
    let args: Vec<String> = args.iter().map(|a| clean(a, usize::MAX)).collect();
    let name = clean(device, MAX_NAME);
    let has_next = e.item.is_some_and(|i| i + 1 < s.queue.len());
    Shown {
        title: title.replace("{device}", &name),
        body: sjurygg_dbus::error_text(&code, &args, &name, has_next, tr).text,
        paused: false,
        failed: true,
    }
}

/// The buttons: action and label. An error has none.
fn buttons(n: &Shown) -> Vec<(&'static str, String)> {
    if n.failed {
        return Vec::new();
    }
    vec![
        if n.paused {
            ("resume", tr("Resume"))
        } else {
            ("pause", tr("Pause"))
        },
        ("next", tr("Next")),
        ("stop", tr("Stop")),
    ]
}

/// Device names and titles come from the network and from file names (B3). `sanitize_device_text` removes control
/// characters, Unicode format characters (the bidi controls) and the line separators. A server with `body-markup`
/// reads `<`, `>` and `&` in the body as markup, and the portal does not tell which server shows the text.
/// ponytail: `<`, `>` and `&` become `‹`, `›` and `＆` in all text, because an escape (`&lt;`) shows as text on a
/// server without markup (gnome-shell for the portal). Use `markup-body` when the portal backends support it.
fn clean(raw: &str, max: usize) -> String {
    sanitize_device_text(raw)
        .chars()
        .take(max)
        .map(|c| match c {
            '<' => '‹',
            '>' => '›',
            '&' => '＆',
            c => c,
        })
        .collect()
}

/// The server that shows the notification.
#[derive(Clone)]
enum Server {
    /// The ID that this session gives.
    Portal(String),
    /// The ID that the server gives; 0 before the first `Notify`. The action stream reads it too.
    Fdo(Arc<AtomicU32>),
}

impl Notifier {
    /// Shows the notification of one session until the session ends. With `open_window` (the setting of
    /// REQ-UI-002), the player window also opens at the start, on the same path as a click.
    pub async fn serve(
        self,
        device_id: String,
        device: String,
        open_window: bool,
        mut state: watch::Receiver<SessionState>,
        commands: mpsc::Sender<SessionCommand>,
    ) {
        let starting = Arc::new(AtomicBool::new(false));
        // Before the notification: the window opens also when no notification server answers.
        if open_window {
            open_player(&self.player, &device_id, None, &starting);
        }
        let (conn, server) = match self.connect().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("no notification for {device}: {e}");
                return;
            }
        };
        let old: Vec<_> = {
            let mut failed = FAILED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (old, keep) = std::mem::take(&mut *failed)
                .into_iter()
                .partition(|(id, _, _)| *id == device_id);
            *failed = keep;
            old
        };
        for (_, c, s) in old {
            if let Err(e) = remove(&c, &s).await {
                tracing::debug!("old error notification not removed: {e}");
            }
        }
        let mut actions = match actions(&conn, &server).await {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!("no notification for {device}: {e}");
                return;
            }
        };
        let mut last = None;
        let mut token = None;
        // The last `ItemStopped` that has a notification. One notification for the session: the fdo ID
        // (or the portal ID) stays, so a new stopped item replaces it.
        let (mut stopped, mut kept): (Option<ErrorInfo>, bool) = (None, false);
        let stopped_server = match &server {
            Server::Portal(id) => Server::Portal(format!("{id}-stopped")),
            Server::Fdo(_) => Server::Fdo(Arc::default()),
        };
        loop {
            let now = shown(&device, &state.borrow_and_update());
            // Before the end check: the error of the last item comes with the end of the session.
            let err = state.borrow().error.clone();
            if let Some(e) = err.filter(|e| e.kind == SessionError::ItemStopped)
                && stopped.as_ref() != Some(&e)
            {
                let n = error_shown(
                    &device,
                    &state.borrow(),
                    &e,
                    tr("{device} stopped the media"),
                );
                match show(&conn, &stopped_server, &n).await {
                    Ok(()) if !std::mem::replace(&mut kept, true) => FAILED
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push((device_id.clone(), conn.clone(), stopped_server.clone())),
                    Ok(()) => {}
                    Err(e) => tracing::warn!("error notification not shown: {e}"),
                }
                stopped = Some(e);
            }
            if now.is_none() && state.borrow().state.is_terminal() {
                break;
            }
            // `last` changes only on success, so the next state change tries again.
            if now != last
                && let Some(n) = &now
            {
                match show(&conn, &server, n).await {
                    Ok(()) => last = now,
                    Err(e) => tracing::warn!("notification not shown: {e}"),
                }
            }
            tokio::select! {
                changed = state.changed() => if changed.is_err() { break },
                Some(signal) = actions.next() => {
                    let action = match signal {
                        Signal::Token(t) => {
                            token = Some(t);
                            continue;
                        }
                        Signal::Action(a) => a,
                    };
                    let token = token.take();
                    let c = match action.as_str() {
                        "pause" => SessionCommand::Pause,
                        "resume" => SessionCommand::Resume,
                        "next" => SessionCommand::Next,
                        "stop" => SessionCommand::Stop,
                        // The portal default action is "open", the fdo one "default".
                        "open" | "default" => {
                            open_player(&self.player, &device_id, token.as_deref(), &starting);
                            continue;
                        }
                        a => {
                            tracing::debug!("unknown notification action {a}");
                            continue;
                        }
                    };
                    if commands.send(c).await.is_err() {
                        break;
                    }
                }
            }
        }
        // ponytail: no removal when this task panics or the daemon is killed. The portal notification stays until
        // the user closes it, and the fdo one too (expire 0). Upgrade: remove old notifications at the daemon start.
        match &last {
            Some(l) if l.failed => FAILED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((device_id, conn, server)),
            Some(_) => {
                if let Err(e) = remove(&conn, &server).await {
                    tracing::debug!("notification not removed: {e}");
                }
            }
            None => {}
        }
    }

    async fn connect(&self) -> zbus::Result<(Connection, Server)> {
        let conn = self.bus.connect().await?;
        let id = format!("session-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed));
        if self.flatpak {
            return Ok((conn, Server::Portal(id)));
        }
        // The registry must have the first portal call of the connection.
        let options: HashMap<&str, Variant<'_>> = HashMap::new();
        match limited(conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(REGISTRY_IFACE),
            "Register",
            &(format!("{APP_ID}.Picker"), options),
        ))
        .await
        {
            Ok(_) => Ok((conn, Server::Portal(id))),
            Err(e) => {
                if !REFUSAL_LOGGED.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        "the portal registry refused {APP_ID}.Picker ({e}): notifications go to {FDO}"
                    );
                }
                Ok((conn, Server::Fdo(Arc::default())))
            }
        }
    }
}

/// A signal of the server about this notification.
enum Signal {
    Action(String),
    /// `ActivationToken` of the fdo server, before the `ActionInvoked` of the same click. The portal does not give
    /// one (xdg-desktop-portal 1.20.4 with the GNOME backend sends an empty parameter).
    Token(String),
}

/// The actions of this notification, from the signal `ActionInvoked`. Only the server that owns the well-known name
/// now can send them (B3: another bus peer can send the same signal). A server that restarts gets a new unique name:
/// the buttons of the old notifications then do nothing.
async fn actions(
    conn: &Connection,
    server: &Server,
) -> zbus::Result<impl futures_util::Stream<Item = Signal> + Unpin + use<>> {
    let (name, iface, path) = match server {
        Server::Portal(_) => (PORTAL, PORTAL_IFACE, PORTAL_PATH),
        Server::Fdo(_) => (FDO, FDO, FDO_PATH),
    };
    let dbus = zbus::fdo::DBusProxy::new(conn).await?;
    let owner = limited(async {
        Ok(dbus
            .get_name_owner(zbus::names::BusName::try_from(name)?)
            .await?)
    })
    .await?;
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(owner.to_owned())
        .interface(iface)
        .path(path)
        .build()?;
    let stream = MessageStream::for_match_rule(rule, conn, None).await?;
    let server = server.clone();
    Ok(Box::pin(stream.filter_map(move |m| {
        let server = server.clone();
        async move {
            let m = m.ok()?;
            let member = m.header().member()?.to_string();
            match (&server, member.as_str()) {
                (Server::Portal(want), "ActionInvoked") => {
                    let (id, action, _): (String, String, Vec<OwnedVariant>) =
                        m.body().deserialize().ok()?;
                    (id == *want).then_some(Signal::Action(action))
                }
                (Server::Fdo(want), "ActionInvoked" | "ActivationToken") => {
                    let (id, text): (u32, String) = m.body().deserialize().ok()?;
                    if id == 0 || id != want.load(Ordering::Relaxed) {
                        return None;
                    }
                    Some(if member == "ActionInvoked" {
                        Signal::Action(text)
                    } else {
                        Signal::Token(text)
                    })
                }
                _ => None,
            }
        }
    })))
}

async fn show(conn: &Connection, server: &Server, n: &Shown) -> zbus::Result<()> {
    match server {
        Server::Portal(id) => {
            let buttons: Vec<HashMap<&str, Variant<'_>>> = buttons(n)
                .into_iter()
                .map(|(action, label)| {
                    HashMap::from([
                        ("label", Variant::from(label)),
                        ("action", Variant::from(action)),
                    ])
                })
                .collect();
            let options: HashMap<&str, Variant<'_>> = HashMap::from([
                ("title", Variant::from(n.title.as_str())),
                ("body", Variant::from(n.body.as_str())),
                ("default-action", Variant::from("open")),
                ("buttons", Variant::from(buttons)),
            ]);
            limited(conn.call_method(
                Some(PORTAL),
                PORTAL_PATH,
                Some(PORTAL_IFACE),
                "AddNotification",
                &(id.as_str(), options),
            ))
            .await?;
        }
        Server::Fdo(id) => {
            // "default": without it, gnome-shell opens the app of `desktop-entry` (the Picker) on a click.
            let labels = buttons(n);
            let actions: Vec<&str> = std::iter::once(("default", ""))
                .chain(labels.iter().map(|(a, l)| (*a, l.as_str())))
                .flat_map(|(action, label)| [action, label])
                .collect();
            let desktop = format!("{APP_ID}.Picker");
            let hints: HashMap<&str, Variant<'_>> = HashMap::from([
                ("desktop-entry", Variant::from(desktop.as_str())),
                // GNOME keeps a resident notification after a button click. An error has no buttons.
                ("resident", Variant::from(!n.failed)),
            ]);
            let reply = limited(conn.call_method(
                Some(FDO),
                FDO_PATH,
                Some(FDO),
                "Notify",
                &(
                    "sjurygg",
                    id.load(Ordering::Relaxed),
                    "video-display",
                    n.title.as_str(),
                    n.body.as_str(),
                    actions,
                    hints,
                    0i32,
                ),
            ))
            .await?;
            id.store(reply.body().deserialize()?, Ordering::Relaxed);
        }
    }
    Ok(())
}

async fn remove(conn: &Connection, server: &Server) -> zbus::Result<()> {
    match server {
        Server::Portal(id) => limited(conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(PORTAL_IFACE),
            "RemoveNotification",
            &(id.as_str(),),
        ))
        .await
        .map(drop),
        Server::Fdo(id) => match id.load(Ordering::Relaxed) {
            0 => Ok(()),
            id => limited(conn.call_method(
                Some(FDO),
                FDO_PATH,
                Some(FDO),
                "CloseNotification",
                &(id,),
            ))
            .await
            .map(drop),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// UT-UI-012: the click and the start with the setting `open_window` start the window of `ui_program`: GTK on
    /// GNOME, the Qt window on KDE Plasma when it is installed.
    #[test]
    fn ut_ui_012_player_by_desktop() -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let (both, gtk) = (dir.path().join("both"), dir.path().join("gtk"));
        for (d, names) in [
            (&both, &["sjurygg-qt", "sjurygg-gtk"][..]),
            (&gtk, &["sjurygg-gtk"][..]),
        ] {
            std::fs::create_dir(d)?;
            for n in names {
                std::fs::write(d.join(n), "")?;
                std::fs::set_permissions(d.join(n), std::fs::Permissions::from_mode(0o755))?;
            }
        }
        let n = |desktop, d: &PathBuf| {
            Notifier::new(
                Bus::Session,
                Path::new("/nonexistent"),
                desktop,
                std::slice::from_ref(d),
            )
            .player
        };
        assert_eq!(n("KDE", &both), both.join("sjurygg-qt"));
        assert_eq!(n("GNOME", &both), both.join("sjurygg-gtk"));
        assert_eq!(n("KDE", &gtk), gtk.join("sjurygg-gtk"));
        Ok(())
    }

    /// REQ-UI-001, B3: no markup, no control or bidi character, a limited length.
    #[test]
    fn ut_ui_001_hostile_text_is_cleaned() {
        let t = clean("\u{202e}<b>Tom & Jerry</b>\n\u{2028}x", MAX_TITLE);
        assert_eq!(t, "‹b›Tom ＆ Jerry‹/b›x");
        assert_eq!(clean(&"電".repeat(300), MAX_NAME).chars().count(), MAX_NAME);
    }
}

#[cfg(all(test, feature = "it"))]
mod it {
    use super::*;
    use crate::dbus_api::it::bare_bus;
    use crate::sessions::QueueItem;
    use sjurygg_dbus::zbus::object_server::SignalEmitter;

    type R = Result<(), Box<dyn std::error::Error>>;

    /// One call to a fake server: method name and its arguments as text.
    type Calls = mpsc::UnboundedSender<(String, String)>;

    /// The Notification portal.
    struct FakePortal(Calls);

    #[zbus::interface(name = "org.freedesktop.portal.Notification")]
    impl FakePortal {
        fn add_notification(&self, id: String, n: HashMap<String, OwnedVariant>) {
            let get = |k: &str| {
                n.get(k)
                    .and_then(|v| String::try_from(v.clone()).ok())
                    .unwrap_or_default()
            };
            let buttons: Vec<String> = n
                .get("buttons")
                .and_then(|v| Vec::<HashMap<String, OwnedVariant>>::try_from(v.clone()).ok())
                .unwrap_or_default()
                .iter()
                .map(|b| {
                    let s = |k: &str| {
                        b.get(k)
                            .and_then(|v| String::try_from(v.clone()).ok())
                            .unwrap_or_default()
                    };
                    format!("{}={}", s("action"), s("label"))
                })
                .collect();
            let _ = self.0.send((
                "Add".into(),
                format!(
                    "{id}|{}|{}|{}|{}",
                    get("title"),
                    get("body"),
                    buttons.join(","),
                    get("default-action")
                ),
            ));
        }
        fn remove_notification(&self, id: String) {
            let _ = self.0.send(("Remove".into(), id));
        }
        #[zbus(signal)]
        async fn action_invoked(
            emitter: &SignalEmitter<'_>,
            id: &str,
            action: &str,
            parameter: Vec<OwnedVariant>,
        ) -> zbus::Result<()>;
    }

    /// The host registry. `refuse` refuses `Register`, as for an app ID without a `.desktop` file.
    struct FakeRegistry(Calls, bool);

    #[zbus::interface(name = "org.freedesktop.host.portal.Registry")]
    impl FakeRegistry {
        fn register(
            &self,
            app_id: String,
            _o: HashMap<String, OwnedVariant>,
        ) -> zbus::fdo::Result<()> {
            let _ = self.0.send(("Register".into(), app_id.clone()));
            if self.1 {
                return Err(zbus::fdo::Error::Failed(format!(
                    "Could not register app ID: App info not found for '{app_id}'"
                )));
            }
            Ok(())
        }
    }

    /// `fail` counts the next `Notify` calls that get the error `Failed`.
    struct FakeFdo(Calls, Arc<AtomicU32>);

    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl FakeFdo {
        #[allow(clippy::too_many_arguments)]
        fn notify(
            &self,
            app: String,
            replaces: u32,
            _icon: String,
            summary: String,
            body: String,
            actions: Vec<String>,
            hints: HashMap<String, OwnedVariant>,
            expire: i32,
        ) -> zbus::fdo::Result<u32> {
            let entry = hints
                .get("desktop-entry")
                .and_then(|v| String::try_from(v.clone()).ok())
                .unwrap_or_default();
            let _ = self.0.send((
                "Notify".into(),
                format!(
                    "{app}|{replaces}|{summary}|{body}|{}|{entry}|{expire}",
                    actions.join(",")
                ),
            ));
            let left = self.1.load(Ordering::Relaxed);
            if left > 0 {
                self.1.store(left - 1, Ordering::Relaxed);
                return Err(zbus::fdo::Error::Failed("the server failed".into()));
            }
            Ok(7)
        }
        fn close_notification(&self, id: u32) {
            let _ = self.0.send(("Close".into(), id.to_string()));
        }
        #[zbus(signal)]
        async fn action_invoked(
            emitter: &SignalEmitter<'_>,
            id: u32,
            action: &str,
        ) -> zbus::Result<()>;
    }

    struct Fakes {
        conn: Connection,
        calls: mpsc::UnboundedReceiver<(String, String)>,
        fdo_fail: Arc<AtomicU32>,
    }

    async fn fakes(address: &str, refuse: bool) -> Result<Fakes, Box<dyn std::error::Error>> {
        let (tx, calls) = mpsc::unbounded_channel();
        let fdo_fail = Arc::new(AtomicU32::new(0));
        let conn = zbus::connection::Builder::address(address)
            .name(PORTAL)
            .name(FDO)
            .serve_at(PORTAL_PATH, FakePortal(tx.clone()))
            .serve_at(PORTAL_PATH, FakeRegistry(tx.clone(), refuse))
            .serve_at(FDO_PATH, FakeFdo(tx, fdo_fail.clone()))
            .build()
            .await?;
        Ok(Fakes {
            conn,
            calls,
            fdo_fail,
        })
    }

    impl Fakes {
        async fn call(&mut self) -> Result<(String, String), Box<dyn std::error::Error>> {
            Ok(
                tokio::time::timeout(Duration::from_secs(5), self.calls.recv())
                    .await?
                    .ok_or("the fakes ended")?,
            )
        }
        async fn portal_action(&self, id: &str, action: &str) -> R {
            let iface = self
                .conn
                .object_server()
                .interface::<_, FakePortal>(PORTAL_PATH)
                .await?;
            FakePortal::action_invoked(iface.signal_emitter(), id, action, Vec::new()).await?;
            Ok(())
        }
        async fn fdo_action(&self, id: u32, action: &str) -> R {
            let iface = self
                .conn
                .object_server()
                .interface::<_, FakeFdo>(FDO_PATH)
                .await?;
            FakeFdo::action_invoked(iface.signal_emitter(), id, action).await?;
            Ok(())
        }
    }

    fn session(state: State, current: usize, title: &str) -> SessionState {
        let queue = (1..=5)
            .map(|i| QueueItem {
                path: format!("/m/ep0{i}.mkv").into(),
                web: None,
                title: if i == current + 1 {
                    title.into()
                } else {
                    format!("ep0{i}.mkv")
                },
            })
            .collect();
        SessionState {
            state,
            end: None,
            queue,
            current: Some(current),
            position: 0.0,
            duration: Some(600.0),
            error: None,
            inhibit: true,
            transcode: false,
            text_tracks: Vec::new(),
        }
    }

    async fn command(rx: &mut mpsc::Receiver<SessionCommand>) -> Option<SessionCommand> {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .ok()
            .flatten()
    }

    type Started = (
        watch::Sender<SessionState>,
        mpsc::Receiver<SessionCommand>,
        tokio::task::JoinHandle<()>,
    );

    fn start(address: &str, flatpak: bool, device: &str, first: SessionState) -> Started {
        start_as("cast:tv", address, flatpak, device, first)
    }

    /// [`start`] for the device ID `id`. The failed notifications are global: a test with them has its own ID.
    fn start_as(
        id: &str,
        address: &str,
        flatpak: bool,
        device: &str,
        first: SessionState,
    ) -> Started {
        let (state_tx, state_rx) = watch::channel(first);
        let (cmd_tx, cmd_rx) = mpsc::channel(8);
        let n = Notifier {
            bus: Bus::Address(address.into()),
            flatpak,
            player: "/nonexistent/sjurygg-gtk".into(),
        };
        let task = tokio::spawn(n.serve(id.into(), device.into(), false, state_rx, cmd_tx));
        (state_tx, cmd_rx, task)
    }

    /// REQ-UI-001: one portal notification for the session. It changes in place on pause and on the next item, the
    /// buttons send the session commands, and it goes away when the session ends.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_ui_001_portal_notification_follows_the_session() -> R {
        let (bus, _dir) = bare_bus()?;
        let mut f = fakes(&bus.address, false).await?;
        let (tx, mut cmds, task) = start(
            &bus.address,
            false,
            "Living Room",
            session(State::Playing, 1, "ep02.mkv"),
        );
        assert_eq!(
            f.call().await?,
            (
                "Register".into(),
                "io.github.wireless_cable.Sjurygg.Picker".into()
            )
        );
        let (m, add) = f.call().await?;
        assert_eq!(m, "Add");
        let id = add.split('|').next().ok_or("no id")?.to_owned();
        assert_eq!(
            add,
            format!(
                "{id}|Casting to Living Room|ep02.mkv · 2 of 5|pause=Pause,next=Next,stop=Stop|open"
            )
        );
        f.portal_action(&id, "pause").await?;
        assert!(matches!(
            command(&mut cmds).await,
            Some(SessionCommand::Pause)
        ));
        // An action of another notification is not ours.
        f.portal_action("other", "stop").await?;
        tx.send(session(State::Paused { inhibit: true }, 1, "ep02.mkv"))?;
        assert_eq!(
            f.call().await?.1,
            format!(
                "{id}|Casting to Living Room|ep02.mkv · 2 of 5|resume=Resume,next=Next,stop=Stop|open"
            )
        );
        f.portal_action(&id, "resume").await?;
        assert!(matches!(
            command(&mut cmds).await,
            Some(SessionCommand::Resume)
        ));
        f.portal_action(&id, "next").await?;
        assert!(matches!(
            command(&mut cmds).await,
            Some(SessionCommand::Next)
        ));
        tx.send(session(State::Playing, 2, "ep03.mkv"))?;
        assert_eq!(
            f.call().await?.1,
            format!(
                "{id}|Casting to Living Room|ep03.mkv · 3 of 5|pause=Pause,next=Next,stop=Stop|open"
            )
        );
        // The click: no player window yet, so no command.
        f.portal_action(&id, "open").await?;
        f.portal_action(&id, "stop").await?;
        assert!(matches!(
            command(&mut cmds).await,
            Some(SessionCommand::Stop)
        ));
        tx.send(session(State::Stopped, 2, "ep03.mkv"))?;
        assert_eq!(f.call().await?, ("Remove".into(), id));
        tokio::time::timeout(Duration::from_secs(5), task).await??;
        assert!(f.calls.try_recv().is_err(), "no other call");
        Ok(())
    }

    /// REQ-UI-030, REQ-DSC-011: a failed session shows why, with no buttons, and the notification stays.
    #[tokio::test]
    async fn it_ui_030_failed_session_shows_the_reason() -> R {
        let (bus, _dir) = bare_bus()?;
        let mut f = fakes(&bus.address, false).await?;
        let mut st = session(State::Connecting { attempt: 1 }, 0, "ep01.mkv");
        let (tx, _cmds, task) = start_as(
            "manual:172.20.0.7:46899",
            &bus.address,
            false,
            "Desk TV",
            st.clone(),
        );
        f.call().await?;
        let (m, add) = f.call().await?;
        assert_eq!(m, "Add");
        let id = add.split('|').next().ok_or("no id")?.to_owned();
        st.state = State::Failed;
        st.error = Some(crate::sessions::ErrorInfo {
            kind: sjurygg_core::session::SessionError::KeyChanged,
            item: None,
            reason: "manual:172.20.0.7:46899".into(),
        });
        tx.send(st)?;
        assert_eq!(
            f.call().await?.1,
            format!(
                "{id}|sjurygg cannot cast to Desk TV|Desk TV has a new key, and sjurygg does not trust it. \
                 Probably the TV app was installed again. To trust the new key, run sjurygg remove-device \
                 'manual:172.20.0.7:46899'. Then add the device again from its link or QR code, and cast again. If \
                 you did not install the TV app again, another device on the network may pretend to be the TV: then \
                 do not remove the device.||open"
            )
        );
        drop(tx);
        tokio::time::timeout(Duration::from_secs(5), task).await??;
        assert!(f.calls.try_recv().is_err(), "no Remove: the error stays");
        // A new cast to the device removes the error notification, then shows its own.
        let (_tx, _cmds, _task) = start_as(
            "manual:172.20.0.7:46899",
            &bus.address,
            false,
            "Desk TV",
            session(State::Playing, 0, "ep01.mkv"),
        );
        assert_eq!(f.call().await?.0, "Register");
        assert_eq!(f.call().await?, ("Remove".into(), id));
        assert_eq!(f.call().await?.0, "Add");
        Ok(())
    }

    /// An item that the TV stopped gets its own notification with the reason, with no buttons. It stays
    /// after the session. The cast notification goes on with the next item. A stopped last item also shows, and a
    /// second stopped item replaces the first.
    #[tokio::test]
    async fn it_cst_004_stopped_item_has_its_own_notification() -> R {
        let (bus, _dir) = bare_bus()?;
        let mut f = fakes(&bus.address, false).await?;
        let mut st = session(State::Playing, 0, "ep01.mkv");
        let (tx, _cmds, task) = start_as(
            "cast:ut026",
            &bus.address,
            false,
            "Living Room TV",
            st.clone(),
        );
        f.call().await?;
        let (m, add) = f.call().await?;
        assert_eq!(m, "Add");
        let id = add.split('|').next().ok_or("no id")?.to_owned();
        st.error = Some(crate::sessions::ErrorInfo {
            kind: sjurygg_core::session::SessionError::ItemStopped,
            item: Some(0),
            reason: "MEDIA_DECODE".into(),
        });
        st.current = Some(1);
        tx.send(st.clone())?;
        let (m, add) = f.call().await?;
        let (stopped, text) = add.split_once('|').ok_or("no id")?;
        assert_eq!(m, "Add");
        assert_ne!(stopped, id);
        assert_eq!(
            text,
            "Living Room TV stopped the media|Living Room TV stopped ep01.mkv (MEDIA_DECODE). sjurygg continues with \
             the next item.||open"
        );
        let (m, add) = f.call().await?;
        assert_eq!(
            (m.as_str(), add.split('|').next()),
            ("Add", Some(id.as_str()))
        );
        assert!(add.contains("ep02.mkv"), "{add}");
        // The last item stops. The error comes with the end of the session, in one state.
        // It replaces the first stopped notification (the same ID), and it stays after the session.
        st.state = State::Stopped;
        st.current = Some(4);
        if let Some(e) = &mut st.error {
            e.item = Some(4);
        }
        tx.send(st)?;
        let (m, add) = f.call().await?;
        assert_eq!(m, "Add");
        assert_eq!(
            add,
            format!(
                "{stopped}|Living Room TV stopped the media|Living Room TV stopped ep05.mkv (MEDIA_DECODE). The queue is \
                 at its end.||open"
            )
        );
        drop(tx);
        tokio::time::timeout(Duration::from_secs(5), task).await??;
        let rest: Vec<_> = std::iter::from_fn(|| f.calls.try_recv().ok()).collect();
        assert_eq!(rest, [("Remove".to_owned(), id)], "the error stays");
        Ok(())
    }

    /// REQ-UI-001, B3: in Flatpak no registry call; a hostile device name and title show no markup and no control
    /// or bidi character.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_ui_001_hostile_title_is_cleaned() -> R {
        let (bus, _dir) = bare_bus()?;
        let mut f = fakes(&bus.address, false).await?;
        let (tx, _cmds, task) = start(
            &bus.address,
            true,
            "TV\u{202e}<i>",
            session(State::Playing, 0, "<a href='x'>&amp;\n\u{2066}ep.mkv"),
        );
        let (m, add) = f.call().await?;
        assert_eq!(m, "Add", "Flatpak: no Register");
        let (_, rest) = add.split_once('|').ok_or("no id")?;
        assert_eq!(
            rest,
            "Casting to TV‹i›|‹a href='x'›＆amp;ep.mkv · 1 of 5|pause=Pause,next=Next,stop=Stop|open"
        );
        let id = add.split('|').next().ok_or("no id")?.to_owned();
        tx.send(session(State::Stopped, 0, "x"))?;
        assert_eq!(f.call().await?, ("Remove".into(), id));
        tokio::time::timeout(Duration::from_secs(5), task).await??;
        Ok(())
    }

    /// REQ-UI-001: when the registry refuses the app ID, the notification goes to `org.freedesktop.Notifications`.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_ui_001_fdo_when_the_registry_refuses() -> R {
        let (bus, _dir) = bare_bus()?;
        let mut f = fakes(&bus.address, true).await?;
        let (tx, mut cmds, task) = start(
            &bus.address,
            false,
            "TV",
            session(State::Playing, 0, "ep01.mkv"),
        );
        assert_eq!(f.call().await?.0, "Register");
        assert_eq!(
            f.call().await?,
            (
                "Notify".into(),
                "sjurygg|0|Casting to TV|ep01.mkv · 1 of 5|default,,pause,Pause,next,Next,stop,Stop|\
                 io.github.wireless_cable.Sjurygg.Picker|0"
                    .into()
            )
        );
        f.fdo_action(8, "stop").await?;
        // Another bus peer sends the same signal for ID 7: not the server, so not an action.
        let spoof = zbus::connection::Builder::address(bus.address.as_str())
            .build()
            .await?;
        spoof
            .emit_signal(
                None::<&str>,
                FDO_PATH,
                FDO,
                "ActionInvoked",
                &(7u32, "stop"),
            )
            .await?;
        f.fdo_action(7, "next").await?;
        assert!(
            matches!(command(&mut cmds).await, Some(SessionCommand::Next)),
            "only the action of ID 7"
        );
        tx.send(session(State::Playing, 1, "ep02.mkv"))?;
        assert_eq!(
            f.call().await?.1,
            "sjurygg|7|Casting to TV|ep02.mkv · 2 of 5|default,,pause,Pause,next,Next,stop,Stop|\
             io.github.wireless_cable.Sjurygg.Picker|0"
        );
        drop(tx);
        assert_eq!(f.call().await?, ("Close".into(), "7".into()));
        tokio::time::timeout(Duration::from_secs(5), task).await??;
        Ok(())
    }

    /// REQ-UI-001: a recast to the same device runs two sessions for a short time. Each one has its own
    /// notification: the end of the old one does not remove the new one, and an action goes to one session only.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_ui_001_recast_keeps_two_notifications_apart() -> R {
        let (bus, _dir) = bare_bus()?;
        let mut f = fakes(&bus.address, false).await?;
        let (old_tx, mut old_cmds, old) = start(
            &bus.address,
            true,
            "TV",
            session(State::Playing, 0, "ep01.mkv"),
        );
        let (_, a) = f.call().await?;
        let old_id = a.split('|').next().ok_or("no id")?.to_owned();
        let (_new_tx, mut new_cmds, _new) = start(
            &bus.address,
            true,
            "TV",
            session(State::Playing, 0, "ep01.mkv"),
        );
        let (_, a) = f.call().await?;
        let new_id = a.split('|').next().ok_or("no id")?.to_owned();
        assert_ne!(old_id, new_id);
        f.portal_action(&new_id, "pause").await?;
        assert!(matches!(
            command(&mut new_cmds).await,
            Some(SessionCommand::Pause)
        ));
        old_tx.send(session(State::Stopped, 0, "ep01.mkv"))?;
        assert_eq!(f.call().await?, ("Remove".into(), old_id));
        tokio::time::timeout(Duration::from_secs(5), old).await??;
        assert!(
            old_cmds.try_recv().is_err(),
            "the old session got no action"
        );
        assert!(f.calls.try_recv().is_err(), "the new notification stays");
        Ok(())
    }

    /// REQ-UI-001: a server error loses one update, not the notification. The next state change tries again, and
    /// a notification that never showed gets no `CloseNotification(0)`.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_ui_001_server_error_tries_again() -> R {
        let (bus, _dir) = bare_bus()?;
        let mut f = fakes(&bus.address, true).await?;
        f.fdo_fail.store(1, Ordering::Relaxed);
        let (tx, _cmds, task) = start(
            &bus.address,
            false,
            "TV",
            session(State::Playing, 0, "ep01.mkv"),
        );
        assert_eq!(f.call().await?.0, "Register");
        assert!(f.call().await?.1.starts_with("sjurygg|0|"), "fails");
        tx.send(session(State::Playing, 0, "ep01.mkv"))?;
        assert!(
            f.call().await?.1.starts_with("sjurygg|0|"),
            "again, and shows"
        );
        tx.send(session(State::Stopped, 0, "ep01.mkv"))?;
        assert_eq!(f.call().await?, ("Close".into(), "7".into()));
        tokio::time::timeout(Duration::from_secs(5), task).await??;

        // A server that fails every time: no Close of ID 0 at the end.
        f.fdo_fail.store(u32::MAX, Ordering::Relaxed);
        let (tx, _cmds, task) = start(
            &bus.address,
            false,
            "TV",
            session(State::Playing, 0, "ep01.mkv"),
        );
        assert_eq!(f.call().await?.0, "Register");
        assert_eq!(f.call().await?.0, "Notify");
        tx.send(session(State::Stopped, 0, "ep01.mkv"))?;
        tokio::time::timeout(Duration::from_secs(5), task).await??;
        assert!(f.calls.try_recv().is_err(), "no CloseNotification");
        Ok(())
    }

    /// REQ-UI-001: a click on the notification starts `sjurygg-gtk --player -- <device ID>`, on the portal path
    /// ("open") and on the fdo path ("default", with the `ActivationToken` of the server). A second click while
    /// the first start runs starts nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_ui_001_click_opens_the_player() -> R {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let player = dir.path().join("sjurygg-gtk");
        let log = dir.path().join("args");
        // The player runs for 1 s, as a slow start does.
        std::fs::write(
            &player,
            format!(
                "#!/bin/sh\nprintf '%s|' \"$@\" \"token=$XDG_ACTIVATION_TOKEN\" >> '{0}'\necho >> '{0}'\nsleep 1\n",
                log.display()
            ),
        )?;
        std::fs::set_permissions(&player, std::fs::Permissions::from_mode(0o755))?;
        let read = || std::fs::read_to_string(&log).unwrap_or_default();
        let until = async |want: &str| -> R {
            for _ in 0..100 {
                if read() == want {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(format!("args {:?}, not {want:?}", read()).into())
        };
        let mut want = String::new();
        for refuse in [false, true] {
            let (bus, _bus_dir) = bare_bus()?;
            let mut f = fakes(&bus.address, refuse).await?;
            let (state_tx, state_rx) = watch::channel(session(State::Playing, 0, "ep01.mkv"));
            let (cmd_tx, mut cmds) = mpsc::channel(8);
            let n = Notifier {
                bus: Bus::Address(bus.address.clone()),
                flatpak: false,
                player: player.clone(),
            };
            let task = tokio::spawn(n.serve(
                "fcast:Living Room".into(),
                "Living Room".into(),
                false,
                state_rx,
                cmd_tx,
            ));
            assert_eq!(f.call().await?.0, "Register");
            let (m, a) = f.call().await?;
            let click = async |token: Option<&str>| -> R {
                if refuse {
                    if let Some(t) = token {
                        f.conn
                            .emit_signal(None::<&str>, FDO_PATH, FDO, "ActivationToken", &(7u32, t))
                            .await?;
                    }
                    f.fdo_action(7, "default").await
                } else {
                    let id = a.split('|').next().ok_or("no id")?;
                    f.portal_action(id, "open").await
                }
            };
            assert_eq!(m, if refuse { "Notify" } else { "Add" });
            click(Some("tok1")).await?;
            // The portal gives no token; the fdo server does.
            want += if refuse {
                "--player|--|fcast:Living Room|token=tok1|\n"
            } else {
                "--player|--|fcast:Living Room|token=|\n"
            };
            until(&want).await?;
            // A second click while the first start runs: nothing.
            click(None).await?;
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(read(), want, "one start at a time");
            // After the first start ends, a click starts again, without the old token. Under the gate load the
            // first start can end later than a fixed wait: click again until a start occurs. A click while a start
            // runs starts nothing, so this gives one start.
            want += "--player|--|fcast:Living Room|token=|\n";
            for _ in 0..50 {
                click(None).await?;
                tokio::time::sleep(Duration::from_millis(200)).await;
                if read() == want {
                    break;
                }
            }
            until(&want).await?;
            assert!(cmds.try_recv().is_err(), "a click is no session command");
            drop(state_tx);
            tokio::time::timeout(Duration::from_secs(5), task).await??;
        }
        Ok(())
    }

    /// REQ-UI-002: with the setting "Open player window when casting", the session start opens the player window
    /// once, also when no notification server answers. The default (no window) is in
    /// `it_ui_001_click_opens_the_player`: there, only a click starts the player.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_ui_002_setting_opens_the_player_at_the_start() -> R {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let player = dir.path().join("sjurygg-gtk");
        let log = dir.path().join("args");
        std::fs::write(
            &player,
            format!(
                "#!/bin/sh\nprintf '%s|' \"$@\" >> '{0}'\necho >> '{0}'\n",
                log.display()
            ),
        )?;
        std::fs::set_permissions(&player, std::fs::Permissions::from_mode(0o755))?;
        // A bus with no notification server: the notification fails, the window opens.
        let (bus, _bus_dir) = bare_bus()?;
        let (state_tx, state_rx) = watch::channel(session(State::Playing, 0, "ep01.mkv"));
        let (cmd_tx, _cmds) = mpsc::channel(8);
        let n = Notifier {
            bus: Bus::Address(bus.address.clone()),
            flatpak: false,
            player,
        };
        let task = tokio::spawn(n.serve("cast:tv".into(), "TV".into(), true, state_rx, cmd_tx));
        let mut args = String::new();
        for _ in 0..100 {
            args = std::fs::read_to_string(&log).unwrap_or_default();
            if !args.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(args, "--player|--|cast:tv|\n");
        tokio::time::timeout(Duration::from_secs(5), task).await??;
        drop(state_tx);
        Ok(())
    }
}
