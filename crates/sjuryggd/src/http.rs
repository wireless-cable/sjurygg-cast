//! Token routes and the IP allow-list (ARCHITECTURE.md §3.1, trust boundary B2, REQ-NET-001 … REQ-NET-005).
//!
//! Each session opens an [`HttpSession`] for its device. The listener runs while one session or more is open, and
//! closes when the last one is dropped. A URL is `http://<lan ip>:<port>/t/<token>`, or
//! `http://<lan ip>:<port>/t/<token>/<name>` for the playlist and segments of a transcode. It never contains a path.

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::fs::File;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tower::ServiceExt;
use tower_http::services::ServeFile;

/// Random bytes in a token (REQ-NET-003: at least 128 bits).
const TOKEN_BYTES: usize = 16;

/// A client must send its request headers in this time.
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);

/// A response in progress of a revoked item ends after this time. Not at once: the device still plays the item before
/// while the daemon probes and converts the next one. A playback error in that time can count as an error of the next one.
const CUT_AFTER: Duration = Duration::from_secs(10);

struct Item {
    session: u64,
    source: Source,
    /// Each response of the item holds a receiver. The drop of the item ends them ([`finish`]).
    alive: watch::Sender<()>,
}

enum Source {
    /// The file that `sources` opened and checked. The server never opens the path again (B1, B2).
    File { file: Arc<File>, mime: String },
    /// The private folder of a transcode. Only the playlist and segment names of [`hls_mime`] are served.
    ///
    /// [`hls_mime`]: crate::transcode::hls_mime
    ///
    /// With a VOD transcode, a request of a segment that is not there yet waits for it, or restarts ffmpeg there
    /// ([`Vod::wait_for`](crate::transcode::Vod::wait_for)).
    Hls(PathBuf, Option<Arc<crate::transcode::Vod>>),
    /// A web video: each request goes through the relay (REQ-WEB-010).
    Web(Arc<crate::webrelay::Relay>),
    /// [`HttpSession::revoke`]: a new request gets 404. The item stays until its responses end.
    Revoked,
}

struct Listener {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

#[derive(Default)]
struct Inner {
    next_session: u64,
    /// Session ID → (device address, local address, time of the last body data of REQ-CST-008).
    sessions: HashMap<u64, (IpAddr, IpAddr, Activity)>,
    /// Sessions whose device connected to the server once (REQ-NET-011).
    reached: HashSet<u64>,
    items: HashMap<String, Item>,
    /// One listener for each local address in use.
    listeners: HashMap<IpAddr, Listener>,
    /// Aborted listener tasks. `abort` only schedules the cancel: the task's `TcpListener` stays open until a
    /// worker polls the task again. `open` awaits these before it binds, so the port is free.
    closing: Vec<JoinHandle<()>>,
}

impl Inner {
    fn add_session(
        &mut self,
        http: &Http,
        device: IpAddr,
        local: IpAddr,
        addr: SocketAddr,
    ) -> HttpSession {
        let id = self.next_session;
        self.next_session += 1;
        let activity: Activity = Arc::new(Mutex::new(tokio::time::Instant::now()));
        self.sessions.insert(id, (device, local, activity));
        HttpSession {
            http: http.clone(),
            id,
            base: format!("http://{addr}"),
            addr,
        }
    }
}

/// The daemon's one HTTP server. Cheap to clone.
#[derive(Clone)]
pub struct Http {
    inner: Arc<Mutex<Inner>>,
    /// Held across the listener lookup and the bind, so that two sessions do not bind the same port.
    opening: Arc<tokio::sync::Mutex<()>>,
    /// 0 picks a free port (tests only).
    port: u16,
    header_timeout: Duration,
    /// [`CUT_AFTER`], or less in a test.
    cut_after: Duration,
}

/// The time of the last body data that the server sent for a session (REQ-CST-008).
type Activity = Arc<Mutex<tokio::time::Instant>>;

/// Access for one session and its device. Dropping it revokes all its items.
pub struct HttpSession {
    http: Http,
    id: u64,
    base: String,
    /// The local address and port of the URLs.
    addr: SocketAddr,
}

/// One published item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpItem {
    pub url: String,
    token: String,
}

