//! The suspend inhibit of REQ-CST-030 (ARCHITECTURE.md §3.6). Each session publishes `SessionState::inhibit`; the
//! daemon holds one inhibit while at least one session wants it. Outside Flatpak it asks logind on the system bus
//! first, and the Inhibit portal only when logind fails. In Flatpak the portal comes first.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use futures_util::StreamExt;
use sjurygg_dbus::zbus::{self, Connection};
use sjurygg_dbus::zbus::{OwnedFd, OwnedObjectPath, OwnedVariant, Variant};
use tokio::sync::{mpsc, oneshot, watch};

use crate::bus::Bus;
use crate::sessions::SessionState;

const REASON: &str = "Casting to a TV";
/// `flags` of `org.freedesktop.portal.Inhibit.Inhibit`: 4 is "suspend".
const SUSPEND: u32 = 4;
const PORTAL: &str = "org.freedesktop.portal.Desktop";
const REQUESTS: &str = "/org/freedesktop/portal/desktop/request";

/// The time limits of the inhibit task.
#[derive(Clone, Copy)]
struct Limits {
    /// Each portal and logind call. A method that does not answer counts as missing: the other method follows.
    call: Duration,
    /// How long a portal request that missed `call` can still answer. A late handle gets `Close`: GNOME keeps the
    /// inhibit of gnome-session when the caller goes away without `Close` (owner check).
    /// ponytail: an answer after this time leaks that inhibit until the session ends.
    late: Duration,
    /// While a session wants the inhibit and no method gave it, the next request comes after this time.
    retry: Duration,
}

const LIMITS: Limits = Limits {
    call: Duration::from_secs(5),
    late: Duration::from_secs(60),
    retry: Duration::from_secs(60),
};

async fn limited<T>(limit: Duration, f: impl Future<Output = zbus::Result<T>>) -> zbus::Result<T> {
    tokio::time::timeout(limit, f)
        .await
        .map_err(|_| zbus::Error::Failure(format!("no answer in {limit:?}")))?
}

/// Logs `text` as a warning once for each daemon: a failure that repeats at each session gives one line.
fn once(seen: &AtomicBool, text: &str) {
    if !seen.swap(true, Ordering::Relaxed) {
        tracing::warn!("{text}");
    }
}

/// A handle to the inhibit task.
#[derive(Clone)]
pub struct Inhibitor {
    tx: mpsc::UnboundedSender<bool>,
}

enum Held {
    /// The portal keeps the inhibit until `Close` on the request.
    Portal(Connection, OwnedObjectPath),
    /// logind keeps the inhibit while the file descriptor is open.
    Logind(OwnedFd),
}

#[derive(Clone, Copy)]
enum Method {
    Logind,
    Portal,
}

impl Inhibitor {
    /// `portal` is the session bus, `logind` the system bus. sjurygg runs in Flatpak when `flatpak_info` exists
    /// (`/.flatpak-info`).
    pub fn spawn(portal: Bus, logind: Bus, flatpak_info: &Path) -> Self {
        Self::spawn_with(portal, logind, flatpak_info, LIMITS)
    }

    fn spawn_with(portal: Bus, logind: Bus, flatpak_info: &Path, limits: Limits) -> Self {
        let order = if flatpak_info.exists() {
            [Method::Portal, Method::Logind]
        } else {
            [Method::Logind, Method::Portal]
        };
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(run(portal, logind, order, limits, rx));
        Self { tx }
    }

    /// Follows one session: hold while its state asks for the inhibit, release when the session ends.
    pub fn track(&self, mut state: watch::Receiver<SessionState>) {
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let mut held = false;
            loop {
                let want = state.borrow_and_update().inhibit;
                if want != held {
                    held = want;
                    if tx.send(want).is_err() {
                        return;
                    }
                }
                if state.changed().await.is_err() {
                    break;
                }
            }
            if held {
                let _ = tx.send(false);
            }
        });
    }
}

/// `true` from a session that starts to want the inhibit, `false` from one that stops. A stop never makes a call.
/// While a session wants the inhibit and no method gave it, the task asks again when a session starts, and after
/// `limits.retry` (a logind restart at the first item of a long cast).
async fn run(
    portal: Bus,
    logind: Bus,
    order: [Method; 2],
    limits: Limits,
    mut rx: mpsc::UnboundedReceiver<bool>,
) {
    let mut count = 0usize;
    let mut held: Option<Held> = None;
    let mut logged = Logged::default();
    loop {
        let next = if count > 0 && held.is_none() {
            tokio::select! {
                m = rx.recv() => m,
                () = tokio::time::sleep(limits.retry) => {
                    held = acquire(&portal, &logind, order, limits, &mut logged).await;
                    continue;
                }
            }
        } else {
            rx.recv().await
        };
        let Some(want) = next else { break };
        count = if want {
            count + 1
        } else {
            count.saturating_sub(1)
        };
        if want && held.is_none() {
            held = acquire(&portal, &logind, order, limits, &mut logged).await;
        } else if count == 0
            && let Some(h) = held.take()
        {
            release(h, limits).await;
        }
    }
    if let Some(h) = held {
        release(h, limits).await;
    }
}

