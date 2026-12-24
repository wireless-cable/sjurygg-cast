//! The player window of KDE Plasma (REQ-UI-011, mockup 7): the `Player` object for `qml/Main.qml`. The session
//! list and the watch of one session are the tasks of `sjurygg_ui_model::follow`, as in the GTK window. They run on
//! the tokio runtime and send each event to the Qt thread (`cxx_qt::Threading`).

use core::pin::Pin;

use crate::bridge::qobject;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};

use cxx_qt::{CxxQtType, Threading};
use cxx_qt_lib::{QString, QStringList};
use sjurygg_dbus::{Error, ErrorAction, ErrorText, Session1Proxy, SessionStatus, error_text};
use sjurygg_ui_model as model;
use sjurygg_ui_model::firewall;
use sjurygg_ui_model::follow::{self, Event, SessionRow, follow_sessions, watch};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use crate::tr;

/// The bus name of the one Qt player window in the session. The GTK window has its own name (`…Sjurygg.Player`).
pub const BUS_NAME: &str = "io.github.wireless_cable.Sjurygg.QtPlayer";
/// The interface and the path of `Show` of each Qt window with one instance: the player and the preferences. Each
/// window has its own bus name.
const INTERFACE: &str = "io.github.wireless_cable.Sjurygg.QtWindow";
const PATH: &str = "/io/github/wireless_cable/Sjurygg/QtWindow";

/// What a `Show` call does: the window sets it when it starts.
type Show = Box<dyn Fn(String) + Send>;
static SHOW: Mutex<Option<Show>> = Mutex::new(None);

/// Sets what a `Show` call of a later start does. It gets the device ID of the later command line.
pub fn on_show(f: impl Fn(String) + Send + 'static) {
    if let Ok(mut s) = SHOW.lock() {
        *s = Some(Box::new(f));
    }
}

struct Instance;

/// The longest device ID that `Show` takes.
const MAX_DEVICE: usize = 256;

#[zbus::interface(name = "io.github.wireless_cable.Sjurygg.QtWindow")]
impl Instance {
    /// Shows the window, and the session of `device` when it is not empty. A device ID longer than
    /// [`MAX_DEVICE`] is not valid: the window only comes to the front.
    fn show(&self, mut device: String) {
        if device.len() > MAX_DEVICE {
            device.clear();
        }
        if let Ok(s) = SHOW.lock()
            && let Some(show) = s.as_ref()
        {
            show(device);
        }
    }
}