/// The local address that routes to `device`: the LAN address in the device's subnet, not a VPN or container
/// address (REQ-NET-004). The UDP connect sends no packet.
pub fn local_addr_for(device: IpAddr) -> io::Result<IpAddr> {
    let any: IpAddr = match device {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    let s = UdpSocket::bind((any, 0))?;
    s.connect((device, 9))?;
    let local = s.local_addr()?.ip();
    check_local(device, local)?;
    Ok(local)
}

/// REQ-NET-004: never a loopback address for a device that is not on this host.
fn check_local(device: IpAddr, local: IpAddr) -> io::Result<()> {
    if local.is_loopback() && !device.is_loopback() {
        return Err(io::Error::other(
            "the route to the device uses a loopback address",
        ));
    }
    Ok(())
}

fn new_token() -> io::Result<String> {
    let mut b = [0u8; TOKEN_BYTES];
    getrandom::fill(&mut b).map_err(io::Error::other)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

impl Http {
    pub fn new(port: u16) -> Self {
        Self {
            inner: Arc::default(),
            opening: Arc::default(),
            port,
            header_timeout: HEADER_TIMEOUT,
            cut_after: CUT_AFTER,
        }
    }

    /// The number of published items, for tests.
    #[cfg(all(test, feature = "it"))]
    pub(crate) fn item_count(&self) -> usize {
        let inner = self.lock();
        let live = |i: &&Item| !matches!(i.source, Source::Revoked);
        inner.items.values().filter(live).count()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn allowed(&self, peer: IpAddr) -> bool {
        self.lock().sessions.values().any(|s| s.0 == peer)
    }

    /// Opens access for a device. Starts the listener on the matching local address when it does not run yet.
    pub async fn open(&self, device: IpAddr) -> io::Result<HttpSession> {
        let device = canonical(device);
        let local = local_addr_for(device)?;
        let _opening = self.opening.lock().await;
        let closing = {
            let mut inner = self.lock();
            // A listener exists: join it in the same lock scope, so that it cannot close in between.
            if let Some(addr) = inner.listeners.get(&local).map(|l| l.addr) {
                return Ok(inner.add_session(self, device, local, addr));
            }
            std::mem::take(&mut inner.closing)
        };
        for t in closing {
            // An aborted task's handle resolves after its future, and so its socket, is dropped.
            let _ = t.await;
        }
        let listener = bind(local, self.port).await?;
        let addr = listener.local_addr()?;
        let task = tokio::spawn(accept_loop(self.clone(), listener));
        let mut inner = self.lock();
        inner.listeners.insert(local, Listener { addr, task });
        Ok(inner.add_session(self, device, local, addr))
    }
}

/// Tries a bind again on EADDRINUSE, `BIND_TRIES` times with `BIND_WAIT` between tries (200 ms in total).
const BIND_TRIES: u32 = 10;
const BIND_WAIT: Duration = Duration::from_millis(20);

/// Binds the listener. A child process (ffprobe, later ffmpeg) has a copy of every descriptor from fork until the
/// kernel closes the close-on-exec ones in exec, and the parent's spawn can return before that. A port that the
/// daemon closed a moment ago can then still be in use for a short time. A rebind of a just-closed port
/// fails often while another thread runs `Command::spawn`, and almost never without a spawn. A port that another
/// listener holds still fails, after about 200 ms.
async fn bind(local: IpAddr, port: u16) -> io::Result<TcpListener> {
    let mut tries = 1;
    loop {
        match TcpListener::bind((local, port)).await {
            Err(e) if e.kind() == io::ErrorKind::AddrInUse && tries < BIND_TRIES => {
                tries += 1;
                tokio::time::sleep(BIND_WAIT).await;
            }
            r => return r,
        }
    }
}

impl HttpSession {
    /// Makes the open `file` available to this session's device under a new token.
    pub fn publish(&self, file: File, mime: &str) -> io::Result<HttpItem> {
        let source = Source::File {
            file: Arc::new(file),
            mime: mime.to_owned(),
        };
        self.add(source, "")
    }

    /// Makes the HLS folder of a transcode available. The URL names the playlist.
    pub fn publish_hls(
        &self,
        dir: &Path,
        vod: Option<Arc<crate::transcode::Vod>>,
    ) -> io::Result<HttpItem> {
        let name = format!("/{}", crate::transcode::PLAYLIST);
        self.add(Source::Hls(dir.to_owned(), vod), &name)
    }

    /// Makes a web video available through its relay (REQ-WEB-010). The URL names the top playlist for HLS.
    pub fn publish_web(&self, relay: crate::webrelay::Relay) -> io::Result<HttpItem> {
        let suffix = relay.suffix();
        self.add(Source::Web(Arc::new(relay)), suffix)
    }

    fn add(&self, source: Source, suffix: &str) -> io::Result<HttpItem> {
        let token = new_token()?;
        let item = Item {
            session: self.id,
            source,
            alive: watch::Sender::new(()),
        };
        self.http.lock().items.insert(token.clone(), item);
        Ok(HttpItem {
            url: format!("{}/t/{token}{suffix}", self.base),
            token,
        })
    }

    /// The local address and port of the URLs.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// True when the device connected to the server once in this session (REQ-NET-011). A connection is enough: it
    /// passed the firewall.
    pub fn reached(&self) -> bool {
        self.http.lock().reached.contains(&self.id)
    }

    /// The time of the last body data that the server sent to the device, or of the session start. The server
    /// sends data only as fast as the device reads it, so a device that stops reading stops this clock.
    pub fn last_data(&self) -> tokio::time::Instant {
        let a = self.http.lock().sessions.get(&self.id).map(|s| s.2.clone());
        a.map_or_else(tokio::time::Instant::now, |a| {
            *a.lock().unwrap_or_else(PoisonError::into_inner)
        })
    }

    /// A new request for the item gets 404 after this call, and the server closes its file. A response that is in
    /// progress has its own open file. It ends after [`CUT_AFTER`], or with the session.
    pub fn revoke(&self, p: &HttpItem) {
        if let Some(i) = self.http.lock().items.get_mut(&p.token) {
            i.source = Source::Revoked;
        }
        let (http, token) = (self.http.clone(), p.token.clone());
        tokio::spawn(async move {
            tokio::time::sleep(http.cut_after).await;
            http.lock().items.remove(&token);
        });
    }
}

impl Drop for HttpSession {
    fn drop(&mut self) {
        let mut inner = self.http.lock();
        inner.items.retain(|_, i| i.session != self.id);
        inner.reached.remove(&self.id);
        if let Some((_, local, _)) = inner.sessions.remove(&self.id)
            && !inner.sessions.values().any(|s| s.1 == local)
            && let Some(l) = inner.listeners.remove(&local)
        {
            // The listener task owns its connections: the abort closes the listening socket and every
            // connection, also one in the middle of a response. `open` awaits the handle before a new bind.
            l.task.abort();
            inner.closing.push(l.task);
        }
    }
}

/// Open connections per listener. The listener accepts no more until one closes (B2: a device that opens many
/// connections cannot use up the daemon's file descriptors).
const MAX_CONNECTIONS: usize = 32;

/// Accepts connections. A connection from an address without a session is closed before the server reads a byte of
/// it (B2, REQ-NET-002). The connection tasks are in a `JoinSet` that this task owns, so they end with it.
async fn accept_loop(http: Http, listener: TcpListener) {
    let mut conns = tokio::task::JoinSet::new();
    loop {
        while conns.try_join_next().is_some() {}
        if conns.len() >= MAX_CONNECTIONS {
            conns.join_next().await;
            continue;
        }
        let (tcp, peer) = tokio::select! {
            r = listener.accept() => match r {
                Ok(c) => c,
                Err(e) => {
                    // For example EMFILE: wait, do not spin.
                    tracing::warn!("HTTP accept failed: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            },
            // A connection that ends while the loop waits for the next one frees its place at once.
            Some(_) = conns.join_next(), if !conns.is_empty() => continue,
        };
        let peer = canonical(peer.ip());
        if !http.allowed(peer) {
            tracing::debug!("HTTP connection from {peer} closed: no session for it");
            continue;
        }
        {
            let mut inner = http.lock();
            let ids: Vec<u64> = inner
                .sessions
                .iter()
                .filter(|(_, s)| s.0 == peer)
                .map(|(id, _)| *id)
                .collect();
            inner.reached.extend(ids);
        }
        let h = http.clone();
        conns.spawn(async move {
            let timeout = h.header_timeout;
            let svc = hyper::service::service_fn(move |req: Request<hyper::body::Incoming>| {
                let h = h.clone();
                async move { Ok::<_, Infallible>(serve_logged(&h, peer, req.map(Body::new)).await) }
            });
            let r = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(timeout)
                .serve_connection(TokioIo::new(tcp), svc)
                .await;
            if let Err(e) = r {
                tracing::debug!("HTTP connection ended: {e}");
            }
        });
    }
}

/// Opens a segment of the HLS folder without following a link and without waiting on a FIFO. `None` when it is not a
/// regular file. Windows: [`crate::platform::open_item`] locks the file, so that nobody can rename or replace it
/// until `ServeFile` has opened its path ([`crate::platform::fd_path`]) again; the caller drops the lock after that.
/// ponytail: when ffmpeg removes an old segment during the lock, the remove fails and the segment stays until the end
/// of the item; the next upgrade is a server that reads the checked handle itself.
fn open_segment(path: &Path) -> Option<File> {
    let f = crate::platform::open_item(path).ok()?;
    f.metadata().ok()?.is_file().then_some(f)
}

/// Run B7 (debug): with `SJURYGG_DEBUG_PLAYLIST=1` in the environment of the daemon, the first playlist that a
/// receiver gets of each transcode goes to the log. It holds only HLS tags and segment names (`s<n>.ts`), no title
/// and no path: `text` is the playlist that the receiver gets. `name` is the playlist in the HLS folder.
fn log_first_playlist(name: &Path, text: &str) {
    // ponytail: the set keeps each folder name until the daemon ends; a debug run has a few items.
    static SEEN: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    if !debug_on() {
        return;
    }
    if let Some(line) = first_playlist(
        &mut SEEN.lock().unwrap_or_else(PoisonError::into_inner),
        name,
        text,
    ) {
        tracing::info!("first served playlist: {line}");
    }
}

/// `SJURYGG_DEBUG_PLAYLIST=1`: the daemon also logs each request of the receiver.
fn debug_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SJURYGG_DEBUG_PLAYLIST").is_some_and(|v| v == "1"))
}

/// The name of a request in the log: the HLS name `s<n>.ts`, `playlist`, `file` for a whole file, `web-playlist`
/// and the strict names `u<n><ending>` of the web relay, else `other`. The token and other text of the URL do not go
/// to the log.
fn request_label(path: &str) -> String {
    let rest = path.strip_prefix("/t/").unwrap_or("");
    match rest.split_once('/') {
        None if !rest.is_empty() => "file".into(),
        Some((_, n)) if n == crate::transcode::PLAYLIST => "playlist".into(),
        Some((_, n)) if crate::transcode::segment_index(n).is_some() => n.into(),
        Some((_, crate::webrelay::PLAYLIST)) => "web-playlist".into(),
        Some((_, n)) if crate::webrelay::known_name(n) => n.into(),
        _ => "other".into(),
    }
}

/// The essence of a `Content-Type` for the log (`video/mp2t`), or `-`. The types come from fixed tables (mime_guess,
/// the relay, the HLS names); other text becomes `other`.
fn type_label(v: Option<&HeaderValue>) -> &str {
    let Some(v) = v.and_then(|v| v.to_str().ok()) else {
        return "-";
    };
    let e = v.split(';').next().unwrap_or("").trim();
    let ok = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b))
    };
    match e.split_once('/') {
        Some((a, b)) if e.len() <= 64 && ok(a) && ok(b) => e,
        _ => "other",
    }
}

/// [`serve`], and with [`debug_on`] one log line for each request: method, name, status code, the type, `Content-Length`
/// (the bytes of the answer, less when the receiver closes early), the time to the answer, and the fixed reason of a
/// relay error.
async fn serve_logged(http: &Http, peer: IpAddr, req: Request<Body>) -> Response {
    if !debug_on() {
        return serve(http, peer, req).await;
    }
    let (method, label, t0) = (
        // The method is client text of any length. Only GET and HEAD go to the log by name.
        match *req.method() {
            Method::GET => "GET",
            Method::HEAD => "HEAD",
            _ => "other",
        },
        request_label(req.uri().path()),
        tokio::time::Instant::now(),
    );
    let range = req.headers().contains_key(header::RANGE);
    let res = serve(http, peer, req).await;
    let bytes = res
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-")
        .to_owned();
    let reason = res
        .extensions()
        .get::<crate::webrelay::Fail>()
        .map_or(String::new(), |f| format!(" reason={}", f.0));
    tracing::info!(
        "served {method} {label}{} {} type={} bytes={bytes} in {} ms{reason}",
        if range { " (range)" } else { "" },
        res.status().as_u16(),
        type_label(res.headers().get(header::CONTENT_TYPE)),
        t0.elapsed().as_millis()
    );
    res
}

/// The served playlist `text` on one line, when `name` is not in `seen` yet; then `name` goes into `seen`. `text`
/// holds only HLS tags and segment names ([`crate::transcode::live_playlist`] or the playlist of the daemon).
fn first_playlist(seen: &mut Vec<PathBuf>, name: &Path, text: &str) -> Option<String> {
    if seen.iter().any(|n| n == name) {
        return None;
    }
    seen.push(name.to_owned());
    Some(text.lines().take(64).collect::<Vec<_>>().join(" | "))
}

/// The HLS playlist `text` from memory, for GET and HEAD, with a fixed type and no time or tag for a conditional
/// request (the playlist of a live transcode changes each 4 s).
fn playlist(method: &Method, text: String) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return status(StatusCode::METHOD_NOT_ALLOWED);
    }
    // The length too: [`finish`] wraps the body, and a wrapped body without it goes out chunked.
    (
        [
            (header::CONTENT_TYPE, "application/vnd.apple.mpegurl".into()),
            (header::CONTENT_LENGTH, text.len().to_string()),
        ],
        text,
    )
        .into_response()
}