/// The failure texts in the log, so that a failure that repeats gives one line.
#[derive(Default)]
struct Logged {
    /// A method failed and the other one held the inhibit (info, once for each daemon).
    fallback: HashSet<String>,
    /// No method held the inhibit (warn). Cleared when a method holds it: a later failure is logged again.
    none: HashSet<String>,
}

async fn acquire(
    portal: &Bus,
    logind: &Bus,
    order: [Method; 2],
    limits: Limits,
    logged: &mut Logged,
) -> Option<Held> {
    let mut failed: Vec<String> = Vec::new();
    for m in order {
        let (name, r) = match m {
            Method::Logind => ("logind", limited(limits.call, by_logind(logind)).await),
            Method::Portal => ("the Inhibit portal", by_portal(portal, limits).await),
        };
        match r {
            Ok(h) => {
                for text in failed {
                    if logged.fallback.insert(text.clone()) {
                        tracing::info!("{text}");
                    }
                }
                logged.none.clear();
                tracing::info!("suspend inhibit held through {name}");
                return Some(h);
            }
            Err(e) => failed.push(format!("no suspend inhibit through {name}: {e}")),
        }
    }
    failed.push("no suspend inhibit: the computer can go to sleep during a cast".into());
    for text in failed {
        if logged.none.insert(text.clone()) {
            tracing::warn!("{text}");
        }
    }
    None
}

/// The portal request in its own task: the inhibit holds only after `Response` 0. When the answer misses
/// `limits.call`, the task closes a late handle.
async fn by_portal(bus: &Bus, limits: Limits) -> zbus::Result<Held> {
    static LATE: AtomicBool = AtomicBool::new(false);
    let (tx, rx) = oneshot::channel();
    let bus = bus.clone();
    tokio::spawn(async move {
        let late = tokio::time::timeout(limits.late, portal_request(&bus, tx, limits)).await;
        if late.is_err() {
            let text = format!(
                "the Inhibit portal did not answer in {:?}: an inhibit that it gives later stays until sjuryggd stops",
                limits.late
            );
            once(&LATE, &text);
        }
    });
    match tokio::time::timeout(limits.call, rx).await {
        Ok(Ok(r)) => r,
        Ok(Err(_)) => Err(zbus::Error::Failure("the portal request stopped".into())),
        Err(_) => Err(zbus::Error::Failure(format!(
            "no answer in {:?}",
            limits.call
        ))),
    }
}

/// Sends the result of [`request`] on `tx`. A handle that nobody waits for any more gets `Close`.
async fn portal_request(bus: &Bus, mut tx: oneshot::Sender<zbus::Result<Held>>, limits: Limits) {
    match request(bus, &mut tx, limits).await {
        // Nobody waits: `request` closed what it had.
        Ok(None) => {}
        Ok(Some(h)) => {
            if let Err(Ok(late)) = tx.send(Ok(h)) {
                release(late, limits).await;
            }
        }
        Err(e) => {
            let _ = tx.send(Err(e));
        }
    }
}

/// Subscribes to `Response` from the portal before the call (the portal pattern), calls `Inhibit` and waits for
/// `Response` on the handle. Only `Response` 0 holds the inhibit. `None` when `tx` closed during the wait.
///
/// One subscription for all request paths of the portal's unique name: a portal before version 0.9 chooses its own
/// path, and a second subscription after the call could miss a `Response` that comes first. A signal from another
/// sender, or on another path, does not count. The connection is for this request only: on an error it closes, and
/// the bus removes its match rule.
async fn request(
    bus: &Bus,
    tx: &mut oneshot::Sender<zbus::Result<Held>>,
    limits: Limits,
) -> zbus::Result<Option<Held>> {
    static TOKEN: AtomicU32 = AtomicU32::new(0);
    let conn = bus.connect().await?;
    let token = format!("sjurygg{}", TOKEN.fetch_add(1, Ordering::Relaxed));
    let dbus = zbus::fdo::DBusProxy::new(&conn).await?;
    // An activatable portal that does not run yet has no owner: start it first. An error here (no service file)
    // shows in GetNameOwner.
    let _ = dbus
        .start_service_by_name(zbus::names::WellKnownName::try_from(PORTAL)?, 0)
        .await;
    let owner = dbus
        .get_name_owner(zbus::names::BusName::try_from(PORTAL)?)
        .await?;
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(owner.to_owned())
        .interface("org.freedesktop.portal.Request")
        .member("Response")
        .path_namespace(REQUESTS)
        .build()?;
    let mut responses =
        zbus::MessageStream::for_match_rule(rule, &conn, std::num::NonZeroUsize::new(64)).await?;
    let options = HashMap::from([
        ("reason", Variant::from(REASON)),
        ("handle_token", Variant::from(token.as_str())),
    ]);
    // The call goes on when nobody waits: a late handle must get `Close`.
    let reply = conn
        .call_method(
            Some(PORTAL),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.Inhibit"),
            "Inhibit",
            &("", SUSPEND, options),
        )
        .await?;
    let handle: OwnedObjectPath = reply.body().deserialize()?;
    let code = loop {
        tokio::select! {
            m = responses.next() => match m {
                Some(Ok(m)) if m.header().path().is_some_and(|p| p.as_str() == handle.as_str()) => {
                    break m.body().deserialize::<(u32, HashMap<String, OwnedVariant>)>()?.0;
                }
                Some(Ok(_)) => {}
                _ => return Err(zbus::Error::Failure("no Response".into())),
            },
            () = tx.closed() => {
                close(&conn, &handle, limits).await;
                return Ok(None);
            }
        }
    };
    if code != 0 {
        return Err(zbus::Error::Failure(format!(
            "the portal refused: Response {code}"
        )));
    }
    Ok(Some(Held::Portal(conn, handle)))
}