/// Takes the bus name `name` of the window (`DoNotQueue`). `None`: another window has the name; it got the device of
/// this command line, so this program can stop. The connection keeps the name while it is open.
pub async fn single_instance(
    name: &'static str,
    device: &str,
) -> zbus::Result<Option<zbus::Connection>> {
    use zbus::fdo::{RequestNameFlags, RequestNameReply};
    let conn = zbus::connection::Builder::session()
        .serve_at(PATH, Instance)
        .build()
        .await?;
    // zbus gives `NameTaken` for the reply `Exists`.
    match conn
        .request_name_with_flags(name, RequestNameFlags::DO_NOT_QUEUE)
        .await
    {
        Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => Ok(Some(conn)),
        Ok(RequestNameReply::Exists | RequestNameReply::InQueue) | Err(zbus::Error::NameTaken) => {
            let body = (device,);
            let call = conn.call_method(Some(name), PATH, Some(INTERFACE), "Show", &body);
            tokio::time::timeout(std::time::Duration::from_secs(5), call)
                .await
                .map_err(|_| zbus::Error::Failure(format!("{name}: no answer to Show in 5 s")))??;
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// The runtime of the D-Bus tasks. `main` sets it before the window loads.
pub static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

/// The state of the window that QML does not see.
#[derive(Default)]
pub struct Inner {
    conn: Option<zbus::Connection>,
    events: Option<mpsc::UnboundedSender<Event>>,
    sessions: Vec<SessionRow>,
    shown: Option<SessionRow>,
    /// The device of a command line, until its session shows.
    wanted: Option<String>,
    /// Each shown session has a new generation; events of an older one are dropped.
    generation: u64,
    watch: Option<AbortHandle>,
    proxy: Option<Session1Proxy<'static>>,
    status: SessionStatus,
    subtitle_ids: Vec<String>,
    /// The last `FetchBlocked` of the shown session (REQ-NET-011).
    blocked: Option<firewall::Blocked>,
    /// What the open dialog shows: a copy of `blocked` from when it opened.
    dialog: Option<firewall::Blocked>,
    /// An `OpenFirewallPort` call runs.
    opening: bool,
}

#[derive(Default)]
pub struct PlayerRust {
    pub(crate) devices: QStringList,
    pub(crate) device_index: i32,
    pub(crate) has_session: bool,
    pub(crate) message: QString,
    pub(crate) explanation: QString,
    pub(crate) title: QString,
    pub(crate) transcode: QString,
    pub(crate) position: f64,
    pub(crate) duration: f64,
    pub(crate) position_text: QString,
    pub(crate) duration_text: QString,
    pub(crate) volume: f64,
    pub(crate) resume: bool,
    pub(crate) can_play_pause: bool,
    pub(crate) can_previous: bool,
    pub(crate) can_next: bool,
    pub(crate) can_stop: bool,
    pub(crate) can_seek: bool,
    pub(crate) can_volume: bool,
    pub(crate) can_subtitles: bool,
    pub(crate) subtitles: QStringList,
    pub(crate) subtitle_index: i32,
    pub(crate) queue: QStringList,
    pub(crate) queue_current: i32,
    pub(crate) error: QString,
    pub(crate) error_ffmpeg: bool,
    pub(crate) error_open_port: bool,
    pub(crate) firewall_why: QString,
    pub(crate) firewall_commands: QString,
    pub(crate) can_open_port: bool,
    pub(crate) self_check: bool,
    pub(crate) inner: Inner,
}

pub(crate) fn list(items: impl IntoIterator<Item = String>) -> QStringList {
    let mut l = QStringList::default();
    for s in items {
        l.append(QString::from(&s));
    }
    l
}

fn index(i: Option<usize>) -> i32 {
    i.and_then(|i| i32::try_from(i).ok()).unwrap_or(-1)
}

impl qobject::Player {
    pub fn start(mut self: Pin<&mut Self>) {
        let Some(rt) = RUNTIME.get() else {
            return;
        };
        // ponytail: the daemon has no volume property, so the slider starts at 100 % and shows only what the user
        // set (as in the GTK window).
        self.as_mut().set_volume(1.0);
        self.as_mut()
            .set_self_check(crate::SELF_CHECK.load(Ordering::Relaxed));
        crate::LOADED.store(true, Ordering::Relaxed);
        let qt = self.qt_thread();
        on_show(move |device| {
            let _ = qt.queue(move |mut p| {
                p.as_mut().want(&QString::from(&device));
                p.raise_window();
            });
        });
        let device = QString::from(crate::DEVICE.get().map_or("", String::as_str));
        self.as_mut().want(&device);
        let (tx, mut rx) = mpsc::unbounded_channel();
        self.as_mut().rust_mut().inner.events = Some(tx.clone());
        let qt = self.qt_thread();
        rt.spawn(async move {
            while let Some(e) = rx.recv().await {
                if qt.queue(move |p| p.on_event(e)).is_err() {
                    return;
                }
            }
        });
        let qt = self.qt_thread();
        rt.spawn(async move {
            match zbus::Connection::session().await {
                Ok(conn) => {
                    let c = conn.clone();
                    // Queued before the first event of `follow_sessions`: the Qt thread keeps the order.
                    if qt.queue(move |p| p.rust_mut().inner.conn = Some(c)).is_ok() {
                        follow_sessions(conn, tx).await;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Event::Down(format!("{e:?}")));
                }
            }
        });
    }

    pub fn want(mut self: Pin<&mut Self>, device: &QString) {
        let device = device.to_string();
        if !device.is_empty() {
            self.as_mut().rust_mut().inner.wanted = Some(device);
        }
        self.pick();
    }

    pub fn choose_device(mut self: Pin<&mut Self>, index: i32) {
        let row = usize::try_from(index)
            .ok()
            .and_then(|i| self.rust().inner.sessions.get(i).cloned());
        if let Some(r) = row {
            // The user chose: an older command line no longer decides.
            self.as_mut().rust_mut().inner.wanted = None;
            self.show(r);
        }
    }

    pub fn play_pause(self: Pin<&mut Self>) {
        let resume = model::controls(&self.rust().inner.status).resume;
        self.call(move |p| {
            Box::pin(async move {
                if resume {
                    p.resume().await
                } else {
                    p.pause().await
                }
            })
        });
    }

    pub fn previous(self: Pin<&mut Self>) {
        self.call(|p| Box::pin(async move { p.previous().await }));
    }

    pub fn next(self: Pin<&mut Self>) {
        self.call(|p| Box::pin(async move { p.next().await }));
    }

    pub fn stop(self: Pin<&mut Self>) {
        self.call(|p| Box::pin(async move { p.stop().await }));
    }

    pub fn seek(mut self: Pin<&mut Self>, seconds: f64) {
        self.as_mut().rust_mut().inner.status.position = seconds;
        self.call(move |p| Box::pin(async move { p.seek(seconds).await }));
    }

    pub fn set_level(self: Pin<&mut Self>, level: f64) {
        self.call(move |p| Box::pin(async move { p.set_volume(level).await }));
    }

    pub fn choose_subtitle(mut self: Pin<&mut Self>, index: i32) {
        let id = usize::try_from(index)
            .ok()
            .and_then(|i| self.rust().inner.subtitle_ids.get(i).cloned());
        if let Some(id) = id {
            self.as_mut().set_subtitle_index(index);
            self.call(move |p| Box::pin(async move { p.set_text_track(&id).await }));
        }
    }

    pub fn tick(mut self: Pin<&mut Self>) {
        let (state, pos, dur) = {
            let s = &self.rust().inner.status;
            (s.state.clone(), s.position, s.duration)
        };
        let now = model::tick(&state, pos, dur);
        if now != pos {
            self.as_mut().rust_mut().inner.status.position = now;
            self.as_mut().set_position(now);
            self.as_mut()
                .set_position_text(QString::from(&model::time(now)));
        }
    }

    pub fn dismiss_error(self: Pin<&mut Self>) {
        self.set_error(QString::default());
    }

    /// The preferences window of this program: `sjurygg-qt --preferences`.
    pub fn configure(self: Pin<&mut Self>) {
        let program =
            std::env::current_exe().unwrap_or_else(|_| sjurygg_dbus::locate("sjurygg-qt"));
        match std::process::Command::new(&program)
            .arg("--preferences")
            .spawn()
        {
            // A thread waits for the end, so that no zombie process stays.
            Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
            Err(e) => {
                eprintln!("sjurygg-qt: {}: {e}", program.display());
                self.show_error(ErrorText {
                    text: tr("sjurygg cannot open the preferences window."),
                    action: ErrorAction::Dismiss,
                });
            }
        }
    }

    pub fn ffmpeg_help(&self) -> QString {
        QString::from(&format!(
            "{}\n\n{}{}",
            tr(model::FFMPEG_WHY),
            model::ffmpeg_commands(tr),
            tr(model::FFMPEG_DETAILS)
        ))
    }

    pub fn show_firewall(mut self: Pin<&mut Self>) {
        let Some(b) = self.rust().inner.blocked.clone() else {
            return;
        };
        self.as_mut().set_firewall_why(QString::from(&b.why(tr)));
        self.as_mut()
            .set_firewall_commands(QString::from(&b.commands(tr)));
        self.as_mut().set_can_open_port(b.zone.is_some());
        self.as_mut().rust_mut().inner.dialog = Some(b);
        self.firewall_open();
    }

    pub fn open_firewall_port(mut self: Pin<&mut Self>) {
        let dialog = self.as_mut().rust_mut().get_mut().inner.dialog.take();
        let (Some(rt), Some(b)) = (RUNTIME.get(), dialog) else {
            return;
        };
        if std::mem::replace(&mut self.as_mut().rust_mut().get_mut().inner.opening, true) {
            return;
        }
        self.as_mut().show_error(ErrorText {
            text: tr(firewall::OPENING),
            action: ErrorAction::Dismiss,
        });
        let generation = self.rust().inner.generation;
        let qt = self.qt_thread();
        rt.spawn(async move {
            let r = b.open().await;
            let _ = qt.queue(move |mut p| {
                p.as_mut().rust_mut().get_mut().inner.opening = false;
                // The window shows another session now: the result is not for its banner.
                if p.rust().inner.generation == generation {
                    p.show_error(b.result(Some(r), tr));
                }
            });
        });
    }

    /// The banner: the text and its action button.
    fn show_error(mut self: Pin<&mut Self>, e: ErrorText) {
        self.as_mut()
            .set_error_ffmpeg(e.action == ErrorAction::InstallFfmpeg);
        self.as_mut()
            .set_error_open_port(e.action == ErrorAction::OpenPort);
        self.set_error(QString::from(&e.text));
    }

    pub fn tr(&self, text: &QString) -> QString {
        QString::from(&tr(&text.to_string()))
    }

    /// Calls the shown session on the runtime. An error shows in the window.
    fn call(
        self: Pin<&mut Self>,
        f: impl FnOnce(
            Session1Proxy<'static>,
        ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), Error>> + Send>>
        + Send
        + 'static,
    ) {
        let (Some(rt), Some(proxy), Some(events)) = (
            RUNTIME.get(),
            self.rust().inner.proxy.clone(),
            self.rust().inner.events.clone(),
        ) else {
            return;
        };
        let generation = self.rust().inner.generation;
        rt.spawn(async move {
            if let Err(e) = f(proxy).await {
                let _ = events.send(Event::CallFailed(generation, e));
            }
        });
    }

    fn on_event(mut self: Pin<&mut Self>, e: Event) {
        let generation = self.rust().inner.generation;
        match e {
            Event::Sessions(rows) => {
                let names = rows.iter().map(|r| r.name.clone());
                self.as_mut().set_devices(list(names));
                self.as_mut().rust_mut().inner.sessions = rows;
                self.pick();
            }
            Event::Status(g, s) if g == generation => self.apply(s),
            Event::Error(g, code, args) if g == generation => {
                let next = model::has_next(&self.rust().inner.status);
                let name = self.device_name();
                let mut text = error_text(&code, &args, &name, next, tr);
                let path = self.rust().inner.shown.as_ref().map(|r| r.path.clone());
                // Only a new FetchBlocked replaces the value for the dialog: another error during the open keeps it.
                if code == firewall::FETCH_BLOCKED {
                    let b = firewall::Blocked::of_error(&code, &args, path, &mut text);
                    self.as_mut().rust_mut().inner.blocked = b;
                }
                self.show_error(text);
            }
            Event::CallFailed(g, e) if g == generation => self.show_error(ErrorText {
                text: model::explain(&e, tr),
                action: ErrorAction::Dismiss,
            }),
            Event::Down(why) => self.down(&why),
            _ => {}
        }
    }

    /// Starts a new generation: the watch of the old session stops, and its late events are dropped. The firewall
    /// dialog of the old session closes: after a daemon restart, a new session can have the same path.
    fn new_generation(mut self: Pin<&mut Self>) -> u64 {
        let inner = &mut self.as_mut().rust_mut().get_mut().inner;
        if let Some(w) = inner.watch.take() {
            w.abort();
        }
        inner.generation += 1;
        inner.blocked = None;
        inner.dialog = None;
        let generation = inner.generation;
        self.firewall_close();
        generation
    }

    /// The daemon does not answer. When it is back, the session list shows the same device again.
    fn down(mut self: Pin<&mut Self>, reason: &str) {
        eprintln!("sjurygg-qt: {reason}");
        self.as_mut().new_generation();
        let inner = &mut self.as_mut().rust_mut().get_mut().inner;
        inner.wanted = follow::wanted_after_down(inner.wanted.take(), inner.shown.take());
        inner.proxy = None;
        inner.sessions.clear();
        inner.status = SessionStatus::default();
        self.as_mut().set_devices(QStringList::default());
        self.as_mut().set_has_session(false);
        self.as_mut().set_error(QString::default());
        self.as_mut().set_explanation(QString::default());
        self.set_message(QString::from(&tr(model::NOT_RUNNING)));
    }

    /// Shows the wanted device, else the shown one, else the first session.
    fn pick(mut self: Pin<&mut Self>) {
        let inner = &mut self.as_mut().rust_mut().get_mut().inner;
        let row = follow::pick(&inner.sessions, &mut inner.wanted, inner.shown.as_ref());
        let connected = inner.conn.is_some();
        match row {
            Some(r) => self.show(r),
            None => {
                self.as_mut().new_generation();
                self.as_mut().rust_mut().inner.shown = None;
                self.as_mut().rust_mut().inner.proxy = None;
                self.as_mut().set_has_session(false);
                self.as_mut().set_error(QString::default());
                if connected {
                    self.as_mut()
                        .set_message(QString::from(&tr(model::NOTHING_CASTING)));
                    self.set_explanation(QString::from(&tr(model::CAST_HINT)));
                }
            }
        }
    }

    fn show(mut self: Pin<&mut Self>, row: SessionRow) {
        let at = self
            .rust()
            .inner
            .sessions
            .iter()
            .position(|r| r.path == row.path);
        self.as_mut().set_device_index(index(at));
        if self
            .rust()
            .inner
            .shown
            .as_ref()
            .is_some_and(|s| s.path == row.path)
        {
            return;
        }
        let (Some(rt), Some(conn), Some(events)) = (
            RUNTIME.get(),
            self.rust().inner.conn.clone(),
            self.rust().inner.events.clone(),
        ) else {
            return;
        };
        let generation = self.as_mut().new_generation();
        {
            let inner = &mut self.as_mut().rust_mut().get_mut().inner;
            inner.shown = Some(row.clone());
            inner.status = SessionStatus::default();
            inner.proxy = None;
            inner.subtitle_ids.clear();
        }
        self.as_mut().set_error(QString::default());
        let qt = self.qt_thread();
        let task = rt.spawn(async move {
            let built = async {
                Session1Proxy::builder(&conn)
                    .path(row.path.clone())
                    .cache_properties(zbus::proxy::CacheProperties::No)
                    .build()
                    .await
            };
            let proxy = match built.await {
                Ok(p) => p,
                Err(e) => {
                    let _ = events.send(Event::CallFailed(generation, Error::ZBus(e)));
                    return;
                }
            };
            let p = proxy.clone();
            let _ = qt.queue(move |mut w| {
                if w.rust().inner.generation == generation {
                    w.as_mut().rust_mut().inner.proxy = Some(p);
                    w.set_has_session(true);
                }
            });
            watch(proxy, generation, events).await;
        });
        self.as_mut().rust_mut().inner.watch = Some(task.abort_handle());
    }

    fn apply(mut self: Pin<&mut Self>, s: SessionStatus) {
        let old = std::mem::replace(
            &mut self.as_mut().rust_mut().get_mut().inner.status,
            s.clone(),
        );
        let c = model::controls(&s);
        self.as_mut().set_title(QString::from(&s.item));
        let transcode = if s.transcode {
            tr(model::CONVERTING)
        } else {
            String::new()
        };
        self.as_mut().set_transcode(QString::from(&transcode));
        self.as_mut().set_duration(s.duration.max(1.0));
        self.as_mut().set_position(s.position);
        self.as_mut()
            .set_position_text(QString::from(&model::time(s.position)));
        self.as_mut()
            .set_duration_text(QString::from(&model::time(s.duration)));
        self.as_mut().set_resume(c.resume);
        self.as_mut().set_can_play_pause(c.play_pause);
        self.as_mut().set_can_previous(c.previous);
        self.as_mut().set_can_next(c.next);
        self.as_mut().set_can_stop(c.stop);
        self.as_mut().set_can_seek(c.seek);
        self.as_mut().set_can_volume(c.volume);
        self.as_mut().set_can_subtitles(c.subtitles);
        let update = model::subtitle_update(
            &old,
            &s,
            &self.rust().inner.subtitle_ids,
            usize::try_from(self.rust().subtitle_index).ok(),
            tr,
        );
        if let Some((choices, at)) = update {
            self.as_mut()
                .set_subtitles(list(choices.iter().map(|(_, l)| l.clone())));
            self.as_mut().rust_mut().inner.subtitle_ids =
                choices.into_iter().map(|(id, _)| id).collect();
            self.as_mut().set_subtitle_index(index(Some(at)));
        }
        if old.queue != s.queue || old.item != s.item {
            let rows = model::queue_rows(&s);
            let current = rows.iter().position(|(_, playing)| *playing);
            self.as_mut()
                .set_queue(list(rows.into_iter().map(|(t, _)| t)));
            self.as_mut().set_queue_current(index(current));
        }
    }

    fn device_name(&self) -> String {
        self.rust()
            .inner
            .shown
            .as_ref()
            .map(|r| r.name.clone())
            .unwrap_or_default()
    }
}