fn status(code: StatusCode) -> Response {
    (code, [(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")]).into_response()
}

async fn serve(http: &Http, peer: IpAddr, req: Request<Body>) -> Response {
    let activity;
    let alive;
    let mut web = None;
    let mut list = None;
    let found = {
        let inner = http.lock();
        // The session can end after the connection was accepted.
        if !inner.sessions.values().any(|s| s.0 == peer) {
            return status(StatusCode::FORBIDDEN);
        }
        // REQ-NET-003: a token of this device's session, nothing else. No path from the URL reaches the file
        // system: an HLS name must be one that ffmpeg makes (B2).
        let (token, name) = match req.uri().path().strip_prefix("/t/") {
            Some(rest) => rest
                .split_once('/')
                .map_or((rest, None), |(t, n)| (t, Some(n))),
            None => ("", None),
        };
        let item = inner
            .items
            .get(token)
            .filter(|i| inner.sessions.get(&i.session).is_some_and(|s| s.0 == peer));
        activity = item
            .and_then(|i| inner.sessions.get(&i.session))
            .map(|s| s.2.clone());
        alive = item.map(|i| i.alive.subscribe());
        item.and_then(|i| match (&i.source, name) {
            // /proc/self/fd/<n> opens the same file again, not the path. `file` stays alive until ServeFile
            // has opened it.
            (Source::File { file, mime }, None) => {
                crate::platform::fd_path(file).map(|p| (p, Some(file.clone()), mime.clone(), None))
            }
            // B5: ffmpeg can write the folder, so a playlist never comes from a file there as it is.
            (Source::Hls(dir, vod), Some(crate::transcode::PLAYLIST)) => {
                list = Some((dir.join(crate::transcode::PLAYLIST), vod.clone()));
                None
            }
            (Source::Hls(dir, vod), Some(n)) => crate::transcode::hls_mime(n).map(|m| {
                let wait = crate::transcode::segment_index(n).zip(vod.clone());
                (dir.join(n), None, m.to_owned(), wait)
            }),
            (Source::Web(r), n) => {
                web = Some((r.clone(), n.map(str::to_owned)));
                None
            }
            _ => None,
        })
    };
    if let Some((relay, name)) = web {
        return finish(
            relay.serve(name.as_deref(), req.headers()).await,
            activity,
            alive,
        );
    }
    if let Some((path, vod)) = list {
        // VOD: the playlist of the daemon. Live: the playlist of ffmpeg, made again from an allow list.
        let text = match vod {
            Some(v) => v.playlist().to_owned(),
            None => match crate::transcode::read_playlist(&path) {
                Ok(t) => crate::transcode::live_playlist(&t),
                Err(_) => return status(StatusCode::NOT_FOUND),
            },
        };
        log_first_playlist(&path, &text);
        return finish(playlist(req.method(), text), activity, alive);
    }
    let Some((mut path, mut file, mime, wait)) = found else {
        return status(StatusCode::NOT_FOUND);
    };
    // The lock is free here; the request can wait for its segment.
    if let Some((k, vod)) = wait {
        use crate::transcode::Wait;
        match vod.wait_for(k).await {
            Wait::Ready => {}
            Wait::Missing => return status(StatusCode::NOT_FOUND),
            Wait::Busy => return status(StatusCode::SERVICE_UNAVAILABLE),
        }
    }
    if file.is_none() {
        // ffmpeg can write the HLS folder. A link there would serve any file of the
        // user, and a FIFO would block: only a regular file opens, and the server reads it through its descriptor.
        let Some(f) = open_segment(&path) else {
            return status(StatusCode::NOT_FOUND);
        };
        let Some(p) = crate::platform::fd_path(&f) else {
            return status(StatusCode::NOT_FOUND);
        };
        path = p;
        file = Some(Arc::new(f));
    }
    // ServeFile answers GET and HEAD with Range support (REQ-NET-001).
    let Ok(res) = ServeFile::new(path).oneshot(req).await;
    drop(file);
    let mut res = finish(res.map(Body::new), activity, alive);
    if res.status().is_success()
        && let Ok(v) = HeaderValue::from_str(&mime)
    {
        res.headers_mut().insert(header::CONTENT_TYPE, v);
    }
    res
}

/// The end of each answer with a body, of a file and of the relay. CORS for the receiver, and `nosniff`:
/// the receiver uses the type of the server, never a type it guesses from the bytes. REQ-CST-008: each body frame
/// that hyper takes for the socket is data for the device, except a playlist of the web relay. The body ends with an
/// error, which closes the connection, when the item of `alive` is dropped.
fn finish(
    res: Response,
    activity: Option<Activity>,
    alive: Option<watch::Receiver<()>>,
) -> Response {
    use axum::body::HttpBody;
    use http_body_util::{BodyExt, StreamBody};
    let activity = activity.filter(|_| {
        res.extensions()
            .get::<crate::webrelay::NotVideoData>()
            .is_none()
    });
    let mut res = res.map(|b| {
        let b = b.map_frame(move |f| {
            if let Some(a) = &activity {
                *a.lock().unwrap_or_else(PoisonError::into_inner) = tokio::time::Instant::now();
            }
            f
        });
        // An empty body stays empty: a stream does not know its end before the first read.
        let Some(alive) = alive.filter(|_| !b.is_end_stream()) else {
            return Body::new(b);
        };
        let frames = futures_util::stream::unfold((b, alive), |(mut b, mut alive)| async move {
            let f = tokio::select! {
                biased;
                // Nothing is sent: only the drop of the sender ends the wait.
                _ = alive.changed() => Err(axum::Error::new("the item is revoked")),
                f = b.frame() => f?,
            };
            Some((f, (b, alive)))
        });
        Body::new(StreamBody::new(frames))
    });
    let h = res.headers_mut();
    h.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    res
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::time::Duration;

    /// Run B7 (debug): the first playlist of each folder, on one line; a second request of the same folder is not
    /// logged again.
    #[test]
    fn first_playlist_once_per_folder() {
        let (a, b) = (Path::new("/a/index.m3u8"), Path::new("/b/index.m3u8"));
        let text = "#EXTM3U\n#EXTINF:4.000000,\ns0.ts\n#EXT-X-ENDLIST\n";
        let mut seen = Vec::new();
        assert_eq!(
            first_playlist(&mut seen, a, text).as_deref(),
            Some("#EXTM3U | #EXTINF:4.000000, | s0.ts | #EXT-X-ENDLIST")
        );
        assert_eq!(first_playlist(&mut seen, a, text), None);
        assert_eq!(
            first_playlist(&mut seen, b, "#EXTM3U\n").as_deref(),
            Some("#EXTM3U")
        );
    }

    /// The log names a request by its HLS name only, never by its token.
    #[test]
    fn request_label_has_no_token() {
        // The server gives `Uri::path`: a query does not reach the label.
        let uri: axum::http::Uri = "/t/abc123/s7.ts?token=abc123".parse().unwrap_or_default();
        assert_eq!(request_label(uri.path()), "s7.ts");
        let uri: axum::http::Uri = "/t/abc123/u7.ts?token=abc123&u=https://site.example/a.ts"
            .parse()
            .unwrap_or_default();
        assert_eq!(request_label(uri.path()), "u7.ts");
        let uri: axum::http::Uri = "/t/abc123/p?x=1".parse().unwrap_or_default();
        assert_eq!(request_label(uri.path()), "web-playlist");
        for (path, want) in [
            ("/t/abc123", "file"),
            ("/t/abc123/s42.ts", "s42.ts"),
            ("/t/abc123/index.m3u8", "playlist"),
            ("/t/abc123/../../etc/passwd", "other"),
            ("/t/abc123/s042.ts", "other"),
            ("/", "other"),
            ("/t/", "other"),
            ("/t/abc123/p", "web-playlist"),
            ("/t/abc123/u12.ts", "u12.ts"),
            ("/t/abc123/u0.m4s", "u0.m4s"),
            ("/t/abc123/u1.mp4", "u1.mp4"),
            ("/t/abc123/u2.m3u8", "u2.m3u8"),
            ("/t/abc123/u3", "u3"),
            ("/t/abc123/u4.aac", "u4.aac"),
            ("/t/abc123/u5.ac3", "u5.ac3"),
            ("/t/abc123/u6.ec3", "u6.ec3"),
            ("/t/abc123/u7.mp3", "u7.mp3"),
            ("/t/abc123/u01.ts", "other"),
            ("/t/abc123/u1.TS", "other"),
            ("/t/abc123/u1.mkv", "other"),
            ("/t/abc123/u1.ts.ts", "other"),
            ("/t/abc123/pp", "other"),
            ("/t/abc123/u", "other"),
            ("/t/abc123/u1/x", "other"),
            ("/t/abc123/https:%2F%2Fsite.example%2Fa.ts", "other"),
        ] {
            assert_eq!(request_label(path), want, "{path}");
        }
    }

    /// The log gets only the type essence, and only strict MIME text.
    #[test]
    fn type_label_is_strict() {
        let t = |v: &str| type_label(HeaderValue::from_str(v).ok().as_ref()).to_owned();
        assert_eq!(t("video/mp2t"), "video/mp2t");
        assert_eq!(
            t("application/vnd.apple.mpegurl; charset=utf-8"),
            "application/vnd.apple.mpegurl"
        );
        assert_eq!(t("application/x-mpegURL"), "application/x-mpegURL");
        for bad in ["text", "a/b/c", "a/b c", "/x", "x/", "a/https:x"] {
            assert_eq!(t(bad), "other", "{bad}");
        }
        assert_eq!(type_label(None), "-");
    }
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpSocket;

    /// Sends one raw HTTP/1.1 request from `from` and returns the status code, the headers and the body.
    pub(crate) async fn get(
        from: IpAddr,
        url: &str,
        extra: &str,
    ) -> io::Result<(u16, String, Vec<u8>)> {
        let rest = url.strip_prefix("http://").unwrap_or(url);
        let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let to: SocketAddr = host.parse().map_err(io::Error::other)?;
        let sock = TcpSocket::new_v4()?;
        sock.bind((from, 0).into())?;
        let mut s = sock.connect(to).await?;
        let req =
            format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{extra}Connection: close\r\n\r\n");
        s.write_all(req.as_bytes()).await?;
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await?;
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .unwrap_or(raw.len());
        let head = String::from_utf8_lossy(&raw[..split]).to_lowercase();
        let code = head.get(9..12).and_then(|c| c.parse().ok()).unwrap_or(0);
        Ok((
            code,
            head,
            raw.get(split + 4..).unwrap_or_default().to_vec(),
        ))
    }

    const LOCAL: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    const OTHER: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));

    /// A free port below the ephemeral range (32768 and up on Linux). The client sockets of other tests use
    /// ephemeral ports, so an ephemeral number can be taken again between the probe and the bind.
    static NEXT_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
    fn fixed_port() -> io::Result<u16> {
        let start = 20_000 + (std::process::id() % 5_000) as u16;
        for _ in 0..1_000 {
            let p = start + NEXT_PORT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 5_000;
            if std::net::TcpListener::bind((LOCAL, p)).is_ok() {
                return Ok(p);
            }
        }
        Err(io::Error::other("no free port"))
    }

    fn file(len: usize) -> io::Result<tempfile::NamedTempFile> {
        let mut f = tempfile::NamedTempFile::new()?;
        std::io::Write::write_all(&mut f, &(0..len).map(|i| i as u8).collect::<Vec<_>>())?;
        Ok(f)
    }

    #[tokio::test]
    async fn ut_net_001_range_request_and_cors() -> io::Result<()> {
        let f = file(1000)?;
        let http = Http::new(0);
        let s = http.open(LOCAL).await?;
        let p = s.publish(f.reopen()?, "video/mp4")?;
        let (code, head, body) = get(LOCAL, &p.url, "Range: bytes=0-99\r\n").await?;
        assert_eq!(code, 206);
        assert_eq!(body, (0..100u8).collect::<Vec<_>>());
        assert!(head.contains("access-control-allow-origin: *"), "{head}");
        assert!(head.contains("x-content-type-options: nosniff"), "{head}");
        assert!(head.contains("content-type: video/mp4"), "{head}");
        let (code, _, body) = get(LOCAL, &p.url, "").await?;
        assert_eq!((code, body.len()), (200, 1000));
        Ok(())
    }

    #[tokio::test]
    async fn ut_net_001_port_closed_without_a_queue() -> io::Result<()> {
        let f = file(10)?;
        let http = Http::new(0);
        let s = http.open(LOCAL).await?;
        let s2 = http.open(LOCAL).await?;
        let p = s.publish(f.reopen()?, "video/mp4")?;
        assert_eq!(s.base, s2.base, "one listener for both sessions");
        drop(s);
        // The listener stays while a session is open.
        let (code, _, _) = get(LOCAL, &p.url, "").await?;
        assert_eq!(code, 404, "revoked with its session");
        drop(s2);
        let closed = async {
            while get(LOCAL, &p.url, "").await.is_ok() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), closed)
            .await
            .map_err(|_| io::Error::other("the port is still open"))?;
        Ok(())
    }

    #[tokio::test]
    async fn ut_net_002_token_of_another_session_gets_404() -> io::Result<()> {
        let f = file(10)?;
        let http = Http::new(0);
        let s = http.open(LOCAL).await?;
        let other = http.open(OTHER).await?;
        let p = other.publish(f.reopen()?, "video/mp4")?;
        // LOCAL is allowed, but the token belongs to the session of OTHER.
        let url = format!("{}{}", s.base, &p.url[other.base.len()..]);
        assert_eq!(get(LOCAL, &url, "").await?.0, 404);
        assert_eq!(get(OTHER, &url, "").await?.0, 200);
        drop(s);
        Ok(())
    }

    #[tokio::test]
    async fn ut_net_002_slow_headers_are_cut() -> io::Result<()> {
        let http = Http {
            header_timeout: Duration::from_millis(200),
            ..Http::new(0)
        };
        let s = http.open(LOCAL).await?;
        let to: SocketAddr = s.base["http://".len()..]
            .parse()
            .map_err(io::Error::other)?;
        let mut c = tokio::net::TcpStream::connect(to).await?;
        c.write_all(b"GET /t/x HTTP/1.1\r\nHost: a\r\n").await?;
        let mut buf = Vec::new();
        let r = tokio::time::timeout(Duration::from_secs(5), c.read_to_end(&mut buf)).await;
        assert!(r.is_ok(), "the server must close the connection");
        Ok(())
    }

    /// The published file is the open file, not the path: a later swap of the path does not change what is
    /// served.
    // Unix links, modes or sysfs.
    #[cfg(unix)]
    #[tokio::test]
    async fn b2_serves_the_open_file_not_the_path() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("a.mp4");
        std::fs::write(&path, b"original")?;
        let http = Http::new(0);
        let s = http.open(LOCAL).await?;
        let p = s.publish(File::open(&path)?, "video/mp4")?;
        std::fs::remove_file(&path)?;
        std::os::unix::fs::symlink("/etc/hostname", &path)?;
        assert_eq!(get(LOCAL, &p.url, "").await?.2, b"original");
        Ok(())
    }

    /// REQ-MED-011, B2: the HLS folder of a transcode serves only the playlist and the segment names that ffmpeg
    /// makes, with the same token and allow-list as a file.
    // Unix links, modes or sysfs.
    #[cfg(unix)]
    #[tokio::test]
    async fn ut_med_011_hls_folder_serves_only_playlist_and_segments() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        for (n, body) in [
            ("index.m3u8", "#EXTM3U"),
            ("s0.ts", "ts"),
            ("s12.ts.tmp", "tmp"),
            ("x.txt", "x"),
        ] {
            std::fs::write(dir.path().join(n), body)?;
        }
        std::fs::create_dir(dir.path().join("sub"))?;
        std::fs::write(dir.path().join("sub/s1.ts"), "sub")?;
        // ffmpeg can write the folder. A link that it puts there must not serve a file
        // of the user, and a FIFO must not block the server.
        std::os::unix::fs::symlink("/etc/hostname", dir.path().join("s1.ts"))?;
        assert!(
            std::fs::read(dir.path().join("s1.ts")).is_ok(),
            "control: the link reads"
        );
        let made = std::process::Command::new("mkfifo")
            .arg(dir.path().join("s2.ts"))
            .status()?;
        assert!(made.success());
        let http = Http::new(0);
        let s = http.open(LOCAL).await?;
        let other = http.open(OTHER).await?;
        let p = s.publish_hls(dir.path(), None)?;
        assert!(p.url.ends_with("/index.m3u8"), "{}", p.url);
        let base = p.url.trim_end_matches("index.m3u8");
        // A time check must not answer 304 for a playlist that ffmpeg rewrote in the same second.
        let since = "If-Modified-Since: Fri, 01 Jan 2100 00:00:00 GMT\r\n";
        let (code, head, body) = get(LOCAL, &p.url, since).await?;
        assert_eq!((code, body.as_slice()), (200, &b"#EXTM3U\n"[..]));
        assert!(
            head.contains("content-type: application/vnd.apple.mpegurl"),
            "{head}"
        );
        assert!(head.contains("access-control-allow-origin: *"), "{head}");
        assert!(head.contains("x-content-type-options: nosniff"), "{head}");
        let (code, head, _) = get(LOCAL, &format!("{base}s0.ts"), "").await?;
        assert_eq!(code, 200);
        assert!(head.contains("content-type: video/mp2t"), "{head}");
        for name in [
            "s1.ts",
            "s2.ts",
            "s12.ts.tmp",
            "x.txt",
            "sub/s1.ts",
            "../s0.ts",
            "",
            "s.ts",
            "s1234567.ts",
        ] {
            assert_eq!(
                get(LOCAL, &format!("{base}{name}"), "").await?.0,
                404,
                "{name}"
            );
        }
        assert_eq!(get(LOCAL, base.trim_end_matches('/'), "").await?.0, 404);
        // A file item has no names under its token.
        let f = file(10)?;
        let fp = s.publish(f.reopen()?, "video/mp4")?;
        assert_eq!(
            get(LOCAL, &format!("{}/index.m3u8", fp.url), "").await?.0,
            404
        );
        // The token of another device's session.
        let url = format!("{}{}", other.base, &p.url[s.base.len()..]);
        assert_eq!(get(OTHER, &url, "").await?.0, 404);
        s.revoke(&p);
        assert_eq!(get(LOCAL, &p.url, "").await?.0, 404);
        Ok(())
    }

    /// B5 (#39, #36): the playlist of a live transcode goes to the receiver without an absolute URI and without an
    /// unknown tag. A VOD playlist comes from memory: a file that ffmpeg puts in the folder does not change it.
    #[tokio::test]
    async fn b5_playlist_from_allow_list_or_memory() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(
            dir.path().join("index.m3u8"),
            "#EXTM3U\n#EXT-X-SESSION-DATA:DATA-ID=\"x\",URI=\"http://evil/d\"\n#EXTINF:4.000000,\n\
             http://evil/s0.ts\n#EXTINF:4.000000,\ns1.ts\n",
        )?;
        let http = Http::new(0);
        let s = http.open(LOCAL).await?;
        let live = s.publish_hls(dir.path(), None)?;
        let (code, head, body) = get(LOCAL, &live.url, "").await?;
        assert_eq!(
            (code, String::from_utf8_lossy(&body).as_ref()),
            (
                200,
                "#EXTM3U\n#EXTINF:4.000000,\n#EXTINF:4.000000,\ns1.ts\n"
            )
        );
        assert!(
            head.contains("content-type: application/vnd.apple.mpegurl"),
            "{head}"
        );
        // HEAD: the length, no body.
        let (host, path) = live.url["http://".len()..]
            .split_once('/')
            .unwrap_or_default();
        let mut c = tokio::net::TcpStream::connect(host).await?;
        let req = format!("HEAD /{path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        c.write_all(req.as_bytes()).await?;
        let mut raw = String::new();
        c.read_to_string(&mut raw).await?;
        assert!(
            raw.to_lowercase().contains("content-length: 50\r\n") && raw.ends_with("\r\n\r\n"),
            "{raw}"
        );
        let (v, _rx) = crate::transcode::tests::vod(dir.path(), 3);
        let vod = s.publish_hls(dir.path(), Some(v.clone()))?;
        let (code, _, body) = get(LOCAL, &vod.url, "").await?;
        assert_eq!((code, body.as_slice()), (200, v.playlist().as_bytes()));
        Ok(())
    }

    /// B2 (#36): on Windows, nobody can rename or replace a segment while the server holds it from the check until
    /// `ServeFile` has opened its path again.
    #[cfg(windows)]
    #[test]
    fn b2_windows_segment_cannot_move_during_the_check() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let seg = dir.path().join("s0.ts");
        std::fs::write(&seg, b"ts")?;
        let held = open_segment(&seg).ok_or_else(|| io::Error::other("no segment"))?;
        assert!(
            std::fs::rename(&seg, dir.path().join("s9.ts")).is_err(),
            "rename of a checked segment"
        );
        drop(held);
        std::fs::rename(&seg, dir.path().join("s9.ts"))?;
        Ok(())
    }

    #[tokio::test]
    async fn ut_net_003_token_url_without_path() -> io::Result<()> {
        let f = file(10)?;
        let http = Http::new(0);
        let s = http.open(LOCAL).await?;
        let p = s.publish(f.reopen()?, "video/mp4")?;
        let name = f.path().file_name().and_then(|n| n.to_str()).unwrap_or("x");
        assert!(!p.url.contains(name));
        let token = p.url.rsplit('/').next().unwrap_or_default();
        assert_eq!(token.len(), 2 * TOKEN_BYTES);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(s.publish(f.reopen()?, "video/mp4")?.url, p.url);
        for path in [
            "/t/00000000000000000000000000000000".to_owned(),
            format!("/t/{token}/../{name}"),
            format!("/{token}"),
            // The file path (Windows: `/C:/…`, as in a URL).
            format!(
                "/{}",
                f.path()
                    .display()
                    .to_string()
                    .replace('\\', "/")
                    .trim_start_matches('/')
            ),
            "/t/".into(),
        ] {
            let (code, _, _) = get(LOCAL, &format!("{}{path}", s.base), "").await?;
            assert_eq!(code, 404, "{path}");
        }
        s.revoke(&p);
        assert_eq!(get(LOCAL, &p.url, "").await?.0, 404);
        Ok(())
    }

    #[tokio::test]
    async fn ut_net_004_local_address_routes_to_device() -> io::Result<()> {
        assert_eq!(local_addr_for(LOCAL)?, LOCAL);
        let lan = IpAddr::from([172, 20, 0, 5]);
        assert!(
            check_local(lan, LOCAL).is_err(),
            "no loopback for a LAN device"
        );
        assert!(check_local(lan, IpAddr::from([172, 20, 0, 2])).is_ok());
        assert!(check_local(LOCAL, LOCAL).is_ok());
        assert!(
            check_local(
                "::1".parse().map_err(io::Error::other)?,
                "::1".parse().map_err(io::Error::other)?
            )
            .is_ok()
        );
        assert_eq!(
            canonical("::ffff:172.20.0.1".parse().map_err(io::Error::other)?),
            IpAddr::from([172, 20, 0, 1])
        );
        Ok(())
    }

    #[tokio::test]
    async fn ut_net_005_fixed_port() -> io::Result<()> {
        // Pick a free port, then ask for it.
        let port = fixed_port()?;
        let s = Http::new(port).open(LOCAL).await?;
        assert_eq!(s.base, format!("http://127.0.0.1:{port}"));
        assert_eq!(sjurygg_core::settings::Settings::default().port, 47800);
        Ok(())
    }

    /// A port that another listener holds fails after the bind tries, in about 200 ms.
    #[tokio::test]
    async fn ut_net_005_port_held_by_another_listener_fails() -> io::Result<()> {
        let busy = std::net::TcpListener::bind((LOCAL, 0))?;
        let t = std::time::Instant::now();
        let r = Http::new(busy.local_addr()?.port()).open(LOCAL).await;
        let took = t.elapsed();
        assert_eq!(r.err().map(|e| e.kind()), Some(io::ErrorKind::AddrInUse));
        assert!(
            took >= Duration::from_millis(150) && took < Duration::from_secs(1),
            "{took:?}"
        );
        Ok(())
    }

    /// A port that is free again within the bind tries opens.
    #[tokio::test]
    async fn ut_net_005_port_free_again_soon_opens() -> io::Result<()> {
        let busy = std::net::TcpListener::bind((LOCAL, 0))?;
        let port = busy.local_addr()?.port();
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            drop(busy);
        });
        Http::new(port).open(LOCAL).await?;
        release.await.map_err(io::Error::other)?;
        Ok(())
    }

    #[tokio::test]
    async fn ut_net_002_other_address_closed_before_any_byte() -> io::Result<()> {
        let f = file(10)?;
        let http = Http::new(0);
        let s = http.open(LOCAL).await?;
        let p = s.publish(f.reopen()?, "video/mp4")?;
        // An error (reset) or an empty read: no byte of a response.
        let r = get(OTHER, &p.url, "").await;
        assert!(
            r.as_ref().is_err() || r.as_ref().is_ok_and(|r| r.0 == 0 && r.2.is_empty()),
            "{r:?}"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn ut_net_005_sessions_that_open_together_share_the_port() -> io::Result<()> {
        for _ in 0..20 {
            let port = fixed_port()?;
            let http = Http::new(port);
            let opens: Vec<_> = (0..8)
                .map(|_| {
                    let h = http.clone();
                    tokio::spawn(async move { h.open(LOCAL).await })
                })
                .collect();
            let mut sessions = Vec::new();
            for o in opens {
                sessions.push(o.await.map_err(io::Error::other)??);
            }
            // The last session ends, and a new one opens the same port at once.
            drop(sessions);
            http.open(LOCAL).await?;
        }
        Ok(())
    }

    /// B2: the connection tasks end with the listener. A response in progress stops when the last session ends.
    #[tokio::test]
    async fn b2_response_in_progress_closes_with_the_last_session() -> io::Result<()> {
        const LEN: u64 = 256 << 20;
        let f = tempfile::NamedTempFile::new()?;
        f.as_file().set_len(LEN)?;
        let http = Http::new(0);
        let s = http.open(LOCAL).await?;
        let p = s.publish(f.reopen()?, "video/mp4")?;
        let rest = &p.url["http://".len()..];
        let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let mut c = tokio::net::TcpStream::connect(host).await?;
        c.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
            .await?;
        let mut first = vec![0u8; 64 << 10];
        c.read_exact(&mut first).await?;
        drop(s);
        let mut total = first.len() as u64;
        let mut buf = vec![0u8; 1 << 20];
        let read_rest = async {
            loop {
                match c.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => total += n as u64,
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), read_rest)
            .await
            .map_err(|_| io::Error::other("the connection stays open"))?;
        assert!(total < LEN, "the whole file came: {total}");
        Ok(())
    }

    const BIG: u64 = 256 << 20;

    /// Starts to read the item `p` of `BIG` bytes. The answer goes on.
    async fn begin(p: &HttpItem) -> io::Result<tokio::net::TcpStream> {
        let rest = &p.url["http://".len()..];
        let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let mut c = tokio::net::TcpStream::connect(host).await?;
        c.write_all(
            format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .await?;
        c.read_exact(&mut [0u8; 64 << 10]).await?;
        Ok(c)
    }

    /// The bytes that still come until the connection ends.
    async fn rest(mut c: tokio::net::TcpStream) -> io::Result<u64> {
        let mut total = 0;
        let mut buf = vec![0u8; 1 << 20];
        let read = async {
            while let Ok(n @ 1..) = c.read(&mut buf).await {
                total += n as u64;
            }
        };
        tokio::time::timeout(Duration::from_secs(30), read)
            .await
            .map_err(|_| io::Error::other("the connection stays open"))?;
        Ok(total + (64 << 10))
    }

    /// B2: the end of a session cuts its responses in progress, also while another session keeps the listener open, and
    /// also a response of an item that was revoked before.
    #[tokio::test]
    async fn b2_response_in_progress_ends_with_its_session() -> io::Result<()> {
        let f = tempfile::NamedTempFile::new()?;
        f.as_file().set_len(BIG)?;
        let http = Http::new(0);
        let (s, other) = (http.open(LOCAL).await?, http.open(LOCAL).await?);
        let (p, before) = (
            s.publish(f.reopen()?, "video/mp4")?,
            s.publish(f.reopen()?, "video/mp4")?,
        );
        let kept = other.publish(f.reopen()?, "video/mp4")?;
        let (a, b, c) = (begin(&p).await?, begin(&before).await?, begin(&kept).await?);
        s.revoke(&before);
        drop(s);
        for (what, r) in [
            ("the item", rest(a).await?),
            ("the item before", rest(b).await?),
        ] {
            assert!(r < BIG, "{what}: the whole file came");
        }
        assert!(rest(c).await? > BIG, "the other session lost its response");
        Ok(())
    }

    /// B2: a response in progress of a revoked item ends after `cut_after`. Until then it goes on, so that the device
    /// can play the item before while the next one loads.
    #[tokio::test]
    async fn b2_response_in_progress_ends_after_a_revoke() -> io::Result<()> {
        let f = tempfile::NamedTempFile::new()?;
        f.as_file().set_len(BIG)?;
        for (cut_after, whole) in [(Duration::ZERO, false), (Duration::from_secs(600), true)] {
            let http = Http {
                cut_after,
                ..Http::new(0)
            };
            let s = http.open(LOCAL).await?;
            let p = s.publish(f.reopen()?, "video/mp4")?;
            let c = begin(&p).await?;
            s.revoke(&p);
            assert_eq!(get(LOCAL, &p.url, "").await?.0, 404, "a new request");
            assert_eq!(rest(c).await? > BIG, whole, "{cut_after:?}");
        }
        Ok(())
    }

    /// B2: at most 32 open connections per listener. Connection 33 waits until one closes.
    #[tokio::test]
    async fn b2_connection_33_waits_while_32_are_open() -> io::Result<()> {
        let f = file(10)?;
        let http = Http {
            header_timeout: Duration::from_secs(60),
            ..Http::new(0)
        };
        let s = http.open(LOCAL).await?;
        let p = s.publish(f.reopen()?, "video/mp4")?;
        let to = &s.base["http://".len()..];
        let mut idle = Vec::new();
        for _ in 0..32 {
            idle.push(tokio::net::TcpStream::connect(to).await?);
        }
        let url = p.url.clone();
        let mut third = tokio::spawn(async move { get(LOCAL, &url, "").await });
        let early = tokio::time::timeout(Duration::from_millis(500), &mut third).await;
        assert!(early.is_err(), "connection 33 was served while 32 are open");
        drop(idle.pop());
        let r = tokio::time::timeout(Duration::from_secs(5), third)
            .await
            .map_err(|_| io::Error::other("connection 33 was not served after one closed"))?
            .map_err(io::Error::other)??;
        assert_eq!(r.0, 200);
        Ok(())
    }
}