async fn by_logind(bus: &Bus) -> zbus::Result<Held> {
    let conn = bus.connect().await?;
    let reply = conn
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "Inhibit",
            &("sleep", "sjurygg", REASON, "block"),
        )
        .await?;
    let fd: OwnedFd = reply.body().deserialize()?;
    Ok(Held::Logind(fd))
}

async fn close(conn: &Connection, handle: &OwnedObjectPath, limits: Limits) {
    static FAILED: AtomicBool = AtomicBool::new(false);
    let r = limited(
        limits.call,
        conn.call_method(
            Some(PORTAL),
            handle.as_str(),
            Some("org.freedesktop.portal.Request"),
            "Close",
            &(),
        ),
    )
    .await;
    if let Err(e) = r {
        once(
            &FAILED,
            &format!("the Inhibit portal did not close the inhibit: {e}"),
        );
    }
}

async fn release(h: Held, limits: Limits) {
    match h {
        Held::Portal(conn, handle) => close(&conn, &handle, limits).await,
        // Closing the descriptor ends the logind inhibit.
        Held::Logind(fd) => drop(fd),
    }
    tracing::info!("suspend inhibit released");
}

#[cfg(all(test, feature = "it"))]
pub(crate) mod it {
    use super::*;
    use crate::dbus_api::it::bare_bus;
    use sjurygg_core::session::State;
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    type R = Result<(), Box<dyn std::error::Error>>;
    type Log = Arc<Mutex<Vec<String>>>;

    /// Answers `Inhibit` after `delay` with the handle that the real portal makes (sender and `handle_token`). Then
    /// it sends `Response` `code` on the handle, as the real portal does (checked on xdg-desktop-portal: 0, or 2 for
    /// a refused suspend inhibit).
    /// A `Response` 0 that the fake sends before its own: from another connection on the handle, or from the
    /// portal on another request path.
    #[derive(Clone, Default)]
    enum Stray {
        #[default]
        No,
        Foreign(Connection),
        WrongPath,
    }

    /// `code` `None`: no `Response`. `early`: the `Response` comes before the reply to `Inhibit`.
    #[derive(Clone, Default)]
    struct Opts {
        code: Option<u32>,
        delay: Duration,
        stray: Stray,
        early: bool,
    }

    struct FakePortal {
        log: Log,
        opts: Opts,
    }

    #[zbus::interface(name = "org.freedesktop.portal.Inhibit")]
    impl FakePortal {
        async fn inhibit(
            &self,
            window: String,
            flags: u32,
            options: HashMap<String, OwnedVariant>,
            #[zbus(header)] header: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &Connection,
        ) -> zbus::fdo::Result<OwnedObjectPath> {
            let text = |k: &str| {
                options
                    .get(k)
                    .and_then(|v| String::try_from(v.clone()).ok())
                    .unwrap_or_default()
            };
            if let Ok(mut log) = self.log.lock() {
                log.push(format!("Inhibit {window:?} {flags} {}", text("reason")));
            }
            tokio::time::sleep(self.opts.delay).await;
            let sender = header
                .sender()
                .map(|n| n.trim_start_matches(':').replace('.', "_"))
                .unwrap_or_default();
            let path = format!(
                "/org/freedesktop/portal/desktop/request/{sender}/{}",
                text("handle_token")
            );
            conn.object_server()
                .at(path.as_str(), FakeRequest(self.log.clone()))
                .await?;
            let respond = |conn: Connection, at: String, opts: Opts| async move {
                let ok: (u32, HashMap<String, OwnedVariant>) = (0, HashMap::new());
                let stray = match &opts.stray {
                    Stray::No => None,
                    Stray::Foreign(f) => Some((f.clone(), at.clone())),
                    Stray::WrongPath => Some((conn.clone(), format!("{REQUESTS}/x/other"))),
                };
                if let Some((from, path)) = stray {
                    let _ = from
                        .emit_signal(
                            None::<()>,
                            path.as_str(),
                            "org.freedesktop.portal.Request",
                            "Response",
                            &ok,
                        )
                        .await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                let Some(code) = opts.code else { return };
                if let Ok(iface) = conn.object_server().interface::<_, FakeRequest>(at).await {
                    let _ =
                        FakeRequest::response(iface.signal_emitter(), code, HashMap::new()).await;
                }
            };
            if self.opts.early {
                respond(conn.clone(), path.clone(), self.opts.clone()).await;
            } else {
                let (conn, at, opts) = (conn.clone(), path.clone(), self.opts.clone());
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    respond(conn, at, opts).await;
                });
            }
            OwnedObjectPath::try_from(path).map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
        }
    }

    struct FakeRequest(Log);

    #[zbus::interface(name = "org.freedesktop.portal.Request")]
    impl FakeRequest {
        fn close(&self) {
            if let Ok(mut log) = self.0.lock() {
                log.push("Close".into());
            }
        }
        #[zbus(signal)]
        async fn response(
            emitter: &zbus::object_server::SignalEmitter<'_>,
            response: u32,
            results: HashMap<String, OwnedVariant>,
        ) -> zbus::Result<()>;
    }

    /// Gives the sender one end of a socket pair and keeps the other: EOF on it shows that the sender closed its
    /// end. It refuses the first calls (the number in the counter) with an error.
    struct FakeLogind(Log, Fds, Arc<AtomicU32>);

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl FakeLogind {
        fn inhibit(
            &self,
            what: String,
            who: String,
            why: String,
            mode: String,
        ) -> zbus::fdo::Result<OwnedFd> {
            if let Ok(mut log) = self.0.lock() {
                log.push(format!("Inhibit {what} {who} {why} {mode}"));
            }
            if self
                .2
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err(zbus::fdo::Error::AccessDenied("refused".into()));
            }
            let (ours, theirs) =
                UnixStream::pair().map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
            if let Ok(mut keep) = self.1.lock() {
                keep.push(ours);
            }
            Ok(OwnedFd::from(std::os::fd::OwnedFd::from(theirs)))
        }
    }

    /// A logind that takes each call and never answers.
    struct HungLogind;

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl HungLogind {
        async fn inhibit(
            &self,
            _what: String,
            _who: String,
            _why: String,
            _mode: String,
        ) -> OwnedFd {
            std::future::pending().await
        }
    }

    /// A portal that takes each call and never answers.
    struct HungPortal;

    #[zbus::interface(name = "org.freedesktop.portal.Inhibit")]
    impl HungPortal {
        async fn inhibit(
            &self,
            _window: String,
            _flags: u32,
            _options: HashMap<String, OwnedVariant>,
        ) -> OwnedObjectPath {
            std::future::pending().await
        }
    }

    type Fds = Arc<Mutex<Vec<UnixStream>>>;

    async fn fake_portal(
        address: &str,
        code: u32,
        delay: Duration,
    ) -> Result<(Connection, Log), Box<dyn std::error::Error>> {
        let opts = Opts {
            code: Some(code),
            delay,
            ..Opts::default()
        };
        fake_portal_with(address, opts).await
    }

    async fn fake_portal_with(
        address: &str,
        opts: Opts,
    ) -> Result<(Connection, Log), Box<dyn std::error::Error>> {
        let log = Log::default();
        let portal = FakePortal {
            log: log.clone(),
            opts,
        };
        let conn = zbus::connection::Builder::address(address)
            .name("org.freedesktop.portal.Desktop")
            .serve_at("/org/freedesktop/portal/desktop", portal)
            .build()
            .await?;
        Ok((conn, log))
    }

    async fn fake_logind(
        address: &str,
        refuse: bool,
    ) -> Result<(Connection, Log, Fds), Box<dyn std::error::Error>> {
        fake_logind_refusing(address, if refuse { u32::MAX } else { 0 }).await
    }

    async fn fake_logind_refusing(
        address: &str,
        refuse: u32,
    ) -> Result<(Connection, Log, Fds), Box<dyn std::error::Error>> {
        let log = Log::default();
        let keep = Fds::default();
        let conn = zbus::connection::Builder::address(address)
            .name("org.freedesktop.login1")
            .serve_at(
                "/org/freedesktop/login1",
                FakeLogind(log.clone(), keep.clone(), Arc::new(AtomicU32::new(refuse))),
            )
            .build()
            .await?;
        Ok((conn, log, keep))
    }

    /// The Flatpak marker of a test: a file that exists, or a path that does not.
    struct Flatpak(Option<tempfile::NamedTempFile>);

    impl Flatpak {
        fn yes() -> std::io::Result<Self> {
            Ok(Self(Some(tempfile::NamedTempFile::new()?)))
        }
        fn no() -> Self {
            Self(None)
        }
        fn path(&self) -> PathBuf {
            self.0.as_ref().map_or_else(
                || "/nonexistent/.flatpak-info".into(),
                |f| f.path().to_owned(),
            )
        }
    }

    fn spawn(address: &str, flatpak: &Flatpak) -> Inhibitor {
        Inhibitor::spawn(
            Bus::Address(address.into()),
            Bus::Address(address.into()),
            &flatpak.path(),
        )
    }

    /// Short limits: 1 s for a call, 2 s for a late portal answer, 1 s to the next request.
    const SHORT: Limits = Limits {
        call: Duration::from_secs(1),
        late: Duration::from_secs(2),
        retry: Duration::from_secs(1),
    };

    fn spawn_short(address: &str, flatpak: &Flatpak) -> Inhibitor {
        Inhibitor::spawn_with(
            Bus::Address(address.into()),
            Bus::Address(address.into()),
            &flatpak.path(),
            SHORT,
        )
    }

    /// Checks that logind holds the inhibit, sends "no inhibit wanted" and checks that the descriptor closes.
    async fn held_then_released(tx: &watch::Sender<SessionState>, keep: &Fds) -> R {
        let mut ours = keep.lock().map_err(|_| "lock")?.pop().ok_or("no fd")?;
        ours.set_read_timeout(Some(Duration::from_millis(200)))?;
        let mut b = [0u8; 1];
        assert!(
            ours.read(&mut b).is_err(),
            "held: the sender keeps its end open"
        );
        // The pause timer fired: the session no longer wants the inhibit.
        tx.send(state(false))?;
        ours.set_read_timeout(Some(Duration::from_secs(2)))?;
        assert_eq!(ours.read(&mut b)?, 0, "released: the sender closed its end");
        Ok(())
    }

    fn state(inhibit: bool) -> SessionState {
        SessionState {
            end: None,
            state: if inhibit {
                State::Playing
            } else {
                State::Paused { inhibit: false }
            },
            queue: vec![],
            current: None,
            position: 0.0,
            duration: None,
            error: None,
            inhibit,
            transcode: false,
            text_tracks: Vec::new(),
        }
    }

    async fn settle() {
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    fn take(log: &Log) -> Vec<String> {
        log.lock()
            .map(|mut l| std::mem::take(&mut *l))
            .unwrap_or_default()
    }

    /// Waits until `log` has `n` entries, then takes them. A fixed wait fails when the gate load makes the call late.
    async fn taken(log: &Log, n: usize) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let start = Instant::now();
        while log.lock().map_err(|_| "lock")?.len() < n && start.elapsed() < Duration::from_secs(5)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(take(log))
    }

    /// Waits up to `limit` for a log entry. Returns the time.
    async fn first_entry(
        log: &Log,
        limit: Duration,
    ) -> Result<Duration, Box<dyn std::error::Error>> {
        let start = Instant::now();
        while log.lock().map_err(|_| "lock")?.is_empty() {
            if start.elapsed() > limit {
                return Err("no call".into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(start.elapsed())
    }

    const LOGIND_CALL: &str = "Inhibit sleep sjurygg Casting to a TV block";
    const PORTAL_CALL: &str = "Inhibit \"\" 4 Casting to a TV";

    /// REQ-CST-030: outside Flatpak, logind gets the call although the portal is there too.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_cst_030_logind_first_outside_flatpak() -> R {
        let (bus, _dir) = bare_bus()?;
        let (_portal, plog) = fake_portal(&bus.address, 0, Duration::ZERO).await?;
        let (_logind, log, keep) = fake_logind(&bus.address, false).await?;
        let inh = spawn(&bus.address, &Flatpak::no());
        let (tx, rx) = watch::channel(state(false));
        inh.track(rx);
        tx.send(state(true))?;
        assert_eq!(taken(&log, 1).await?, [LOGIND_CALL]);
        held_then_released(&tx, &keep).await?;
        settle().await;
        assert!(take(&plog).is_empty(), "the portal gets no call");
        Ok(())
    }

    /// REQ-ARC-007, B5: a descriptor that the daemon receives over D-Bus does not reach a tool in the sandbox. The
    /// descriptor of logind is a copy with close-on-exec. The message has the received one, which zbus before 6.7
    /// leaves open for each child process until the message is dropped.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_arc_007_received_descriptors_stay_out_of_the_sandbox() -> R {
        use crate::planner::{Job, command};
        let (bus, _dir) = bare_bus()?;
        let (_logind, _log, _keep) = fake_logind(&bus.address, false).await?;
        let bus = Bus::Address(bus.address.clone());
        let held = by_logind(&bus).await?;
        let message = bus
            .connect()
            .await?
            .call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "Inhibit",
                &("sleep", "sjurygg", REASON, "block"),
            )
            .await?;
        assert_eq!(message.data().fds().len(), 1, "the control");
        // `; true`: sh stays the parent, so `$$` is sh, not `ls` with its own folder descriptor.
        let out = command(std::path::Path::new("sh"), Job::Probe)?
            .args(["-c", "ls /proc/$$/fd; true"])
            .stdin(std::process::Stdio::null())
            .output()
            .await?;
        drop((held, message));
        let fds = String::from_utf8(out.stdout)?;
        assert_eq!(fds.split_whitespace().collect::<Vec<_>>(), ["0", "1", "2"]);
        Ok(())
    }

    /// REQ-CST-030: outside Flatpak, a logind that refuses leaves the portal.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_cst_030_portal_when_logind_refuses() -> R {
        let (bus, _dir) = bare_bus()?;
        let (_portal, plog) = fake_portal(&bus.address, 0, Duration::ZERO).await?;
        let (_logind, log, _keep) = fake_logind(&bus.address, true).await?;
        let inh = spawn(&bus.address, &Flatpak::no());
        let (tx, rx) = watch::channel(state(false));
        inh.track(rx);
        tx.send(state(true))?;
        assert_eq!(taken(&log, 1).await?, [LOGIND_CALL]);
        assert_eq!(taken(&plog, 1).await?, [PORTAL_CALL]);
        tx.send(state(false))?;
        assert_eq!(taken(&plog, 1).await?, ["Close"]);
        Ok(())
    }

    /// REQ-CST-030, IT-CST-030: in Flatpak, one portal inhibit while any session wants it; `Close` when the last
    /// one stops or ends. logind gets no call.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_cst_030_portal_inhibit_follows_the_sessions() -> R {
        let (bus, _dir) = bare_bus()?;
        let (_portal, log) = fake_portal(&bus.address, 0, Duration::ZERO).await?;
        let (_logind, llog, _keep) = fake_logind(&bus.address, false).await?;
        let flatpak = Flatpak::yes()?;
        let inh = spawn(&bus.address, &flatpak);
        let (a_tx, a) = watch::channel(state(false));
        let (b_tx, b) = watch::channel(state(false));
        inh.track(a);
        inh.track(b);
        settle().await;
        assert!(take(&log).is_empty(), "no session plays: no inhibit");
        a_tx.send(state(true))?;
        assert_eq!(taken(&log, 1).await?, [PORTAL_CALL]);
        // Each session has its own task: without a pause, the stop of a can come before the start of b, and the
        // inhibit is released and taken again (the flaky gate run).
        b_tx.send(state(true))?;
        settle().await;
        a_tx.send(state(false))?;
        settle().await;
        assert!(take(&log).is_empty(), "one inhibit for all sessions");
        drop(b_tx);
        assert_eq!(taken(&log, 1).await?, ["Close"], "the last session ended");
        assert!(take(&llog).is_empty(), "logind gets no call in Flatpak");
        drop(a_tx);
        Ok(())
    }

    /// REQ-CST-030: a portal that sends `Response` 2 refused the inhibit (GNOME without gnome-session does): logind
    /// follows, and the request gets no `Close`.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_cst_030_refused_portal_response_leaves_logind() -> R {
        let (bus, _dir) = bare_bus()?;
        let (_portal, plog) = fake_portal(&bus.address, 2, Duration::ZERO).await?;
        let (_logind, log, keep) = fake_logind(&bus.address, false).await?;
        let flatpak = Flatpak::yes()?;
        let inh = spawn(&bus.address, &flatpak);
        let (tx, rx) = watch::channel(state(false));
        inh.track(rx);
        tx.send(state(true))?;
        assert_eq!(taken(&plog, 1).await?, [PORTAL_CALL]);
        assert_eq!(taken(&log, 1).await?, [LOGIND_CALL]);
        held_then_released(&tx, &keep).await?;
        settle().await;
        assert!(take(&plog).is_empty(), "no Close on a refused request");
        Ok(())
    }

    /// REQ-CST-030: a portal answer after the call limit gets `Close`, while logind holds the inhibit.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_cst_030_late_portal_answer_is_closed() -> R {
        let (bus, _dir) = bare_bus()?;
        let (_portal, plog) = fake_portal(&bus.address, 0, Duration::from_millis(1500)).await?;
        let (_logind, log, keep) = fake_logind(&bus.address, false).await?;
        let flatpak = Flatpak::yes()?;
        let inh = spawn_short(&bus.address, &flatpak);
        let (tx, rx) = watch::channel(state(false));
        inh.track(rx);
        tx.send(state(true))?;
        let waited = first_entry(&log, Duration::from_secs(3)).await?;
        assert!(
            waited >= SHORT.call,
            "logind after the call limit: {waited:?}"
        );
        assert_eq!(take(&log), [LOGIND_CALL]);
        assert_eq!(take(&plog), [PORTAL_CALL]);
        // The answer comes at 1.5 s, before the late ceiling.
        first_entry(&plog, Duration::from_secs(2)).await?;
        assert_eq!(take(&plog), ["Close"], "the late handle is closed");
        held_then_released(&tx, &keep).await
    }

    /// REQ-CST-030: a portal that does not answer in the call limit counts as missing. logind gets the call, and the release
    /// still occurs.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_cst_030_logind_when_the_portal_hangs() -> R {
        let (bus, _dir) = bare_bus()?;
        let _portal = zbus::connection::Builder::address(bus.address.as_str())
            .name("org.freedesktop.portal.Desktop")
            .serve_at("/org/freedesktop/portal/desktop", HungPortal)
            .build()
            .await?;
        let (_logind, log, keep) = fake_logind(&bus.address, false).await?;
        let flatpak = Flatpak::yes()?;
        let inh = spawn_short(&bus.address, &flatpak);
        let (tx, rx) = watch::channel(state(false));
        inh.track(rx);
        tx.send(state(true))?;
        let waited = first_entry(&log, Duration::from_secs(3)).await?;
        assert!(
            waited >= SHORT.call,
            "logind only after the call limit: {waited:?}"
        );
        held_then_released(&tx, &keep).await
    }

    /// REQ-CST-030: without logind (outside Flatpak), the portal holds the inhibit.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_cst_030_portal_when_logind_is_missing() -> R {
        let (bus, _dir) = bare_bus()?;
        let (_portal, plog) = fake_portal(&bus.address, 0, Duration::ZERO).await?;
        let inh = spawn(&bus.address, &Flatpak::no());
        let (tx, rx) = watch::channel(state(false));
        inh.track(rx);
        tx.send(state(true))?;
        assert_eq!(taken(&plog, 1).await?, [PORTAL_CALL]);
        tx.send(state(false))?;
        assert_eq!(taken(&plog, 1).await?, ["Close"]);
        Ok(())
    }

    /// REQ-CST-030: a `Response` from another sender than the portal does not count. The portal sends none here:
    /// logind holds the inhibit after the call limit, and the handle gets `Close`.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_cst_030_foreign_response_is_ignored() -> R {
        let (bus, _dir) = bare_bus()?;
        let foreign = zbus::connection::Builder::address(bus.address.as_str())
            .build()
            .await?;
        let (_portal, plog) = fake_portal_with(
            &bus.address,
            Opts {
                stray: Stray::Foreign(foreign),
                ..Opts::default()
            },
        )
        .await?;
        let (_logind, log, keep) = fake_logind(&bus.address, false).await?;
        let flatpak = Flatpak::yes()?;
        let inh = spawn_short(&bus.address, &flatpak);
        let (tx, rx) = watch::channel(state(false));
        inh.track(rx);
        tx.send(state(true))?;
        first_entry(&log, Duration::from_secs(3)).await?;
        assert_eq!(
            take(&log),
            [LOGIND_CALL],
            "the foreign Response 0 did not hold"
        );
        assert_eq!(taken(&plog, 2).await?, [PORTAL_CALL, "Close"]);
        held_then_released(&tx, &keep).await
    }

    /// REQ-CST-030: a portal that gives a handle and no `Response`. After the call limit logind holds the inhibit,
    /// and the handle gets `Close` at once (not at the late ceiling).
    #[tokio::test(flavor = "multi_thread")]
    async fn it_cst_030_handle_without_response_is_closed() -> R {
        let (bus, _dir) = bare_bus()?;
        let (_portal, plog) = fake_portal_with(&bus.address, Opts::default()).await?;
        let (_logind, log, keep) = fake_logind(&bus.address, false).await?;
        let flatpak = Flatpak::yes()?;
        let inh = spawn_short(&bus.address, &flatpak);
        let (tx, rx) = watch::channel(state(false));
        inh.track(rx);
        tx.send(state(true))?;
        let waited = first_entry(&log, Duration::from_secs(3)).await?;
        assert!(
            waited >= SHORT.call,
            "logind after the call limit: {waited:?}"
        );
        assert_eq!(taken(&plog, 2).await?, [PORTAL_CALL, "Close"]);
        held_then_released(&tx, &keep).await
    }

    /// REQ-CST-030: a portal handle that comes after the late ceiling gets no `Close` (the known leak of
    /// `Limits::late`); logind holds the inhibit.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_cst_030_handle_after_the_late_ceiling() -> R {
        let (bus, _dir) = bare_bus()?;
        let (_portal, plog) = fake_portal_with(
            &bus.address,
            Opts {
                code: Some(0),
                delay: Duration::from_secs(3),
                ..Opts::default()
            },
        )
        .await?;
        let (_logind, log, keep) = fake_logind(&bus.address, false).await?;
        let flatpak = Flatpak::yes()?;
        let inh = spawn_short(&bus.address, &flatpak);
        let (tx, rx) = watch::channel(state(false));
        inh.track(rx);
        tx.send(state(true))?;
        first_entry(&log, Duration::from_secs(3)).await?;
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(take(&plog), [PORTAL_CALL], "no Close after the ceiling");
        held_then_released(&tx, &keep).await
    }

    /// REQ-CST-030: outside Flatpak, a logind that does not answer counts as missing after the call limit: the
    /// portal holds the inhibit.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_cst_030_portal_when_logind_hangs() -> R {
        let (bus, _dir) = bare_bus()?;
        let (_portal, plog) = fake_portal(&bus.address, 0, Duration::ZERO).await?;
        let _logind = zbus::connection::Builder::address(bus.address.as_str())
            .name("org.freedesktop.login1")
            .serve_at("/org/freedesktop/login1", HungLogind)
            .build()
            .await?;
        let inh = spawn_short(&bus.address, &Flatpak::no());
        let (tx, rx) = watch::channel(state(false));
        inh.track(rx);
        tx.send(state(true))?;
        let waited = first_entry(&plog, Duration::from_secs(3)).await?;
        assert!(
            waited >= SHORT.call,
            "the portal after the call limit: {waited:?}"
        );
        settle().await;
        assert_eq!(take(&plog), [PORTAL_CALL]);
        tx.send(state(false))?;
        settle().await;
        assert_eq!(take(&plog), ["Close"]);
        Ok(())
    }

    /// REQ-CST-030: when no method gives the inhibit, a session that stops does not cause a new request (it would
    /// wait for the call limits). A session that starts does.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_cst_030_no_new_request_when_a_session_stops() -> R {
        let (bus, _dir) = bare_bus()?;
        let (_logind, log, _keep) = fake_logind(&bus.address, true).await?;
        let inh = spawn_short(&bus.address, &Flatpak::no());
        let (a_tx, a) = watch::channel(state(false));
        let (b_tx, b) = watch::channel(state(false));
        inh.track(a);
        inh.track(b);
        a_tx.send(state(true))?;
        settle().await;
        assert_eq!(take(&log), [LOGIND_CALL]);
        b_tx.send(state(true))?;
        settle().await;
        assert_eq!(take(&log), [LOGIND_CALL], "a new session asks again");
        a_tx.send(state(false))?;
        settle().await;
        assert!(take(&log).is_empty(), "a stop asks nothing");
        drop(b_tx);
        Ok(())
    }

    /// REQ-CST-030: a `Response` 0 from the portal on another request path does not count.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_cst_030_response_on_another_path_is_ignored() -> R {
        let (bus, _dir) = bare_bus()?;
        let opts = Opts {
            stray: Stray::WrongPath,
            ..Opts::default()
        };
        let (_portal, plog) = fake_portal_with(&bus.address, opts).await?;
        let (_logind, log, keep) = fake_logind(&bus.address, false).await?;
        let flatpak = Flatpak::yes()?;
        let inh = spawn_short(&bus.address, &flatpak);
        let (tx, rx) = watch::channel(state(false));
        inh.track(rx);
        tx.send(state(true))?;
        first_entry(&log, Duration::from_secs(3)).await?;
        assert_eq!(take(&log), [LOGIND_CALL]);
        settle().await;
        assert_eq!(take(&plog), [PORTAL_CALL, "Close"]);
        held_then_released(&tx, &keep).await
    }

    /// REQ-CST-030: a `Response` that comes before the reply to `Inhibit` is not lost.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_cst_030_response_before_the_reply_counts() -> R {
        let (bus, _dir) = bare_bus()?;
        let opts = Opts {
            code: Some(0),
            early: true,
            ..Opts::default()
        };
        let (_portal, plog) = fake_portal_with(&bus.address, opts).await?;
        let flatpak = Flatpak::yes()?;
        let inh = spawn_short(&bus.address, &flatpak);
        let (tx, rx) = watch::channel(state(false));
        inh.track(rx);
        tx.send(state(true))?;
        settle().await;
        assert_eq!(
            take(&plog),
            [PORTAL_CALL],
            "held: no Close, no second request"
        );
        tx.send(state(false))?;
        settle().await;
        assert_eq!(take(&plog), ["Close"]);
        Ok(())
    }

    /// REQ-CST-030: a failed inhibit is asked for again after the retry time, with no change of the session (a
    /// logind restart at the first item of a long cast).
    #[tokio::test(flavor = "multi_thread")]
    async fn it_cst_030_retry_after_a_failure() -> R {
        let (bus, _dir) = bare_bus()?;
        let (_logind, log, keep) = fake_logind_refusing(&bus.address, 1).await?;
        let inh = spawn_short(&bus.address, &Flatpak::no());
        let (tx, rx) = watch::channel(state(false));
        inh.track(rx);
        tx.send(state(true))?;
        settle().await;
        assert_eq!(take(&log), [LOGIND_CALL], "refused");
        first_entry(&log, SHORT.retry * 3).await?;
        assert_eq!(take(&log), [LOGIND_CALL], "the retry");
        settle().await;
        held_then_released(&tx, &keep).await
    }

    /// REQ-CST-030: an activatable portal that does not run yet. The module starts it (`StartServiceByName`) before
    /// `GetNameOwner`. The bus runs `Exec` (it writes a file); the test then takes the portal name.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_cst_030_portal_is_activated() -> R {
        let dir = tempfile::tempdir()?;
        let services = dir.path().join("services");
        std::fs::create_dir(&services)?;
        let mark = dir.path().join("activated");
        std::fs::write(
            services.join("org.freedesktop.portal.Desktop.service"),
            format!(
                "[D-BUS Service]\nName=org.freedesktop.portal.Desktop\nExec=/bin/sh -c 'touch {}; sleep 3'\n",
                mark.display()
            ),
        )?;
        let conf = dir.path().join("bus.conf");
        std::fs::write(
            &conf,
            format!(
                "<busconfig><type>session</type><listen>unix:dir={}</listen><auth>EXTERNAL</auth>\
                 <servicedir>{}</servicedir><policy context=\"default\">\
                 <allow send_destination=\"*\" eavesdrop=\"true\"/><allow eavesdrop=\"true\"/>\
                 <allow own=\"*\"/></policy></busconfig>",
                dir.path().display(),
                services.display()
            ),
        )?;
        let bus = crate::dbus_api::it::spawn_bus(&[&format!("--config-file={}", conf.display())])?;
        let flatpak = Flatpak::yes()?;
        let inh = spawn_short(&bus.address, &flatpak);
        let (tx, rx) = watch::channel(state(false));
        inh.track(rx);
        tx.send(state(true))?;
        let start = Instant::now();
        while !mark.exists() {
            if start.elapsed() > Duration::from_secs(3) {
                return Err("the bus did not start the portal".into());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let (_portal, plog) = fake_portal(&bus.address, 0, Duration::ZERO).await?;
        first_entry(&plog, Duration::from_secs(3)).await?;
        settle().await;
        assert_eq!(take(&plog), [PORTAL_CALL]);
        tx.send(state(false))?;
        settle().await;
        assert_eq!(take(&plog), ["Close"]);
        Ok(())
    }
}
