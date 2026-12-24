//! Daemon1 and Session1 on the session bus (ARCHITECTURE.md §4). `Cast` is trust boundary B1.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use sjurygg_core::queue::{filter_media, is_media_mime, natural_cmp};
use sjurygg_dbus::zbus::object_server::SignalEmitter;
use sjurygg_dbus::zbus::{self, Connection, interface};
use sjurygg_dbus::zbus::{OwnedObjectPath, OwnedVariant};
use sjurygg_dbus::{
    CastMode, DAEMON_PATH, DeviceRow, Error, SessionStatus, parse_cast_mode, session_path,
};
use tokio::sync::{mpsc, oneshot, watch};

use crate::devices::{Device, Registry, manual_id, parse_manual, same_endpoint};
use crate::sessions::{CastMode as QueueMode, QueueItem, SessionCommand, SessionState};
use crate::settings::{Store, set_key, set_limit};

/// What `dbus_api` sends to the session manager.
#[derive(Debug)]
pub enum ManagerCommand {
    /// Start a session on `device`, or change the queue of its session. `files` are media files at canonical paths
    /// that the user can read (trust boundary B1, checked here). Folders are expanded here. `skipped` counts the
    /// non-media files that were left out (REQ-FMI-002).
    Cast {
        device: Device,
        files: Vec<QueueItem>,
        skipped: usize,
        mode: QueueMode,
        reply: oneshot::Sender<Result<SessionHandle, Error>>,
    },
}

/// The reply of the session manager to `Cast`. For a device that already has a session, the reply carries the same
/// `id`. The session ends when it drops the `watch::Sender` of `status`: then the object path goes away.
#[derive(Debug)]
pub struct SessionHandle {
    pub id: u32,
    /// The `skipped` count of the command, for the notification of REQ-FMI-002.
    pub skipped: usize,
    /// Session1 methods. Values are range-checked before they are sent.
    pub control: mpsc::Sender<SessionCommand>,
    pub status: watch::Receiver<SessionStatus>,
    /// The `Error(s code, as args)` signal of Session1. `None` for a session that has its object already.
    pub errors: Option<mpsc::Receiver<(String, Vec<String>)>>,
    /// The firewalld zone of the last `FetchBlocked` of the session, when "Open Port" can open it (REQ-NET-010).
    pub zone: FirewallZone,
    /// The state of the session task, for the wait of `CastYouTube`. `None` in tests with a fake manager.
    pub state: Option<watch::Receiver<SessionState>>,
}

/// See [`SessionHandle::zone`].
pub type FirewallZone = Arc<Mutex<Option<String>>>;

/// Most URIs in one `Cast` call.
pub const MAX_URIS: usize = 10_000;
/// Most manual devices in the settings.
pub const MAX_MANUAL_DEVICES: usize = 64;

/// State that D-Bus calls and the discovery task share. No lock is held across an `await`. `registry` is always the
/// last lock taken.
pub struct Shared {
    pub registry: Mutex<Registry>,
    pub settings: Mutex<Store>,
    /// Device ID to session number, for the sessions that run.
    live: Mutex<HashMap<String, u32>>,
    /// The connections that get the objects and the signals.
    pub peers: Peers,
    /// firewalld (REQ-NET-010). Not set on Windows.
    pub firewall: std::sync::OnceLock<Arc<crate::system::Firewall>>,
    /// Tests only: the fake `youtube.com` for new sessions (REQ-WEB-050).
    #[cfg(test)]
    pub lounge: Mutex<Option<Arc<crate::youtube::Lounge>>>,
}

/// The connections of the daemon (ARCHITECTURE.md §4). Unix: one, the session bus. Windows: one peer connection for
/// each client, each with its own object server. Each connection has `Daemon1`, the object manager and all sessions.
#[derive(Default)]
pub struct Peers {
    conns: Mutex<Vec<Connection>>,
    /// The live session objects, for a connection that comes later.
    sessions: Mutex<BTreeMap<u32, Session1>>,
}

/// Windows: the time for one send to one client. A client that does not read blocks its pipe; after this time the
/// daemon drops it, so that it does not stop the sends to the other clients.
#[cfg(windows)]
const PEER_SEND: std::time::Duration = std::time::Duration::from_secs(2);

impl Peers {
    pub fn all(&self) -> Vec<Connection> {
        lock(&self.conns).clone()
    }

    /// One send `f` (a signal, or an object change that sends one) to `conn`. Windows: at most [`PEER_SEND`], then
    /// the daemon drops and closes `conn` and gives `None`. Unix: the bus buffers, and no limit applies (zbus does
    /// not promise that a cancelled send leaves the bus connection usable).
    pub async fn send<T>(
        &self,
        conn: &Connection,
        f: impl std::future::Future<Output = T>,
    ) -> Option<T> {
        #[cfg(windows)]
        return match tokio::time::timeout(PEER_SEND, f).await {
            Ok(v) => Some(v),
            Err(_) => {
                tracing::warn!("a client did not read for {PEER_SEND:?}: it is dropped");
                self.remove(conn);
                tokio::spawn(conn.clone().close());
                None
            }
        };
        #[cfg(unix)]
        {
            let _ = conn;
            Some(f.await)
        }
    }

    /// Adds a connection and serves the live sessions on it.
    pub async fn add(&self, conn: Connection) {
        lock(&self.conns).push(conn.clone());
        let live: Vec<_> = lock(&self.sessions)
            .iter()
            .map(|(&id, o)| (id, o.clone()))
            .collect();
        for (id, object) in live {
            let path = session_path(id);
            match self
                .send(&conn, conn.object_server().at(path.as_str(), object))
                .await
            {
                // The send timed out: `send` dropped the connection.
                None => break,
                Some(Err(e)) => tracing::warn!("session {id} not served on a new connection: {e}"),
                Some(Ok(_)) => {}
            }
            // The session can end between the snapshot and `at`: `watch_session` removes it from `sessions`, then
            // from each connection of `all`. Seen here: it is gone, remove it. Not seen: the removal comes later
            // and finds this connection in `all`.
            if !lock(&self.sessions).contains_key(&id) {
                let _ = conn
                    .object_server()
                    .remove::<Session1, _>(path.as_str())
                    .await;
            }
        }
    }

    /// Removes a closed connection.
    #[cfg(any(windows, all(test, feature = "it")))]
    pub fn remove(&self, conn: &Connection) {
        lock(&self.conns).retain(|c| !same(c, conn));
    }
}

/// True for two handles of one connection. zbus has no `PartialEq` for `Connection`; each connection has one
/// object server, in the shared inner part.
fn same(a: &Connection, b: &Connection) -> bool {
    std::ptr::eq(a.object_server(), b.object_server())
}

impl Shared {
    /// True while a session runs.
    pub fn casting(&self) -> bool {
        !lock(&self.live).is_empty()
    }

    pub fn new(settings: Store) -> Arc<Self> {
        let mut registry = Registry::default();
        registry.set_manual(&settings.get().devices);
        Arc::new(Self {
            registry: Mutex::new(registry),
            settings: Mutex::new(settings),
            live: Mutex::new(HashMap::new()),
            peers: Peers::default(),
            firewall: std::sync::OnceLock::new(),
            #[cfg(test)]
            lounge: Mutex::new(None),
        })
    }
}

/// A poisoned lock means a panic in another call. The data is still consistent: each change is one assignment.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Turns a `file://` URI into a path. Only an empty host or `localhost`. No query, no fragment, no NUL byte.
fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let out = decode_uri_path(uri)?;
    #[cfg(unix)]
    let path = OsString::from_vec(out);
    #[cfg(windows)]
    let path = OsString::from(windows_drive_path(&String::from_utf8(out).ok()?)?);
    Some(PathBuf::from(path))
}

/// The decoded path part of a `file://` URI: it starts with `/`. Only an empty host or `localhost`. No query, no
/// fragment, no NUL byte.
fn decode_uri_path(uri: &str) -> Option<Vec<u8>> {
    let rest = uri.strip_prefix("file://")?;
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    if !path.starts_with('/') || path.contains(['?', '#']) {
        return None;
    }
    let mut out = Vec::with_capacity(path.len());
    let mut bytes = path.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let hex = [bytes.next()?, bytes.next()?];
            // `from_str_radix` alone accepts a sign, as in `%+f`.
            if !hex.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            out.push(u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?);
        } else {
            out.push(b);
        }
    }
    (!out.contains(&0)).then_some(out)
}

/// Windows (B1): the decoded URI path `/X:/…` as the absolute path `X:/…`. Anything else is refused: no `\`, so no UNC
/// (`\\server`) and no device path (`\\?\`); no path without a drive (`/etc/passwd` would be relative to the current
/// drive); no drive-relative `X:a`; no other `:` (NTFS alternate data streams). Platform-neutral, so the tests run on
/// Linux.
/// ponytail: no UNC paths.
#[cfg_attr(unix, allow(dead_code))]
fn windows_drive_path(decoded: &str) -> Option<&str> {
    let p = decoded.strip_prefix('/')?;
    let b = p.as_bytes();
    let drive = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/';
    (drive && !p.contains('\\') && !p[2..].contains(':')).then_some(p)
}

/// Trust boundary B1 for one path: the canonical path of a regular file or a folder that the daemon's user can read,
/// and true for a folder. Symbolic links are resolved first.
fn check_path(path: &Path) -> Option<(PathBuf, bool)> {
    let real = std::fs::canonicalize(path).ok()?;
    let meta = std::fs::metadata(&real).ok()?;
    // Open only after the type check: an open of a FIFO blocks.
    let readable = if meta.is_file() {
        std::fs::File::open(&real).is_ok()
    } else if meta.is_dir() {
        std::fs::read_dir(&real).is_ok()
    } else {
        false
    };
    readable.then_some((real, meta.is_dir()))
}

/// Trust boundary B1: accepts only a `file://` URI of a regular file or a folder that the daemon's user can read.
/// Returns the canonical path, and true for a folder.
pub fn check_uri(uri: &str) -> Result<(PathBuf, bool), Error> {
    let bad = || Error::InvalidUri(uri.to_string());
    let path = uri_to_path(uri).ok_or_else(bad)?;
    check_path(&path).ok_or_else(bad)
}

/// A video, audio or image file by its name (REQ-FMI-002).
fn media_name(name: &str) -> bool {
    is_media_mime(mime_guess::from_path(name).first_raw().unwrap_or_default())
}

fn too_many() -> Error {
    Error::InvalidArgument(format!("more than {MAX_URIS} files"))
}

/// Adds the media files of a folder to `files`, by name in natural order, without subfolders (REQ-FMI-004,
/// REQ-FMI-002). The name is tested first; only a media name gets the check of [`check_path`] (B1), so a symbolic
/// link counts when its target passes, also a target out of the folder. An entry that fails the check is left out.
/// Counts the non-media names in `skipped`. Stops at the limit of [`MAX_URIS`] files.
fn expand_folder(dir: &Path, files: &mut Vec<QueueItem>, skipped: &mut usize) -> Result<(), Error> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    let mut found = Vec::new();
    for e in entries.flatten() {
        let title = e.file_name().to_string_lossy().into_owned();
        if !media_name(&title) {
            // A subfolder is not a skipped file. `file_type` does not follow a link and needs no extra stat call.
            if !e.file_type().is_ok_and(|t| t.is_dir()) {
                *skipped += 1;
            }
            continue;
        }
        if files.len() + found.len() >= MAX_URIS {
            return Err(too_many());
        }
        if let Some((path, false)) = check_path(&e.path()) {
            found.push(QueueItem {
                path,
                title,
                web: None,
            });
        }
    }
    found.sort_by(|a, b| natural_cmp(&a.title, &b.title));
    files.extend(found);
    Ok(())
}

/// Checks each URI (B1) and puts the files of each folder in its place. Non-media files are left out and counted
/// (REQ-FMI-002). A folder that comes twice counts once. The limit of [`MAX_URIS`] counts the files. Returns the
/// files and the count of skipped files.
pub fn check_uris(uris: &[String]) -> Result<(Vec<QueueItem>, usize), Error> {
    let mut files = Vec::new();
    let mut skipped = 0;
    let mut folders = std::collections::HashSet::new();
    for u in uris {
        match check_uri(u)? {
            (dir, true) => {
                if folders.insert(dir.clone()) {
                    expand_folder(&dir, &mut files, &mut skipped)?;
                }
            }
            (path, false) => {
                // The selected name, also for a symbolic link.
                let title = uri_to_path(u)
                    .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                    .unwrap_or_default();
                files.push(QueueItem {
                    path,
                    title,
                    web: None,
                });
            }
        }
        if files.len() > MAX_URIS {
            return Err(too_many());
        }
    }
    let (files, n) = filter_media(files, |i| {
        mime_guess::from_path(&i.title)
            .first_raw()
            .unwrap_or_default()
    });
    if files.is_empty() {
        return Err(Error::InvalidArgument("no media file".into()));
    }
    // The title goes to MPRIS, the receiver and the notifications. It is cleaned once here,
    // after the media check, which reads the extension.
    let files = files
        .into_iter()
        .map(|mut f| {
            f.title = sjurygg_core::device::sanitize_device_text(&f.title);
            f
        })
        .collect();
    Ok((files, skipped + n))
}

pub struct Daemon1 {
    shared: Arc<Shared>,
    sessions: mpsc::Sender<ManagerCommand>,
}

impl Daemon1 {
    /// The common end of `Cast` and `CastUrl`: the queue choice (REQ-CST-021), the session and its object.
    async fn enqueue(
        &self,
        device: Device,
        device_id: String,
        files: Vec<QueueItem>,
        skipped: usize,
        mode: CastMode,
        conn: &Connection,
    ) -> Result<(OwnedObjectPath, Option<watch::Receiver<SessionState>>), Error> {
        let playing = lock(&self.shared.live).contains_key(&device_id);
        let mode = match mode {
            CastMode::Ask => lock(&self.shared.settings).get().already_playing,
            m => m,
        };
        let mode = match (mode, playing) {
            (CastMode::Ask, true) => return Err(Error::AskUser),
            (CastMode::Replace, true) => QueueMode::Replace,
            _ => QueueMode::Append,
        };
        // An item that joins the end of a queue that plays does not play now.
        let now = !(playing && mode == QueueMode::Append);
        let unavailable = || Error::Unavailable("sessions".into());
        // The session connects with this key. The FCast backend connects a target with a key only after the TLS
        // handshake proved the key (REQ-DSC-012).
        let proved = device.fingerprint.clone();
        let (reply, answer) = oneshot::channel();
        let cmd = ManagerCommand::Cast {
            device,
            files,
            skipped,
            mode,
            reply,
        };
        self.sessions.send(cmd).await.map_err(|_| unavailable())?;
        let handle = answer.await.map_err(|_| unavailable())??;
        let state = handle.state.clone().filter(|_| now);
        // ponytail: the notification of REQ-FMI-002 comes with the system module. Until then, a log line.
        if handle.skipped > 0 {
            tracing::info!(
                "session {}: {} files are not media and were skipped",
                handle.id,
                handle.skipped
            );
        }
        let path = session_path(handle.id);
        // The status that a client can read first: taken before any connection serves the object. A change after it
        // reaches the watcher, also when the watcher task starts late (FLAKY2).
        let mut status = handle.status;
        let first = status.borrow_and_update().clone();
        let object = Session1 {
            device: device_id.clone(),
            control: handle.control,
            status: status.clone(),
            zone: handle.zone,
            firewall: self.shared.firewall.get().cloned(),
        };
        // The caller's connection first: an error there fails the call. Another connection can be closing.
        let added = conn
            .object_server()
            .at(path.as_str(), object.clone())
            .await?
            .is_none();
        // After the caller's `at`, before `all`: a peer that `add` adds now is in `all`, or its snapshot has the
        // session.
        lock(&self.shared.peers.sessions).insert(handle.id, object.clone());
        for other in self.shared.peers.all().iter().filter(|c| !same(c, conn)) {
            let at = other.object_server().at(path.as_str(), object.clone());
            let _ = self.shared.peers.send(other, at).await;
        }
        if added {
            lock(&self.shared.live).insert(device_id.clone(), handle.id);
            tokio::spawn(watch_session(
                self.shared.clone(),
                device_id,
                proved,
                handle.id,
                status,
                first,
                handle.errors,
            ));
            emit_devices_changed(&self.shared.peers).await;
        }
        Ok((OwnedObjectPath::try_from(path).map_err(Error::ZBus)?, state))
    }
}

/// The longest wait of `CastYouTube` for the YouTube app to take the video. After it, the call returns the session.
/// It stays below the 25 s default time limit of a D-Bus call, and above [`crate::youtube::DEADLINE`].
const YOUTUBE_WAIT: std::time::Duration = std::time::Duration::from_secs(23);

/// REQ-WEB-050: waits until the session plays `item`, or `item` failed, or the session ended, at most
/// [`YOUTUBE_WAIT`]. `item` is the one queue item of this call: the session keeps the same `Arc`. A failure of the
/// lounge interface gives `YouTubeUnavailable`, another failure of the item `Unsupported` with the reason.
async fn youtube_error(
    mut state: watch::Receiver<SessionState>,
    item: &Arc<crate::weburl::WebItem>,
) -> Option<Error> {
    use sjurygg_core::session::{SessionError, State as S};
    let at = |s: &SessionState, i: Option<usize>| {
        i.and_then(|i| s.queue.get(i))
            .and_then(|q| q.web.as_ref())
            .is_some_and(|w| Arc::ptr_eq(w, item))
    };
    let failed = |s: &SessionState| {
        s.error
            .as_ref()
            .filter(|e| e.kind == SessionError::ItemFailed && at(s, e.item))
            .map(|e| e.reason.clone())
    };
    let done = tokio::time::timeout(
        YOUTUBE_WAIT,
        state.wait_for(|s| {
            failed(s).is_some()
                || s.state.is_terminal()
                || at(s, s.current)
                    && matches!(s.state, S::Playing | S::Paused { .. } | S::Buffering)
        }),
    )
    .await;
    let why = match done {
        Ok(Ok(s)) => failed(&s)?,
        _ => return None,
    };
    Some(if why == crate::youtube::UNAVAILABLE {
        Error::YouTubeUnavailable(why)
    } else {
        Error::Unsupported(format!(
            "the device could not play the YouTube video: {why}"
        ))
    })
}

#[interface(name = "io.github.wireless_cable.Sjurygg.Daemon1")]
impl Daemon1 {
    fn list_devices(&self) -> Vec<DeviceRow> {
        let lan = crate::devices::lan();
        let live = lock(&self.shared.live);
        lock(&self.shared.registry)
            .iter()
            .map(|d| d.row(live.contains_key(&d.id), &lan))
            .collect()
    }

    async fn cast(
        &self,
        uris: Vec<String>,
        device_id: String,
        mode: String,
        #[zbus(connection)] conn: &Connection,
    ) -> Result<OwnedObjectPath, Error> {
        let mode = parse_cast_mode(&mode)
            .ok_or_else(|| Error::InvalidArgument(format!("mode {mode:?}")))?;
        let device = lock(&self.shared.registry)
            .get(&device_id)
            .cloned()
            .ok_or_else(|| Error::UnknownDevice(device_id.clone()))?;
        if uris.is_empty() {
            return Err(Error::InvalidArgument("no URI".into()));
        }
        if uris.len() > MAX_URIS {
            return Err(Error::InvalidArgument(format!("more than {MAX_URIS} URIs")));
        }
        let (files, skipped) = tokio::task::spawn_blocking(move || check_uris(&uris))
            .await
            .map_err(|e| Error::Unavailable(e.to_string()))??;
        self.enqueue(device, device_id, files, skipped, mode, conn)
            .await
            .map(|(p, _)| p)
    }

    /// REQ-WEB-001: a web video (sjurygg2go). `kind`: `file` or `hls`. `headers`: REQ-WEB-030. `options`:
    /// [`crate::weburl::OPTION_KEYS`]. `mode` and `AskUser` as in `Cast`.
    #[allow(clippy::too_many_arguments)]
    async fn cast_url(
        &self,
        url: String,
        kind: String,
        headers: HashMap<String, String>,
        options: HashMap<String, OwnedVariant>,
        device_id: String,
        mode: String,
        #[zbus(connection)] conn: &Connection,
    ) -> Result<OwnedObjectPath, Error> {
        let mode = parse_cast_mode(&mode)
            .ok_or_else(|| Error::InvalidArgument(format!("mode {mode:?}")))?;
        let device = lock(&self.shared.registry)
            .get(&device_id)
            .cloned()
            .ok_or_else(|| Error::UnknownDevice(device_id.clone()))?;
        let web = crate::weburl::check(&url, &kind, headers, options)?;
        let files = vec![QueueItem {
            path: PathBuf::new(),
            title: web.title.clone(),
            web: Some(std::sync::Arc::new(web)),
        }];
        self.enqueue(device, device_id, files, 0, mode, conn)
            .await
            .map(|(p, _)| p)
    }

    /// REQ-WEB-050: a YouTube video on a Google Cast device (sjurygg2go). `options`: `title` (s), `start` (d).
    /// `mode` and `AskUser` as in `CastUrl`. When the item plays now, the call waits until the YouTube app took it:
    /// a failure of the lounge interface gives `YouTubeUnavailable`. FCast gives `Unsupported`.
    #[zbus(name = "CastYouTube")]
    async fn cast_youtube(
        &self,
        video_id: String,
        options: HashMap<String, OwnedVariant>,
        device_id: String,
        mode: String,
        #[zbus(connection)] conn: &Connection,
    ) -> Result<OwnedObjectPath, Error> {
        let mode = parse_cast_mode(&mode)
            .ok_or_else(|| Error::InvalidArgument(format!("mode {mode:?}")))?;
        let device = lock(&self.shared.registry)
            .get(&device_id)
            .cloned()
            .ok_or_else(|| Error::UnknownDevice(device_id.clone()))?;
        let web = Arc::new(crate::youtube::check(&video_id, options)?);
        // Before the queue choice: an FCast device never asks the user. A manual device with no protocol is
        // checked in the manager, after the probe.
        if device.protocol == Some(sjurygg_core::settings::Protocol::Fcast) {
            return Err(crate::manager::no_youtube());
        }
        let files = vec![QueueItem {
            path: PathBuf::new(),
            title: web.title.clone(),
            web: Some(web.clone()),
        }];
        let (path, state) = self
            .enqueue(device, device_id, files, 0, mode, conn)
            .await?;
        if let Some(s) = state
            && let Some(e) = youtube_error(s, &web).await
        {
            return Err(e);
        }
        Ok(path)
    }

    async fn add_device(
        &self,
        address_or_link: String,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> Result<String, Error> {
        let m = parse_manual(&address_or_link).map_err(Error::InvalidArgument)?;
        let id = manual_id(&m);
        self.change_manual(|list| {
            // Another entry for the same receiver must not go round its pin.
            let twin = list.iter().find(|d| {
                manual_id(d) != id
                    && same_endpoint(d, &m)
                    && (d.fcast_fingerprint.is_some() || m.fcast_fingerprint.is_some())
                    && d.fcast_fingerprint != m.fcast_fingerprint
            });
            if let Some(t) = twin {
                return Err(Error::InvalidArgument(format!(
                    "{} reaches the same receiver with another fingerprint. Remove it first.",
                    manual_id(t)
                )));
            }
            match list.iter().find(|d| manual_id(d) == id) {
                // REQ-DSC-011, REQ-DSC-012: a pin changes only through RemoveDevice.
                Some(old)
                    if old.fcast_fingerprint.is_some()
                        && old.fcast_fingerprint != m.fcast_fingerprint =>
                {
                    return Err(Error::InvalidArgument(format!(
                        "{id} has a pinned fingerprint. Remove the device first."
                    )));
                }
                Some(_) => {}
                None if list.len() >= MAX_MANUAL_DEVICES => {
                    return Err(Error::InvalidArgument(format!(
                        "more than {MAX_MANUAL_DEVICES} manual devices"
                    )));
                }
                None => {}
            }
            list.retain(|d| manual_id(d) != id);
            list.push(m);
            Ok(())
        })?;
        let _ = Self::devices_changed(&em).await;
        Ok(id)
    }

    async fn remove_device(
        &self,
        device_id: String,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> Result<(), Error> {
        let manual = lock(&self.shared.registry)
            .get(&device_id)
            .map(|d| d.manual);
        match manual {
            None => return Err(Error::UnknownDevice(device_id)),
            Some(false) => return Err(Error::NotManual(device_id)),
            Some(true) => {}
        }
        self.change_manual(|list| {
            list.retain(|d| manual_id(d) != device_id);
            Ok(())
        })?;
        let _ = Self::devices_changed(&em).await;
        Ok(())
    }

    fn get_settings(&self) -> HashMap<String, OwnedVariant> {
        lock(&self.shared.settings).to_dbus()
    }

    fn set_setting(&self, key: String, value: OwnedVariant) -> Result<(), Error> {
        lock(&self.shared.settings).update(|s| set_key(s, &key, &value))
    }

    /// REQ-MED-013. The device is in the registry, or it has a limit already: a limit of a device that does not
    /// announce now can change and go away.
    fn set_device_limit(
        &self,
        device_id: String,
        max_height: u32,
        max_bitrate: u64,
    ) -> Result<(), Error> {
        let known = lock(&self.shared.registry).get(&device_id).is_some();
        lock(&self.shared.settings).update(|s| {
            if !known && !s.limits.contains_key(&device_id) {
                return Err(Error::UnknownDevice(device_id.clone()));
            }
            set_limit(s, &device_id, max_height, max_bitrate)
        })
    }

    fn get_device_limits(&self) -> HashMap<String, (u32, u64)> {
        lock(&self.shared.settings)
            .get()
            .limits
            .iter()
            .map(|(id, l)| {
                (
                    id.clone(),
                    (l.max_height.unwrap_or(0), l.max_bitrate.unwrap_or(0)),
                )
            })
            .collect()
    }

    #[zbus(signal)]
    async fn devices_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

impl Daemon1 {
    /// Changes the manual devices in the settings file, then in the registry.
    fn change_manual(
        &self,
        f: impl FnOnce(&mut Vec<sjurygg_core::settings::ManualDevice>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut settings = lock(&self.shared.settings);
        settings.update(|s| f(&mut s.devices))?;
        lock(&self.shared.registry).set_manual(&settings.get().devices);
        Ok(())
    }
}

/// Emits `DevicesChanged` on each connection. A failure is logged only: the next change emits again.
pub async fn emit_devices_changed(peers: &Peers) {
    for conn in peers.all() {
        let r = match SignalEmitter::new(&conn, DAEMON_PATH) {
            Ok(em) => peers.send(&conn, Daemon1::devices_changed(&em)).await,
            Err(e) => Some(Err(e)),
        };
        match r {
            // The client closed its connection (a CLI that ends): no fault.
            Some(Err(zbus::Error::InputOutput(e)))
                if e.kind() == std::io::ErrorKind::BrokenPipe =>
            {
                tracing::debug!("DevicesChanged not sent: the client closed: {e}");
            }
            Some(Err(e)) => tracing::warn!("DevicesChanged not sent: {e}"),
            _ => {}
        }
    }
}

/// Serves Daemon1 and the object manager for the sessions, then takes the bus name. Fails when another daemon has
/// the name: sjuryggd does not wait in the queue.
#[cfg(unix)]
pub async fn serve(
    builder: zbus::connection::Builder<'_>,
    shared: Arc<Shared>,
    sessions: mpsc::Sender<ManagerCommand>,
) -> zbus::Result<Connection> {
    use sjurygg_dbus::APP_ID;
    use zbus::fdo::{RequestNameFlags, RequestNameReply};
    let conn = builder
        .serve_at(
            DAEMON_PATH,
            Daemon1 {
                shared: shared.clone(),
                sessions,
            },
        )
        .serve_at(DAEMON_PATH, zbus::fdo::ObjectManager)
        .build()
        .await?;
    match conn
        .request_name_with_flags(APP_ID, RequestNameFlags::DO_NOT_QUEUE)
        .await?
    {
        RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner => {
            shared.peers.add(conn.clone()).await;
            Ok(conn)
        }
        _ => Err(zbus::Error::NameTaken),
    }
}

/// Windows: serves one client over its peer connection (`stream` is the connected pipe instance), with its own
/// object server. The method calls go to `calls` for [`idle_exit`]. Returns when the client closes the connection.
#[cfg(any(windows, all(test, feature = "it")))]
pub async fn serve_peer<T>(
    stream: T,
    shared: Arc<Shared>,
    sessions: mpsc::Sender<ManagerCommand>,
    calls: mpsc::UnboundedSender<zbus::Message>,
) -> zbus::Result<()>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + std::fmt::Debug + Send + Sync + 'static,
{
    use futures_util::StreamExt;
    let conn = sjurygg_dbus::peer::server(stream)?
        .serve_at(
            DAEMON_PATH,
            Daemon1 {
                shared: shared.clone(),
                sessions,
            },
        )
        .serve_at(DAEMON_PATH, zbus::fdo::ObjectManager)
        .build()
        .await?;
    // Before `add`: a session that `add` serves sends its signals to a connection that reads.
    let mut stream = zbus::MessageStream::from(&conn);
    shared.peers.add(conn.clone()).await;
    while let Some(m) = stream.next().await {
        if let Ok(m) = m
            && m.message_type() == zbus::message::Type::MethodCall
        {
            let _ = calls.send(m);
        }
    }
    shared.peers.remove(&conn);
    Ok(())
}

#[derive(Clone)]
struct Session1 {
    device: String,
    control: mpsc::Sender<SessionCommand>,
    status: watch::Receiver<SessionStatus>,
    zone: FirewallZone,
    firewall: Option<Arc<crate::system::Firewall>>,
}

impl Session1 {
    async fn send(&self, c: SessionCommand) -> Result<(), Error> {
        self.control
            .send(c)
            .await
            .map_err(|_| Error::Unavailable("session".into()))
    }
}

#[interface(name = "io.github.wireless_cable.Sjurygg.Session1")]
impl Session1 {
    async fn pause(&self) -> Result<(), Error> {
        self.send(SessionCommand::Pause).await
    }
    async fn resume(&self) -> Result<(), Error> {
        self.send(SessionCommand::Resume).await
    }
    async fn next(&self) -> Result<(), Error> {
        self.send(SessionCommand::Next).await
    }
    async fn previous(&self) -> Result<(), Error> {
        self.send(SessionCommand::Previous).await
    }
    async fn stop(&self) -> Result<(), Error> {
        self.send(SessionCommand::Stop).await
    }
    async fn seek(&self, seconds: f64) -> Result<(), Error> {
        if !(seconds.is_finite() && seconds >= 0.0) {
            return Err(Error::InvalidArgument(format!("seek {seconds}")));
        }
        self.send(SessionCommand::Seek(seconds)).await
    }
    async fn set_volume(&self, level: f64) -> Result<(), Error> {
        if !(0.0..=1.0).contains(&level) {
            return Err(Error::InvalidArgument(format!("volume {level}")));
        }
        self.send(SessionCommand::SetVolume(level)).await
    }
    async fn set_text_track(&self, id: String) -> Result<(), Error> {
        let known = id.is_empty()
            || self
                .status
                .borrow()
                .text_tracks
                .iter()
                .any(|(t, _)| *t == id);
        let bad = || Error::InvalidArgument(format!("text track {id:?}"));
        if !known {
            return Err(bad());
        }
        let track = match id.as_str() {
            "" => None,
            n => Some(n.parse::<u32>().map_err(|_| bad())?),
        };
        self.send(SessionCommand::SetTextTrack(track)).await
    }
    async fn set_burn_in(&self, on: bool) -> Result<(), Error> {
        self.send(SessionCommand::SetBurnIn(on)).await
    }

    // Keep this method last: its argument is `out`. busctl (systemd 262) keeps the direction of the last method
    // argument in a child node and reads it for the signal arguments that follow. With `in` there, `busctl tree`
    // prints "Unexpected signal <arg> direction value 'in'" (sjurygg2go).
    /// REQ-NET-010: opens the daemon's own port, TCP, in the zone of the last `FetchBlocked` of this session (the zone
    /// that the client showed). The caller gives no value (B1). polkit asks for the password. False: no such zone,
    /// another open runs, or polkit refused.
    async fn open_firewall_port(&self) -> Result<bool, Error> {
        let zone = lock(&self.zone).clone();
        match (&self.firewall, zone) {
            (Some(f), Some(z)) => f.open(&z).await.map_err(Error::Unavailable),
            _ => Ok(false),
        }
    }

    #[zbus(property)]
    fn device(&self) -> String {
        self.device.clone()
    }
    #[zbus(property)]
    fn state(&self) -> String {
        self.status.borrow().state.clone()
    }
    #[zbus(property)]
    fn position(&self) -> f64 {
        self.status.borrow().position
    }
    #[zbus(property)]
    fn duration(&self) -> f64 {
        self.status.borrow().duration
    }
    #[zbus(property)]
    fn item(&self) -> String {
        self.status.borrow().item.clone()
    }
    #[zbus(property)]
    fn queue(&self) -> Vec<String> {
        self.status.borrow().queue.clone()
    }
    #[zbus(property)]
    fn text_tracks(&self) -> Vec<(String, String)> {
        self.status.borrow().text_tracks.clone()
    }
    #[zbus(property)]
    fn transcode(&self) -> bool {
        self.status.borrow().transcode
    }

    #[zbus(signal)]
    async fn error(emitter: &SignalEmitter<'_>, code: &str, args: Vec<String>) -> zbus::Result<()>;

    /// REQ-WEB-002: the session ended. `reason`: `finished`, `item_failed`, `stopped`, `connect_failed` or
    /// `device_lost`.
    /// `last_position`: seconds in the last item. The object goes away after this signal.
    #[zbus(signal)]
    async fn ended(
        emitter: &SignalEmitter<'_>,
        reason: &str,
        last_position: f64,
    ) -> zbus::Result<()>;
}

/// Sends property changes and `Error` signals of one session. Removes the object when the session ends.
/// The session states that need an open connection to the device.
fn connected(state: &str) -> bool {
    matches!(
        state,
        "loading" | "playing" | "paused" | "buffering" | "item_error"
    )
}

/// A session in a connected state connected with `proved`, so the TLS handshake proved that key. A "new key" mark
/// of the device goes when `proved` is its link pin (REQ-DSC-011).
fn mark_proved(shared: &Shared, device_id: &str, proved: Option<&str>, state: &str) {
    if let Some(fp) = proved
        && connected(state)
    {
        lock(&shared.registry).key_proved(device_id, fp);
    }
}

async fn watch_session(
    shared: Arc<Shared>,
    device_id: String,
    proved: Option<String>,
    id: u32,
    mut status: watch::Receiver<SessionStatus>,
    // The status before the object was served; `status` has it marked as seen.
    mut last: SessionStatus,
    mut errors: Option<mpsc::Receiver<(String, Vec<String>)>>,
) {
    let path = session_path(id);
    mark_proved(&shared, &device_id, proved.as_deref(), &last.state);
    let mut errors_open = errors.is_some();
    let emit = async |code: String, args: Vec<String>| {
        for conn in shared.peers.all() {
            if let Ok(em) = SignalEmitter::new(&conn, path.as_str()) {
                let _ = shared
                    .peers
                    .send(&conn, Session1::error(&em, &code, args.clone()))
                    .await;
            }
        }
    };
    loop {
        tokio::select! {
            // Errors first: `sjurygg cast --wait` ends at the state `stopped` and must have the error before it.
            biased;
            err = async { errors.as_mut()?.recv().await }, if errors_open => match err {
                Some((code, args)) => emit(code, args).await,
                None => errors_open = false,
            },
            changed = status.changed() => {
                if changed.is_err() {
                    break;
                }
                let now = status.borrow_and_update().clone();
                mark_proved(&shared, &device_id, proved.as_deref(), &now.state);
                for conn in shared.peers.all() {
                    let r = shared.peers.send(&conn, emit_changes(&conn, &path, &last, &now)).await;
                    if let Some(Err(e)) = r {
                        tracing::debug!("session {id}: property change not sent: {e}");
                    }
                }
                last = now;
            }
        }
    }
    // An error that came with the end of the session.
    while let Some(Ok((code, args))) = errors.as_mut().map(|e| e.try_recv()) {
        emit(code, args).await;
    }
    let reason = if last.end.is_empty() {
        "stopped"
    } else {
        last.end.as_str()
    };
    for conn in shared.peers.all() {
        if let Ok(em) = SignalEmitter::new(&conn, path.as_str()) {
            let _ = shared
                .peers
                .send(&conn, Session1::ended(&em, reason, last.position))
                .await;
        }
    }
    lock(&shared.peers.sessions).remove(&id);
    for conn in shared.peers.all() {
        let remove = conn.object_server().remove::<Session1, _>(path.as_str());
        let _ = shared.peers.send(&conn, remove).await;
    }
    {
        let mut live = lock(&shared.live);
        if live.get(&device_id) == Some(&id) {
            live.remove(&device_id);
        }
    }
    emit_devices_changed(&shared.peers).await;
}

async fn emit_changes(
    conn: &Connection,
    path: &str,
    a: &SessionStatus,
    b: &SessionStatus,
) -> zbus::Result<()> {
    let iface = conn.object_server().interface::<_, Session1>(path).await?;
    let em = iface.signal_emitter();
    let s = iface.get().await;
    if a.state != b.state {
        s.state_changed(em).await?;
    }
    if a.position != b.position {
        s.position_changed(em).await?;
    }
    if a.duration != b.duration {
        s.duration_changed(em).await?;
    }
    if a.item != b.item {
        s.item_changed(em).await?;
    }
    if a.queue != b.queue {
        s.queue_changed(em).await?;
    }
    if a.text_tracks != b.text_tracks {
        s.text_tracks_changed(em).await?;
    }
    if a.transcode != b.transcode {
        s.transcode_changed(em).await?;
    }
    Ok(())
}

/// Why [`idle_exit`] returned.
#[derive(Debug, PartialEq, Eq)]
pub enum IdleEnd {
    Limit,
    Replaced,
}

/// True when the program file of this process was replaced or removed: Linux shows " (deleted)" after the path.
/// Always false on other systems.
pub fn exe_replaced() -> bool {
    #[cfg(target_os = "linux")]
    return std::fs::read_link("/proc/self/exe").is_ok_and(|p| deleted(&p));
    #[cfg(not(target_os = "linux"))]
    false
}

#[cfg(target_os = "linux")]
fn deleted(exe: &std::path::Path) -> bool {
    exe.to_string_lossy().ends_with(" (deleted)")
}

/// Returns when no session ran and no method call came in for `limit`. A client holds the daemon with its calls: a
/// cast, a command, a `GetAll` of the player window. The next call starts the daemon again (REQ-ARC-002). A call that
/// the daemon sends to itself does not count: a LAN host can cause one with each mDNS announce (B3).
/// ponytail: a client that only listens to signals does not hold the daemon. An open player window shows "does not
/// answer" until a call starts the daemon again. Upgrade: count the clients with a match rule on our name
/// (`NameOwnerChanged` of each caller), or add a `Hold` method.
/// restartd: with `replaced` true (an update replaced the program file), the exit comes after `limit / 6` without a
/// session and a call, not after `limit`. The quiet time holds a `Cast` call that has no session yet. The next call
/// starts the new program. A `cargo build` also replaces the program file of a daemon that runs from `target/`.
pub async fn idle_exit<S>(
    mut calls: S,
    shared: Arc<Shared>,
    limit: std::time::Duration,
    replaced: impl Fn() -> bool,
) -> IdleEnd
where
    S: futures_util::Stream<Item = zbus::Result<zbus::Message>> + Unpin,
{
    use futures_util::{FutureExt, StreamExt};
    use tokio::time::Instant;
    // A running session is checked at this step, so the exit comes at most one step late.
    let mut step = tokio::time::interval(limit / 60);
    let mut since = Instant::now();
    // The Dolphin menu calls `ListDevices` over the bus after each device change. The bus gives a call its sender; a
    // peer connection has no names, and the daemon does not call itself there.
    let own: Vec<_> = shared
        .peers
        .all()
        .iter()
        .filter_map(|c| c.unique_name().cloned())
        .collect();
    let call = |m: zbus::Result<zbus::Message>| {
        m.is_ok_and(|m| {
            m.message_type() == zbus::message::Type::MethodCall
                && !m
                    .header()
                    .sender()
                    .is_some_and(|s| own.iter().any(|o| o.as_str() == s.as_str()))
        })
    };
    loop {
        tokio::select! {
            // A call that is ready wins over the tick.
            biased;
            Some(m) = calls.next() => {
                if call(m) {
                    since = Instant::now();
                }
            }
            _ = step.tick() => {
                if shared.casting() {
                    since = Instant::now();
                } else if since.elapsed() >= limit / 6 {
                    let end = if since.elapsed() >= limit {
                        IdleEnd::Limit
                    } else if replaced() {
                        IdleEnd::Replaced
                    } else {
                        continue;
                    };
                    // Last look at the calls that came in meanwhile. A call after this gets an error from the bus
                    // when the daemon is gone; the next call starts a new daemon.
                    let mut held = false;
                    while let Some(Some(m)) = calls.next().now_or_never() {
                        held |= call(m);
                    }
                    if !held {
                        return end;
                    }
                    since = Instant::now();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `emit_devices_changed` logs a closed client at debug: "The pipe is being closed" (232, seen on Windows) is
    /// `BrokenPipe` in std.
    #[cfg(windows)]
    #[test]
    fn closed_pipe_is_broken_pipe() {
        assert_eq!(
            std::io::Error::from_raw_os_error(232).kind(),
            std::io::ErrorKind::BrokenPipe
        );
    }

    /// Only `file:///X:/…` gives a path; each other form is refused.
    #[test]
    fn windows_uri_paths() {
        let win = |uri: &str| {
            let d = String::from_utf8(decode_uri_path(uri)?).ok()?;
            windows_drive_path(&d).map(str::to_owned)
        };
        assert_eq!(
            win("file:///C:/a%20b/c.mkv").as_deref(),
            Some("C:/a b/c.mkv")
        );
        assert_eq!(
            win("file://localhost/d:/x.mp4").as_deref(),
            Some("d:/x.mp4")
        );
        for bad in [
            "file:///etc/passwd",
            "file:///%5C%5Cserver%5Cshare%5Cx.mkv",
            "file:///C:foo.mkv",
            "file:///%5C%5C%3F%5CC:%5Cx.mkv",
            "file:////server/share/x.mkv",
            "file:///C:/a%5Cb.mkv",
            "file:///C:/a.mkv:stream",
            "file:///1:/x.mkv",
            "file:///C:",
            "file:///",
        ] {
            assert_eq!(win(bad), None, "{bad}");
        }
    }
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use zbus::object_server::Interface;

    type R = Result<(), Box<dyn std::error::Error>>;

    fn uri(p: &std::path::Path) -> String {
        format!("file://{}", uri_path(p))
    }

    /// The path part of a `file://` URI. Windows: `/C:/…` (`windows_drive_path`).
    fn uri_path(p: &std::path::Path) -> String {
        #[cfg(unix)]
        return p.display().to_string();
        #[cfg(windows)]
        return format!("/{}", p.display().to_string().replace('\\', "/"));
    }

    #[test]
    fn interface_names_match_the_contract() {
        assert_eq!(Daemon1::name().as_str(), sjurygg_dbus::DAEMON_INTERFACE);
        assert_eq!(Session1::name().as_str(), sjurygg_dbus::SESSION_INTERFACE);
    }

    #[test]
    fn b1_refuses_non_file_uris() {
        for u in [
            "http://172.20.0.1/a.mkv",
            "file:/etc/hostname",
            "file://otherhost/etc/hostname",
            "file://etc/hostname",
            "file:///etc/hostname?x",
            "file:///etc/hostname#x",
            "file:///etc/hostname%00.mkv",
            "file:///etc/hostname%zz",
            "file:///etc/hostname%2",
            "file:///etc/hostname%+f",
            "file:///etc/hostname%-0",
            "/etc/hostname",
            "",
        ] {
            assert!(
                matches!(check_uri(u), Err(Error::InvalidUri(ref x)) if x == u),
                "{u:?}"
            );
        }
    }

    #[test]
    fn b1_accepts_readable_file_and_folder_and_decodes() -> R {
        let dir = tempfile::tempdir()?;
        let f = dir.path().join("ep 01 ä.mkv");
        std::fs::write(&f, b"x")?;
        let real = std::fs::canonicalize(&f)?;
        let enc = format!(
            "file://localhost{}/ep%2001%20%C3%A4.mkv",
            uri_path(dir.path())
        );
        assert_eq!(check_uri(&enc)?, (real.clone(), false));
        assert_eq!(check_uri(&uri(&f))?, (real, false));
        assert_eq!(
            check_uri(&uri(dir.path()))?,
            (std::fs::canonicalize(dir.path())?, true)
        );
        // `%+f` is not two hex digits, even though the file "x\x0f" exists. Windows refuses that name.
        #[cfg(unix)]
        std::fs::write(dir.path().join("x\u{f}"), b"x")?;
        #[cfg(unix)]
        assert!(check_uri(&format!("file://{}/x%0f", dir.path().display())).is_ok());
        assert!(check_uri(&format!("file://{}/x%+f", dir.path().display())).is_err());
        Ok(())
    }

    // Unix links, modes or sysfs.
    #[cfg(unix)]
    #[test]
    fn b1_refuses_unreadable_missing_and_special_files() -> R {
        let dir = tempfile::tempdir()?;
        let f = dir.path().join("secret.mkv");
        std::fs::write(&f, b"x")?;
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o000))?;
        // As root, mode 000 does not stop a read. Then this case proves nothing, so skip it.
        if std::fs::File::open(&f).is_err() {
            assert!(check_uri(&uri(&f)).is_err(), "unreadable file");
        }
        assert!(check_uri(&uri(&dir.path().join("missing.mkv"))).is_err());
        assert!(check_uri("file:///dev/null").is_err(), "character device");
        let fifo = dir.path().join("fifo");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status()?;
        assert!(made.success());
        assert!(check_uri(&uri(&fifo)).is_err(), "FIFO");
        Ok(())
    }

    /// REQ-FMI-004, REQ-FMI-002, B1: a folder gives its readable media files in natural order. No FIFO, no
    /// subfolder, no non-media file, no link to an unreadable file. A link to a readable file out of the folder counts.
    // Unix links, modes or sysfs.
    #[cfg(unix)]
    #[test]
    fn ut_fmi_004_folder_expands_in_natural_order() -> R {
        let dir = tempfile::tempdir()?;
        let d = dir.path();
        for n in ["ep10.mkv", "ep2.mkv", "notes.txt", "sub/ep1.mkv"] {
            std::fs::create_dir_all(d.join(n).parent().ok_or("no parent")?)?;
            std::fs::write(d.join(n), b"x")?;
        }
        let made = std::process::Command::new("mkfifo")
            .arg(d.join("ep3.mkv"))
            .status()?;
        assert!(made.success());
        let outside = tempfile::tempdir()?;
        let secret = outside.path().join("shadow.mkv");
        std::fs::write(&secret, b"x")?;
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000))?;
        std::os::unix::fs::symlink(&secret, d.join("ep4.mkv"))?;
        // The name in the folder decides the media type and the title, not the name of the target (F5, F9).
        let film = outside.path().join("blob");
        std::fs::write(&film, b"x")?;
        std::os::unix::fs::symlink(&film, d.join("ep5.mp4"))?;

        let (got, skipped) = check_uris(&[uri(d)])?;
        let item = |p: &std::path::Path, t: &str| -> std::io::Result<QueueItem> {
            Ok(QueueItem {
                path: std::fs::canonicalize(p)?,
                web: None,
                title: t.into(),
            })
        };
        let mut want = vec![item(&d.join("ep2.mkv"), "ep2.mkv")?];
        // As root, mode 000 does not stop a read: then the link to it counts.
        if std::fs::File::open(&secret).is_ok() {
            want.push(item(&secret, "ep4.mkv")?);
        }
        want.extend([
            item(&film, "ep5.mp4")?,
            item(&d.join("ep10.mkv"), "ep10.mkv")?,
        ]);
        assert_eq!(got, want);
        assert_eq!(skipped, 1, "notes.txt; the subfolder is not a file");

        // A folder that comes twice counts once.
        assert_eq!(check_uris(&[uri(d), uri(d)])?.0, want);

        let empty = tempfile::tempdir()?;
        std::fs::write(empty.path().join("a.txt"), b"x")?;
        let r = check_uris(&[uri(empty.path())]);
        assert!(matches!(r, Err(Error::InvalidArgument(_))), "{r:?}");
        Ok(())
    }

    /// REQ-FMI-002: a file that is not media is left out of a selection and counted.
    #[test]
    fn ut_fmi_002_selection_skips_non_media_files() -> R {
        let dir = tempfile::tempdir()?;
        let (a, notes) = (dir.path().join("a.mkv"), dir.path().join("notes.txt"));
        std::fs::write(&a, b"x")?;
        std::fs::write(&notes, b"x")?;
        let (files, skipped) = check_uris(&[uri(&a), uri(&notes)])?;
        assert_eq!(
            files.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(),
            ["a.mkv"]
        );
        assert_eq!(skipped, 1);
        let r = check_uris(&[uri(&notes)]);
        assert!(matches!(r, Err(Error::InvalidArgument(_))), "{r:?}");
        Ok(())
    }

    /// The queue title (MPRIS `xesam:title`, the LOAD) has no line break and no bidi control.
    #[cfg(unix)]
    #[test]
    fn ut_fmi_002_title_is_cleaned() -> R {
        let dir = tempfile::tempdir()?;
        let f = dir.path().join("a<b>\n\u{202e}gpj.mp4");
        std::fs::write(&f, b"x")?;
        for u in [uri(&f), uri(dir.path())] {
            let (files, _) = check_uris(&[u])?;
            assert_eq!(
                files.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(),
                ["a<b>gpj.mp4"]
            );
        }
        Ok(())
    }

    /// The limit of 10 000 counts the files of a folder, not the URIs.
    #[test]
    fn folder_files_count_against_the_uri_limit() -> R {
        let dir = tempfile::tempdir()?;
        for n in 0..=MAX_URIS {
            std::fs::write(dir.path().join(format!("{n}.mp3")), b"")?;
        }
        let r = check_uris(&[uri(dir.path())]);
        assert!(matches!(r, Err(Error::InvalidArgument(_))), "{r:?}");
        Ok(())
    }

    // Unix links, modes or sysfs.
    #[cfg(unix)]
    #[test]
    fn b1_resolves_symbolic_links_first() -> R {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("real.mkv");
        std::fs::write(&target, b"x")?;
        let link = dir.path().join("link.mkv");
        std::os::unix::fs::symlink(&target, &link)?;
        assert_eq!(check_uri(&uri(&link))?.0, std::fs::canonicalize(&target)?);
        let to_dev = dir.path().join("null.mkv");
        std::os::unix::fs::symlink("/dev/null", &to_dev)?;
        assert!(check_uri(&uri(&to_dev)).is_err(), "link to a device");
        let dangling = dir.path().join("gone.mkv");
        std::os::unix::fs::symlink(dir.path().join("nothing"), &dangling)?;
        assert!(check_uri(&uri(&dangling)).is_err(), "dangling link");
        Ok(())
    }
}

/// Tests on a private bus (ARCHITECTURE.md §9). Each test starts its own `dbus-daemon`.
#[cfg(all(test, feature = "it"))]
pub(crate) mod it {
    use super::*;
    use sjurygg_dbus::{APP_ID, Daemon1Proxy, Session1Proxy, keys};
    use std::io::BufRead;
    use std::time::Duration;
    use tokio::time::timeout;
    use zbus::Variant;

    type R = Result<(), Box<dyn std::error::Error>>;
    const WAIT: Duration = Duration::from_secs(5);

    pub(crate) struct Bus {
        child: std::process::Child,
        pub(crate) address: String,
    }

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    pub(crate) fn private_bus() -> Result<Bus, Box<dyn std::error::Error>> {
        spawn_bus(&["--session"])
    }

    /// A private bus without service activation: a missing service stays missing, and no real portal starts on
    /// it. The folder holds the configuration and the socket.
    pub(crate) fn bare_bus() -> Result<(Bus, tempfile::TempDir), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let conf = dir.path().join("bus.conf");
        std::fs::write(
            &conf,
            format!(
                "<busconfig><type>session</type><listen>unix:dir={}</listen><auth>EXTERNAL</auth>\
                 <policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/>\
                 <allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>",
                dir.path().display()
            ),
        )?;
        Ok((
            spawn_bus(&[&format!("--config-file={}", conf.display())])?,
            dir,
        ))
    }

    pub(crate) fn spawn_bus(config: &[&str]) -> Result<Bus, Box<dyn std::error::Error>> {
        let mut child = std::process::Command::new("dbus-daemon")
            .args(config)
            .args(["--nofork", "--print-address"])
            .stdout(std::process::Stdio::piped())
            .spawn()?;
        let mut address = String::new();
        let out = child.stdout.take().ok_or("no stdout")?;
        std::io::BufReader::new(out).read_line(&mut address)?;
        Ok(Bus {
            child,
            address: address.trim().to_string(),
        })
    }

    /// sjurygg2go: `busctl tree` (systemd 262) printed "Unexpected signal <arg> direction value 'in'" while a
    /// session ran. busctl reads a `<node>` inside another `<node>` with a stale `direction`: below the top node it
    /// keeps the direction of the last `<arg>` that had one, and a signal `<arg>` without a direction gets it. zbus
    /// writes the full XML of each child node into its parent. This copies that rule and returns each signal
    /// argument that busctl reads as `in`.
    fn busctl_stale_in(xml: &str) -> Vec<String> {
        let (mut depth, mut in_signal, mut bad) = (0usize, None::<String>, Vec::new());
        let mut stale: Vec<Option<String>> = Vec::new();
        let dir = |l: &str| {
            l.split("direction=\"")
                .nth(1)
                .and_then(|r| r.split('"').next())
                .map(str::to_owned)
        };
        for l in xml.lines().map(str::trim) {
            if l.starts_with("<node") && !l.ends_with("/>") {
                depth += 1;
                stale.push(None);
            } else if l.starts_with("</node>") {
                depth = depth.saturating_sub(1);
                stale.pop();
            } else if let Some(r) = l.strip_prefix("<signal name=\"") {
                in_signal = r.split('"').next().map(str::to_owned);
            } else if l.starts_with("</signal>") {
                in_signal = None;
            } else if l.starts_with("<arg ") {
                let d = dir(l);
                let frame = stale.last_mut();
                match (&in_signal, frame) {
                    (Some(sig), Some(f)) => {
                        if d.is_some() {
                            f.clone_from(&d);
                        }
                        if d.or_else(|| f.clone()).as_deref() == Some("in") {
                            bad.push(format!("{sig} at depth {depth}: {l}"));
                        }
                    }
                    // busctl resets the direction after a method argument only in the top node.
                    (None, Some(f)) if depth > 1 && d.is_some() => *f = d,
                    _ => {}
                }
            }
        }
        bad
    }

    #[tokio::test]
    async fn introspection_has_no_signal_arg_direction_in() -> R {
        let (control, _rx) = mpsc::channel(1);
        let (_tx, status) = watch::channel(SessionStatus::default());
        let session = Session1 {
            device: "cast:1".into(),
            control,
            status,
            zone: FirewallZone::default(),
            firewall: None,
        };
        let (tx, _rx) = mpsc::channel(1);
        let f = start(tx).await?;
        let session_path = format!("{}/session/1", sjurygg_dbus::DAEMON_PATH);
        f._daemon
            .object_server()
            .at(session_path.as_str(), session)
            .await?;
        // The nodes that `busctl tree` reads. The XML of `/` also has the child nodes in it.
        let mut xml = String::new();
        for p in ["/", sjurygg_dbus::DAEMON_PATH, session_path.as_str()] {
            let x = zbus::fdo::IntrospectableProxy::builder(&f.client)
                .destination(APP_ID)
                .path(p)
                .build()
                .await?
                .introspect()
                .await?;
            xml.push_str(&x);
        }
        // The control: the XML has the signals.
        for s in ["Error", "Ended", "DevicesChanged"] {
            assert!(xml.contains(&format!("<signal name=\"{s}\"")), "{s}: {xml}");
        }
        let bad = busctl_stale_in(&xml);
        assert!(bad.is_empty(), "{bad:?}\n{xml}");
        // The control: the rule finds a stale `in` in a child node, and not in the top node.
        let child = concat!(
            "<node>\n<node name=\"c\">\n<interface name=\"I\">\n<method name=\"M\">\n",
            "<arg type=\"b\" direction=\"in\"/>\n</method>\n<signal name=\"S\">\n<arg type=\"s\"/>\n",
            "</signal>\n</interface>\n</node>\n</node>"
        );
        assert_eq!(busctl_stale_in(child).len(), 1, "the control");
        let top = child
            .replacen("<node name=\"c\">\n", "", 1)
            .replacen("</node>\n", "", 1);
        assert!(busctl_stale_in(&top).is_empty(), "{top}");
        Ok(())
    }

    struct Fixture {
        _bus: Bus,
        _dir: tempfile::TempDir,
        _daemon: Connection,
        shared: Arc<Shared>,
        client: Connection,
        settings_path: PathBuf,
    }

    async fn start(
        sessions: mpsc::Sender<ManagerCommand>,
    ) -> Result<Fixture, Box<dyn std::error::Error>> {
        let bus = private_bus()?;
        let dir = tempfile::tempdir()?;
        let settings_path = dir.path().join("sjurygg/settings.toml");
        let shared = Shared::new(Store::load(settings_path.clone()));
        let daemon = serve(
            zbus::connection::Builder::address(bus.address.as_str()),
            shared.clone(),
            sessions,
        )
        .await?;
        let client = zbus::connection::Builder::address(bus.address.as_str())
            .build()
            .await?;
        Ok(Fixture {
            _bus: bus,
            _dir: dir,
            _daemon: daemon,
            shared,
            client,
            settings_path,
        })
    }

    /// IT-ARC-003: the daemon exits `limit` after the last session ends, and a call holds it. The test limit is
    /// 600 ms; the daemon uses 10 min.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_arc_003_idle_exit() -> R {
        let (tx, _rx) = mpsc::channel(1);
        let f = start(tx).await?;
        let limit = Duration::from_millis(600);
        let calls = zbus::MessageStream::from(&f._daemon);
        let idle = tokio::spawn(idle_exit(calls, f.shared.clone(), limit, || false));
        let p = Daemon1Proxy::new(&f.client).await?;
        // A session runs: no exit.
        lock(&f.shared.live).insert("fcast:TV".into(), 1);
        tokio::time::sleep(limit * 2).await;
        assert!(!idle.is_finished(), "exit while a session runs");
        // The session ends. Calls hold the daemon.
        lock(&f.shared.live).clear();
        for _ in 0..6 {
            p.list_devices().await?;
            tokio::time::sleep(limit / 3).await;
        }
        assert!(!idle.is_finished(), "exit while a client calls");
        // No call: exit after the limit, not before.
        let last = std::time::Instant::now();
        p.list_devices().await?;
        assert_eq!(
            tokio::time::timeout(limit * 3, idle).await??,
            IdleEnd::Limit
        );
        let waited = last.elapsed();
        assert!(waited >= limit, "exit after {waited:?}");
        Ok(())
    }

    /// REQ-ARC-003: a call that the daemon sends to its own bus name (the Dolphin menu reads the list after each
    /// `DevicesChanged`) does not hold it, so mDNS announces cannot keep it up.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_arc_003_own_calls_do_not_hold_the_daemon() -> R {
        let (tx, _rx) = mpsc::channel(1);
        let f = start(tx).await?;
        let limit = Duration::from_millis(600);
        let calls = zbus::MessageStream::from(&f._daemon);
        let own = Daemon1Proxy::new(&f._daemon).await?;
        own.list_devices().await?;
        let idle = idle_exit(calls, f.shared.clone(), limit, || false);
        let call = async {
            loop {
                if let Err(e) = own.list_devices().await {
                    return e;
                }
                tokio::time::sleep(limit / 20).await;
            }
        };
        tokio::select! {
            end = timeout(WAIT, idle) => assert_eq!(end?, IdleEnd::Limit),
            e = call => return Err(e.into()),
        }
        Ok(())
    }

    /// restartd: after an update replaced the program file, the daemon exits at the next step without a session, not
    /// after the limit. A session holds it.
    #[tokio::test(flavor = "multi_thread")]
    async fn replaced_program_exits_when_idle() -> R {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (tx, _rx) = mpsc::channel(1);
        let f = start(tx).await?;
        // A step is limit / 60 = 100 ms; the quiet time on the replaced path is limit / 6 = 1 s.
        let limit = Duration::from_secs(6);
        let p = Daemon1Proxy::new(&f.client).await?;
        let replaced = Arc::new(AtomicBool::new(false));
        let r = replaced.clone();
        let calls = zbus::MessageStream::from(&f._daemon);
        lock(&f.shared.live).insert("fcast:TV".into(), 1);
        let idle = tokio::spawn(idle_exit(calls, f.shared.clone(), limit, move || {
            r.load(Ordering::Relaxed)
        }));
        replaced.store(true, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!idle.is_finished(), "exit while a session runs");
        // The session ends. Calls (as a Cast call before its session) hold the daemon.
        lock(&f.shared.live).clear();
        for _ in 0..4 {
            p.list_devices().await?;
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        assert!(!idle.is_finished(), "exit while a client calls");
        let last = std::time::Instant::now();
        p.list_devices().await?;
        assert_eq!(timeout(WAIT, idle).await??, IdleEnd::Replaced);
        let waited = last.elapsed();
        assert!(
            waited >= limit / 6 && waited < limit,
            "exit after {waited:?}"
        );
        Ok(())
    }

    /// restartd: the kernel shows " (deleted)" for a program file that was replaced; `deleted` sees it.
    #[cfg(target_os = "linux")]
    #[test]
    fn deleted_program_file_is_seen() -> R {
        let dir = tempfile::tempdir()?;
        let exe = dir.path().join("prog");
        std::fs::copy("/bin/sleep", &exe)?;
        // Another test thread can fork while `copy` holds the file open for write: the child inherits that fd until
        // its exec, and our exec gets ETXTBSY. Try again for that short time.
        let mut tries = 0;
        let mut child = loop {
            match std::process::Command::new(&exe).arg("30").spawn() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 50 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(20));
                }
                r => break r?,
            }
        };
        let link = format!("/proc/{}/exe", child.id());
        let before = deleted(&std::fs::read_link(&link)?);
        std::fs::copy("/bin/sleep", dir.path().join("new"))?;
        std::fs::rename(dir.path().join("new"), &exe)?;
        let after = deleted(&std::fs::read_link(&link)?);
        child.kill()?;
        child.wait()?;
        assert_eq!((before, after), (false, true));
        assert!(!exe_replaced(), "the test binary is not replaced");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_dsc_010_add_list_remove_device() -> R {
        let (tx, _rx) = mpsc::channel(1);
        let f = start(tx).await?;
        let p = Daemon1Proxy::new(&f.client).await?;
        let mut changed = p.receive_devices_changed().await?;
        let id = p.add_device("172.20.140.7:8009").await?;
        assert_eq!(id, "manual:172.20.140.7:8009");
        timeout(WAIT, futures_next(&mut changed)).await?;
        let rows = p.list_devices().await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].addresses, vec!["172.20.140.7".to_string()]);
        assert!(!rows[0].playing);
        assert!(
            std::fs::read_to_string(&f.settings_path)?.contains("172.20.140.7"),
            "REQ-SET-020"
        );
        assert!(matches!(
            p.add_device("tv lan").await,
            Err(sjurygg_dbus::Error::InvalidArgument(_))
        ));

        lock(&f.shared.registry).upsert(Device {
            id: "cast:abc".into(),
            name: "TV".into(),
            protocol: Some(sjurygg_dbus::Protocol::Cast),
            addresses: vec![],
            host: None,
            port: Some(8009),
            fingerprint: None,
            manual: false,
            instance: None,
        });
        assert!(matches!(
            p.remove_device("cast:abc").await,
            Err(sjurygg_dbus::Error::NotManual(_))
        ));
        assert!(matches!(
            p.remove_device("nope").await,
            Err(sjurygg_dbus::Error::UnknownDevice(_))
        ));
        p.remove_device(&id).await?;
        let ids: Vec<String> = p.list_devices().await?.into_iter().map(|r| r.id).collect();
        assert_eq!(ids, vec!["cast:abc".to_string()]);
        assert!(!std::fs::read_to_string(&f.settings_path)?.contains("172.20.140.7"));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_second_daemon_does_not_queue() -> R {
        let (tx, _rx) = mpsc::channel(1);
        let f = start(tx.clone()).await?;
        let builder = zbus::connection::Builder::address(f._bus.address.as_str());
        let second = timeout(WAIT, serve(builder, f.shared.clone(), tx)).await?;
        assert!(
            matches!(second, Err(zbus::Error::NameTaken)),
            "{:?}",
            second.map(|_| ())
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_dsc_011_pinned_fingerprint_needs_remove_first() -> R {
        let (tx, _rx) = mpsc::channel(1);
        let f = start(tx).await?;
        let p = Daemon1Proxy::new(&f.client).await?;
        let link = |fp: &str| {
            fcast_protocol::FCastNetworkConfig {
                name: "Desk".into(),
                addresses: vec!["172.20.0.7".into()],
                services: vec![fcast_protocol::FCastService {
                    port: 46899,
                    r#type: 0,
                }],
                txt: (!fp.is_empty()).then(|| HashMap::from([("fp".to_string(), fp.to_string())])),
            }
            .to_url()
        };
        let other = "q83vASNFZ4mrze8BI0VniavN7wEjRWeJq83vASNFZ4k=";
        let id = p.add_device(&link(crate::devices::tests::FP)?).await?;
        assert_eq!(
            p.add_device(&link(crate::devices::tests::FP)?).await?,
            id,
            "same pin"
        );
        // An unpinned twin of the pinned endpoint is refused. Cast on another port is not a twin.
        for twin in [
            "fcast://172.20.0.7",
            "172.20.0.7",
            "172.20.0.7:46899",
            "::ffff:172.20.0.7",
        ] {
            let r = p.add_device(twin).await;
            assert!(
                matches!(r, Err(sjurygg_dbus::Error::InvalidArgument(_))),
                "{twin}: {r:?}"
            );
        }
        let cast = p.add_device("cast://172.20.0.7").await?;
        p.remove_device(&cast).await?;
        let row = p.list_devices().await?.into_iter().find(|r| r.id == id);
        assert_eq!(
            row.map(|r| r.name).as_deref(),
            Some("Desk"),
            "the name of the link"
        );
        // A link without `fp` cannot remove the pin either.
        for replace in [
            link(other)?,
            link("")?,
            "fcast://172.20.0.7:46899".to_string(),
        ] {
            let r = p.add_device(&replace).await;
            assert!(
                matches!(r, Err(sjurygg_dbus::Error::InvalidArgument(_))),
                "{r:?}"
            );
        }
        let pinned = lock(&f.shared.registry)
            .get(&id)
            .and_then(|d| d.fingerprint.clone());
        assert_eq!(pinned.as_deref(), Some(crate::devices::tests::FP));
        p.remove_device(&id).await?;
        assert_eq!(p.add_device(&link(other)?).await?, id);
        p.remove_device(&id).await?;

        // A link without `fp` adds an unpinned FCast device.
        assert_eq!(p.add_device(&link("")?).await?, id);
        let d = lock(&f.shared.registry)
            .get(&id)
            .cloned()
            .ok_or("no device")?;
        assert_eq!(
            (d.fingerprint, d.protocol),
            (None, Some(sjurygg_dbus::Protocol::Fcast))
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_input_limits() -> R {
        let (tx, _rx) = mpsc::channel(1);
        let f = start(tx).await?;
        let p = Daemon1Proxy::new(&f.client).await?;
        for n in 0..MAX_MANUAL_DEVICES {
            p.add_device(&format!("172.20.1.{n}")).await?;
        }
        let r = p.add_device("172.20.2.1").await;
        assert!(
            matches!(r, Err(sjurygg_dbus::Error::InvalidArgument(_))),
            "{r:?}"
        );
        assert_eq!(
            p.add_device("172.20.1.0").await?,
            "manual:172.20.1.0",
            "an update is not a new device"
        );
        let uris = vec!["file:///nothing"; MAX_URIS + 1];
        let r = p.cast(&uris, "manual:172.20.1.0", "append").await;
        assert!(
            matches!(r, Err(sjurygg_dbus::Error::InvalidArgument(_))),
            "{r:?}"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_set_settings_range_checked() -> R {
        let (tx, _rx) = mpsc::channel(1);
        let f = start(tx).await?;
        let p = Daemon1Proxy::new(&f.client).await?;
        let r = p.set_setting(keys::PORT, &Variant::from(80u16)).await;
        assert!(
            matches!(r, Err(sjurygg_dbus::Error::InvalidArgument(_))),
            "{r:?}"
        );
        p.set_setting(keys::PORT, &Variant::from(48000u16)).await?;
        let s = p.get_settings().await?;
        assert_eq!(u16::try_from(&s[keys::PORT])?, 48000);
        Ok(())
    }

    /// REQ-MED-013: `SetDeviceLimit` over D-Bus. An unknown device and a value out of range are refused, the file
    /// keeps the limit, `GetDeviceLimits` gives it back, and a device that left can lose its limit.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_med_013_set_and_get_device_limits() -> R {
        let (tx, _rx) = mpsc::channel(1);
        let f = start(tx).await?;
        let p = Daemon1Proxy::new(&f.client).await?;
        let r = p.set_device_limit("cast:abc", 1080, 0).await;
        assert!(
            matches!(r, Err(sjurygg_dbus::Error::UnknownDevice(_))),
            "{r:?}"
        );
        let id = p.add_device("172.20.140.7").await?;
        let r = p.set_device_limit(&id, 50, 0).await;
        assert!(
            matches!(r, Err(sjurygg_dbus::Error::InvalidArgument(_))),
            "{r:?}"
        );
        p.set_device_limit(&id, 1080, 8_000_000).await?;
        assert_eq!(
            p.get_device_limits().await?,
            HashMap::from([(id.clone(), (1080, 8_000_000))])
        );
        assert!(std::fs::read_to_string(&f.settings_path)?.contains("max_height = 1080"));
        p.remove_device(&id).await?;
        // The device is gone; its limit can still go.
        p.set_device_limit(&id, 0, 0).await?;
        assert!(p.get_device_limits().await?.is_empty());
        Ok(())
    }

    /// A discovered device has no stored pin, so `RemoveDevice` refuses it, also with an
    /// `fp` in its announce. The settings file gets no fingerprint.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_dsc_011_discovered_device_is_not_removable() -> R {
        const FP: &str = crate::devices::tests::FP;
        let (tx, _rx) = mpsc::channel(1);
        let f = start(tx).await?;
        let p = Daemon1Proxy::new(&f.client).await?;
        for fp in [Some(FP), None] {
            lock(&f.shared.registry).upsert(Device {
                id: "fcast:TV".into(),
                name: "TV".into(),
                protocol: Some(sjurygg_dbus::Protocol::Fcast),
                addresses: vec![],
                host: None,
                port: Some(46899),
                fingerprint: fp.map(Into::into),
                manual: false,
                instance: None,
            });
            assert!(matches!(
                p.remove_device("fcast:TV").await,
                Err(sjurygg_dbus::Error::NotManual(_))
            ));
        }
        p.set_setting(keys::BURN_IN, &Variant::from(true)).await?;
        let text = std::fs::read_to_string(&f.settings_path)?;
        assert!(!text.contains(FP) && !text.contains("fcast:TV"), "{text}");
        Ok(())
    }

    pub(crate) async fn futures_next<S: futures_util::Stream + Unpin>(
        s: &mut S,
    ) -> Option<S::Item> {
        futures_util::StreamExt::next(s).await
    }

    /// REQ-DSC-011: only a session that connected with the link pin clears the "new key" mark of the device. A
    /// failed connect leaves it.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_dsc_011_connected_session_clears_the_key_mark() -> R {
        const FP: &str = crate::devices::tests::FP;
        const FP2: &str = "BAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAE=";
        let (tx, mut rx) = mpsc::channel(4);
        let f = start(tx).await?;
        let p = Daemon1Proxy::new(&f.client).await?;
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("a.mkv");
        std::fs::write(&file, b"x")?;
        let good = format!("file://{}", file.display());
        let link = fcast_protocol::FCastNetworkConfig {
            name: "TV".into(),
            addresses: vec!["172.20.0.7".into()],
            services: vec![fcast_protocol::FCastService {
                port: 46899,
                r#type: 0,
            }],
            txt: Some(HashMap::from([("fp".to_string(), FP.to_string())])),
        }
        .to_url()?;
        let id = p.add_device(&link).await?;
        let announce = || {
            lock(&f.shared.registry).upsert(Device {
                id: "fcast:TV".into(),
                name: "TV".into(),
                protocol: Some(sjurygg_dbus::Protocol::Fcast),
                addresses: vec![std::net::IpAddr::from([172, 20, 0, 7])],
                host: None,
                port: Some(46899),
                fingerprint: Some(FP2.into()),
                manual: false,
                instance: None,
            });
        };
        let marked = || lock(&f.shared.registry).key_changed(&id);
        // One session: it is at `first`, then goes to `state`.
        let run = async |rx: &mut mpsc::Receiver<ManagerCommand>, first: &str, state: &str| -> R {
            let (status_tx, status_rx) = watch::channel(SessionStatus {
                state: first.into(),
                end: String::new(),
                ..SessionStatus::default()
            });
            let (control_tx, _control_rx) = mpsc::channel(4);
            let call = tokio::spawn({
                let p = p.clone();
                let good = good.clone();
                let id = id.clone();
                async move { p.cast(&[&good], &id, "append").await }
            });
            let Some(ManagerCommand::Cast { reply, .. }) = timeout(WAIT, rx.recv()).await? else {
                return Err("no command".into());
            };
            let _ = reply.send(Ok(SessionHandle {
                id: 7,
                skipped: 0,
                control: control_tx,
                status: status_rx,
                errors: None,
                zone: FirewallZone::default(),
                state: None,
            }));
            call.await??;
            if state != first {
                status_tx.send_modify(|s| s.state = state.into());
            }
            drop(status_tx);
            // watch_session reads the last value before it sees the closed channel, then removes the session.
            for _ in 0..100 {
                if !lock(&f.shared.live).contains_key(&id) {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err("the session did not end".into())
        };

        announce();
        assert!(marked(), "the announce has another key");
        run(&mut rx, "connecting", "failed").await?;
        assert!(marked(), "a failed connect proves nothing");
        run(&mut rx, "connecting", "loading").await?;
        assert!(!marked(), "the session connected with the pin");
        // A session that is connected at its first value, and does not change after it.
        announce();
        run(&mut rx, "playing", "playing").await?;
        assert!(!marked(), "connected at the first value");
        Ok(())
    }

    /// IT-NET-010: `Session1.OpenFirewallPort` opens the zone that the session stored, and with no stored zone it
    /// opens nothing. The caller gives no value.
    #[tokio::test]
    async fn it_net_010_session_opens_its_zone() -> R {
        let bus = crate::system::it::session_conf_bus()?;
        let dir = tempfile::tempdir()?;
        let state = Arc::<Mutex<crate::system::it::State>>::default();
        let _fake = crate::system::it::fake(&bus.address, state.clone()).await?;
        let fw = Arc::new(crate::system::Firewall::new(
            crate::bus::Bus::Address(bus.address.clone()),
            &dir.path().join("no-flatpak-info"),
            47800,
        ));
        let zones = [(1, None), (2, Some("home"))];
        let (_status_tx, status) = watch::channel(SessionStatus::default());
        let (control, _control_rx) = mpsc::channel(1);
        // `serve_at`, not `object_server().at()`: an object server that starts after the connection can miss a call
        // to the unique name, and the caller then gets no reply.
        let mut daemon = zbus::connection::Builder::address(bus.address.as_str());
        for (id, zone) in zones {
            let object = Session1 {
                device: "cast:1".into(),
                control: control.clone(),
                status: status.clone(),
                zone: Arc::new(Mutex::new(zone.map(str::to_owned))),
                firewall: Some(fw.clone()),
            };
            daemon = daemon.serve_at(session_path(id), object);
        }
        let daemon = daemon.build().await?;
        let client = zbus::connection::Builder::address(bus.address.as_str())
            .method_timeout(WAIT)
            .build()
            .await?;
        for (id, zone) in zones {
            let opened = Session1Proxy::builder(&client)
                .destination(daemon.unique_name().ok_or("no name")?.to_owned())
                .path(session_path(id))
                .build()
                .await?
                .open_firewall_port()
                .await?;
            assert_eq!(opened, zone.is_some(), "{zone:?}");
        }
        let runtime = lock(&state).runtime.clone();
        assert_eq!(
            runtime,
            [("home".to_owned(), "47800".to_owned(), "tcp".to_owned())]
        );
        Ok(())
    }

    /// FLAKY2: a status change after the object is served, but before the watcher task runs, reaches the clients.
    /// The watcher compares with the status that the clients could read first, not with the status at its start.
    #[tokio::test(flavor = "multi_thread")]
    async fn late_watcher_sends_the_change_before_its_start() -> R {
        let (tx, _rx) = mpsc::channel(1);
        let f = start(tx).await?;
        let id = 130;
        let path = session_path(id);
        let (status_tx, mut status_rx) = watch::channel(SessionStatus {
            state: "playing".into(),
            end: String::new(),
            ..SessionStatus::default()
        });
        let first = status_rx.borrow_and_update().clone();
        let (control, _control_rx) = mpsc::channel(1);
        let object = Session1 {
            device: "cast:1".into(),
            control,
            status: status_rx.clone(),
            zone: FirewallZone::default(),
            firewall: None,
        };
        f._daemon.object_server().at(path.as_str(), object).await?;
        let proxy = Session1Proxy::builder(&f.client)
            .destination(APP_ID)
            .path(path.clone())
            .build()
            .await?;
        let mut state = proxy.receive_state_changed().await;
        let v = timeout(WAIT, futures_next(&mut state))
            .await?
            .ok_or("no value")?;
        assert_eq!(v.get().await?, "playing");
        status_tx.send_modify(|st| st.state = "paused".into());
        tokio::spawn(watch_session(
            f.shared.clone(),
            "cast:1".into(),
            None,
            id,
            status_rx,
            first,
            None,
        ));
        let v = timeout(WAIT, futures_next(&mut state))
            .await?
            .ok_or("no change")?;
        assert_eq!(v.get().await?, "paused");
        drop(status_tx);
        Ok(())
    }

    /// REQ-CLI-001 (`cast --wait`): an error that the session sends just before it ends reaches the bus, before the
    /// state change and before the session object goes away. Each round has both ready at once, so a random order
    /// fails in 20 rounds.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_cli_001_last_error_comes_before_the_end() -> R {
        let (tx, _rx) = mpsc::channel(1);
        let f = start(tx).await?;
        for id in 100..120 {
            let path = session_path(id);
            let (status_tx, mut status_rx) = watch::channel(SessionStatus {
                state: "playing".into(),
                end: String::new(),
                ..SessionStatus::default()
            });
            // As the cast call: the first status, read before the object is served.
            let first = status_rx.borrow_and_update().clone();
            let (control, _control_rx) = mpsc::channel(1);
            let object = Session1 {
                device: "cast:1".into(),
                control,
                status: status_rx.clone(),
                zone: FirewallZone::default(),
                firewall: None,
            };
            f._daemon.object_server().at(path.as_str(), object).await?;
            let rule = zbus::MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .path(path.as_str())
                .build()?;
            let mut signals = zbus::MessageStream::for_match_rule(rule, &f.client, None).await?;
            let (err_tx, err_rx) = mpsc::channel(4);
            let watcher = tokio::spawn(watch_session(
                f.shared.clone(),
                "cast:1".into(),
                None,
                id,
                status_rx,
                first,
                Some(err_rx),
            ));
            tokio::time::sleep(Duration::from_millis(50)).await;
            // No await between: the watcher sees the error, the state and the end at once.
            err_tx.try_send(("ItemFailed".into(), vec!["a.mkv".into()]))?;
            status_tx.send_modify(|st| st.state = "stopped".into());
            drop((err_tx, status_tx));
            timeout(WAIT, watcher).await??;
            let first = timeout(WAIT, futures_next(&mut signals))
                .await?
                .ok_or("no signal")??;
            assert_eq!(
                first.header().member().map(|m| m.to_string()).as_deref(),
                Some("Error"),
                "round {id}"
            );
        }
        Ok(())
    }

    /// One peer connection for a client (the Windows transport), over `UnixStream::pair`.
    async fn peer(
        shared: &Arc<Shared>,
        sessions: &mpsc::Sender<ManagerCommand>,
        calls: &mpsc::UnboundedSender<zbus::Message>,
    ) -> Result<Connection, Box<dyn std::error::Error>> {
        let (daemon_end, client_end) = tokio::net::UnixStream::pair()?;
        let n = shared.peers.all().len();
        tokio::spawn(serve_peer(
            daemon_end,
            shared.clone(),
            sessions.clone(),
            calls.clone(),
        ));
        let client = sjurygg_dbus::peer::client(client_end).await?;
        timeout(WAIT, async {
            while shared.peers.all().len() == n {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        Ok(client)
    }

    /// Per-peer objects (ARCHITECTURE.md §4, Windows): a session that one client starts is on all connections, also
    /// on a connection that comes later. Its signals reach each client. When the client that cast closes, the session
    /// goes on: its changes and its end reach the other clients. A closed connection leaves the list. The method
    /// calls of all clients reach `idle_exit`.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_peers_share_the_sessions() -> R {
        let dir = tempfile::tempdir()?;
        let shared = Shared::new(Store::load(dir.path().join("settings.toml")));
        let (tx, mut rx) = mpsc::channel(4);
        let (calls_tx, mut calls) = mpsc::unbounded_channel();
        let a = peer(&shared, &tx, &calls_tx).await?;
        let b = peer(&shared, &tx, &calls_tx).await?;
        let pa = Daemon1Proxy::new(&a).await?;
        let id = pa.add_device("172.20.140.7").await?;
        assert!(
            timeout(WAIT, calls.recv()).await?.is_some(),
            "no call for idle_exit"
        );
        let file = dir.path().join("a.mkv");
        std::fs::write(&file, b"x")?;
        let good = format!("file://{}", file.display());

        let (status_tx, status_rx) = watch::channel(SessionStatus {
            state: "playing".into(),
            end: String::new(),
            ..SessionStatus::default()
        });
        let (control_tx, _control_rx) = mpsc::channel(4);
        let call = tokio::spawn({
            let (pa, id) = (pa.clone(), id.clone());
            async move { pa.cast(&[&good], &id, "append").await }
        });
        let Some(ManagerCommand::Cast { reply, .. }) = timeout(WAIT, rx.recv()).await? else {
            return Err("no command".into());
        };
        let _ = reply.send(Ok(SessionHandle {
            id: 3,
            skipped: 0,
            control: control_tx,
            status: status_rx,
            errors: None,
            zone: FirewallZone::default(),
            state: None,
        }));
        let path = call.await??;

        // B did not cast, but has the session and its changes.
        let sb = Session1Proxy::builder(&b)
            .path(path.clone())
            .build()
            .await?;
        assert_eq!(sb.device().await?, id);
        let mut state = sb.receive_state_changed().await;
        let _ = timeout(WAIT, futures_next(&mut state)).await?;
        status_tx.send_modify(|st| st.state = "paused".into());
        let v = timeout(WAIT, futures_next(&mut state))
            .await?
            .ok_or("no change on B")?;
        assert_eq!(v.get().await?, "paused");

        // The client that cast closes while the session is live.
        drop(pa);
        a.close().await?;
        timeout(WAIT, async {
            while shared.peers.all().len() != 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        status_tx.send_modify(|st| st.state = "playing".into());
        let v = timeout(WAIT, futures_next(&mut state))
            .await?
            .ok_or("no change on B after A closed")?;
        assert_eq!(v.get().await?, "playing");

        // A client that comes later gets the live session.
        let c = peer(&shared, &tx, &calls_tx).await?;
        let sc = Session1Proxy::builder(&c)
            .path(path.clone())
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?;
        assert_eq!(sc.state().await?, "playing");

        // The end removes the session on each connection.
        let om = zbus::fdo::ObjectManagerProxy::builder(&c)
            .destination(APP_ID)
            .path(DAEMON_PATH)
            .build()
            .await?;
        let mut removed = om.receive_interfaces_removed().await?;
        drop(status_tx);
        let r = timeout(WAIT, futures_next(&mut removed))
            .await?
            .ok_or("no InterfacesRemoved on C")?;
        assert_eq!(r.args()?.object_path.as_str(), path.as_str());
        assert!(lock(&shared.peers.sessions).is_empty());
        for conn in [&b] {
            let objects = zbus::fdo::ObjectManagerProxy::builder(conn)
                .destination(APP_ID)
                .path(DAEMON_PATH)
                .build()
                .await?
                .get_managed_objects()
                .await?;
            // zbus keeps the empty parent node `…/session`.
            assert!(objects.values().all(|i| i.is_empty()), "{objects:?}");
        }

        // A closed connection leaves the list.
        drop((sb, state, v));
        b.close().await?;
        timeout(WAIT, async {
            while shared.peers.all().len() != 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        Ok(())
    }

    /// IT-WEB-001 (D-Bus part): `CastUrl` checks the call, and the session gets one web item with the headers. The
    /// errors never hold the URL or a header value. IT-WEB-002 (D-Bus part): `Ended` gives the reason and the last
    /// position before the object goes away.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_web_001_cast_url() -> R {
        use std::collections::HashMap;
        let (tx, mut rx) = mpsc::channel(4);
        let f = start(tx).await?;
        let p = Daemon1Proxy::new(&f.client).await?;
        let id = p.add_device("172.20.140.7").await?;
        let url = "https://cdn.example.com/v.mp4?sig=secret-sig";
        let cookie = HashMap::from([("Cookie", "id=secret-cookie")]);
        let opts = || {
            HashMap::from([
                ("title", Variant::from("Ep 1")),
                ("page_url", Variant::from("https://www.example.com/watch")),
                ("start", Variant::from(30.0)),
            ])
        };
        let refused = |r: Result<OwnedObjectPath, sjurygg_dbus::Error>| {
            let text = format!("{r:?}");
            assert!(!text.contains("secret"), "{text}");
            r.err()
        };
        for bad in [
            "file:///etc/passwd",
            "ftp://a.example/v.mp4",
            "http://a.example:22/v.mp4",
        ] {
            let r = p
                .cast_url(bad, "file", cookie.clone(), opts(), &id, "append")
                .await;
            assert!(
                matches!(refused(r), Some(sjurygg_dbus::Error::UrlRefused(_))),
                "{bad}"
            );
        }
        let r = p
            .cast_url(url, "dash", cookie.clone(), opts(), &id, "append")
            .await;
        assert!(matches!(
            refused(r),
            Some(sjurygg_dbus::Error::UrlRefused(_))
        ));
        let r = p
            .cast_url(
                url,
                "file",
                HashMap::from([("Authorization", "secret")]),
                opts(),
                &id,
                "append",
            )
            .await;
        assert!(matches!(
            refused(r),
            Some(sjurygg_dbus::Error::InvalidArgument(_))
        ));
        let mut live = opts();
        live.insert("live", Variant::from(true));
        let r = p
            .cast_url(url, "file", cookie.clone(), live, &id, "append")
            .await;
        assert!(matches!(
            refused(r),
            Some(sjurygg_dbus::Error::InvalidArgument(_))
        ));
        let r = p
            .cast_url(url, "file", cookie.clone(), opts(), "nope", "append")
            .await;
        assert!(matches!(
            refused(r),
            Some(sjurygg_dbus::Error::UnknownDevice(_))
        ));
        let r = p
            .cast_url(url, "file", cookie.clone(), opts(), &id, "later")
            .await;
        assert!(matches!(
            refused(r),
            Some(sjurygg_dbus::Error::InvalidArgument(_))
        ));
        assert!(
            rx.try_recv().is_err(),
            "a refused call reached the sessions"
        );

        let (status_tx, status_rx) = watch::channel(SessionStatus {
            state: "loading".into(),
            ..SessionStatus::default()
        });
        let (control_tx, _control_rx) = mpsc::channel(4);
        let call = tokio::spawn({
            let (p, id, cookie) = (p.clone(), id.clone(), cookie.clone());
            async move { p.cast_url(url, "hls", cookie, opts(), &id, "ask").await }
        });
        let Some(ManagerCommand::Cast {
            files, mode, reply, ..
        }) = timeout(WAIT, rx.recv()).await?
        else {
            return Err("no command".into());
        };
        assert_eq!(mode, QueueMode::Append);
        let [item] = files.as_slice() else {
            return Err(format!("{} items", files.len()).into());
        };
        assert!(!format!("{files:?}").contains("secret"), "{files:?}");
        let web = item.web.as_deref().ok_or("no web item")?;
        assert_eq!(item.title, "Ep 1");
        assert_eq!(item.path, PathBuf::new());
        assert_eq!(web.url.uri.to_string(), url);
        assert_eq!(web.kind, crate::weburl::Kind::Hls);
        assert_eq!(web.start, Some(30.0));
        assert_eq!(
            web.page.as_ref().map(|u| u.host.as_str()),
            Some("www.example.com")
        );
        assert_eq!(web.headers.0.len(), 1);
        assert_eq!(web.headers.0[0].1, "id=secret-cookie");
        let _ = reply.send(Ok(SessionHandle {
            id: 8,
            skipped: 0,
            control: control_tx,
            status: status_rx,
            errors: None,
            zone: FirewallZone::default(),
            state: None,
        }));
        let path = call.await??;
        let s = Session1Proxy::builder(&f.client).path(path).build().await?;
        let mut ended = s.receive_ended().await?;
        status_tx.send_modify(|st| {
            st.state = "stopped".into();
            st.position = 42.5;
            st.end = "finished".into();
        });
        drop(status_tx);
        let e = timeout(WAIT, futures_next(&mut ended))
            .await?
            .ok_or("no Ended signal")?;
        let args = e.args()?;
        assert_eq!((*args.reason(), *args.last_position()), ("finished", 42.5));
        // REQ-WEB-030: the cookie is in no file of the settings folder. The control: the device of the test is in the
        // settings file, so the folder has a file.
        assert!(std::fs::read_to_string(&f.settings_path)?.contains("172.20.140.7"));
        let dir = f
            .settings_path
            .parent()
            .and_then(|p| p.parent())
            .ok_or("no folder")?;
        assert!(crate::sessions::it::no_file_has(dir, "secret-cookie")? >= 1);
        Ok(())
    }

    /// IT-WEB-060 (for sjurygg2go): `CastUrl` with mode `ask` on a device that plays, with the setting `ask`, gives
    /// the error `AskUser`; no command reaches the sessions, and the daemon starts no dialog. With the setting
    /// `replace`, the same call replaces the queue. `append` and `replace` never ask.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_web_060_cast_url_ask_on_a_busy_device() -> R {
        use std::collections::HashMap;
        let (tx, mut rx) = mpsc::channel(4);
        let f = start(tx).await?;
        let p = Daemon1Proxy::new(&f.client).await?;
        let id = p.add_device("172.20.140.7").await?;
        let url = "https://cdn.example.com/v.mp4";
        let call = |mode: &'static str| {
            let (p, id) = (p.clone(), id.clone());
            tokio::spawn(async move {
                p.cast_url(url, "file", HashMap::new(), HashMap::new(), &id, mode)
                    .await
            })
        };
        // The first cast: the device does not play, so `ask` appends.
        let first = call("ask");
        let Some(ManagerCommand::Cast { mode, reply, .. }) = timeout(WAIT, rx.recv()).await? else {
            return Err("no command".into());
        };
        assert_eq!(mode, QueueMode::Append);
        let (_status_tx, status_rx) = watch::channel(SessionStatus {
            state: "playing".into(),
            ..SessionStatus::default()
        });
        let (c1, _c1) = mpsc::channel(4);
        let _ = reply.send(Ok(SessionHandle {
            id: 9,
            skipped: 0,
            control: c1,
            status: status_rx,
            errors: None,
            zone: FirewallZone::default(),
            state: None,
        }));
        first.await??;
        assert!(p.list_devices().await?[0].playing);
        // The device plays and the setting is `ask` (the default).
        assert!(matches!(
            call("ask").await?,
            Err(sjurygg_dbus::Error::AskUser)
        ));
        assert!(rx.try_recv().is_err(), "AskUser reached the sessions");
        for (mode, want) in [
            ("append", QueueMode::Append),
            ("replace", QueueMode::Replace),
        ] {
            let c = call(mode);
            let Some(ManagerCommand::Cast { mode: got, .. }) = timeout(WAIT, rx.recv()).await?
            else {
                return Err("no command".into());
            };
            assert_eq!(got, want, "{mode}");
            c.abort();
        }
        p.set_setting(keys::ALREADY_PLAYING, &Variant::from("replace"))
            .await?;
        let c = call("ask");
        let Some(ManagerCommand::Cast { mode, .. }) = timeout(WAIT, rx.recv()).await? else {
            return Err("no command".into());
        };
        assert_eq!(mode, QueueMode::Replace);
        c.abort();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_cst_021_cast_session_and_ask() -> R {
        let (tx, mut rx) = mpsc::channel(4);
        let f = start(tx).await?;
        let p = Daemon1Proxy::new(&f.client).await?;
        let id = p.add_device("172.20.140.7").await?;
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("a.mkv");
        std::fs::write(&file, b"x")?;
        let good = format!("file://{}", file.display());

        let r = p.cast(&["http://x/a.mkv"], &id, "ask").await;
        assert!(
            matches!(r, Err(sjurygg_dbus::Error::InvalidUri(ref u)) if u == "http://x/a.mkv"),
            "{r:?}"
        );
        let r = p.cast(&[&good], "nope", "ask").await;
        assert!(
            matches!(r, Err(sjurygg_dbus::Error::UnknownDevice(_))),
            "{r:?}"
        );
        let r = p.cast(&[&good], &id, "later").await;
        assert!(
            matches!(r, Err(sjurygg_dbus::Error::InvalidArgument(_))),
            "{r:?}"
        );

        // A fake sessions module: one session, number 7.
        let (status_tx, status_rx) = watch::channel(SessionStatus {
            state: "playing".into(),
            end: String::new(),
            ..SessionStatus::default()
        });
        let (control_tx, mut control_rx) = mpsc::channel(4);
        let (err_tx, err_rx) = mpsc::channel(4);
        let call = tokio::spawn({
            let p = p.clone();
            let good = good.clone();
            let id = id.clone();
            async move { p.cast(&[&good], &id, "ask").await }
        });
        let Some(ManagerCommand::Cast {
            device,
            files,
            mode,
            reply,
            ..
        }) = timeout(WAIT, rx.recv()).await?
        else {
            return Err("no command".into());
        };
        assert_eq!(device.id, id);
        assert_eq!(
            files,
            vec![QueueItem {
                path: std::fs::canonicalize(&file)?,
                web: None,
                title: "a.mkv".into()
            }]
        );
        assert_eq!(mode, QueueMode::Append);
        let _ = reply.send(Ok(SessionHandle {
            id: 7,
            skipped: 0,
            control: control_tx,
            status: status_rx,
            errors: Some(err_rx),
            zone: FirewallZone::default(),
            state: None,
        }));
        let path = call.await??;
        assert_eq!(path.as_str(), session_path(7));
        assert!(p.list_devices().await?[0].playing);

        let s = Session1Proxy::builder(&f.client)
            .path(path.clone())
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?;
        assert_eq!(s.device().await?, id);
        assert_eq!(s.state().await?, "playing");
        s.pause().await?;
        s.seek(12.5).await?;
        assert!(matches!(
            control_rx.recv().await,
            Some(SessionCommand::Pause)
        ));
        assert!(matches!(
            control_rx.recv().await,
            Some(SessionCommand::Seek(12.5))
        ));
        assert!(s.set_volume(1.5).await.is_err());
        assert!(s.seek(-1.0).await.is_err());
        assert!(s.set_text_track("9").await.is_err(), "unknown track");

        let mut errors = s.receive_error().await?;
        err_tx
            .send(("LoadFailed".into(), vec!["a.mkv".into()]))
            .await?;
        let e = timeout(WAIT, futures_next(&mut errors))
            .await?
            .ok_or("no Error signal")?;
        let args = e.args()?;
        assert_eq!((args.code, args.args), ("LoadFailed", vec!["a.mkv"]));

        // Change streams need the property cache, which `s` turns off.
        let cached = Session1Proxy::builder(&f.client)
            .path(path.clone())
            .build()
            .await?;
        let mut state = cached.receive_state_changed().await;
        let _ = timeout(WAIT, futures_next(&mut state)).await?; // the first value
        status_tx.send_modify(|st| st.state = "paused".into());
        let v = timeout(WAIT, futures_next(&mut state))
            .await?
            .ok_or("no change")?;
        assert_eq!(v.get().await?, "paused");

        // REQ-CST-021: the device plays, the setting is Ask.
        assert!(matches!(
            p.cast(&[&good], &id, "ask").await,
            Err(sjurygg_dbus::Error::AskUser)
        ));
        // REQ-SET-002: the setting skips the question.
        p.set_setting(keys::ALREADY_PLAYING, &Variant::from("replace"))
            .await?;
        let call = tokio::spawn({
            let p = p.clone();
            let id = id.clone();
            async move { p.cast(&[&good], &id, "ask").await }
        });
        let Some(ManagerCommand::Cast { mode, reply, .. }) = timeout(WAIT, rx.recv()).await? else {
            return Err("no command".into());
        };
        assert_eq!(mode, QueueMode::Replace);
        let (c2, _) = mpsc::channel(1);
        let _ = reply.send(Ok(SessionHandle {
            id: 7,
            skipped: 0,
            control: c2,
            status: status_tx.subscribe(),
            errors: None,
            zone: FirewallZone::default(),
            state: None,
        }));
        assert_eq!(call.await??.as_str(), session_path(7));

        // The session ends: the object goes away and the device does not play.
        let mut changed = p.receive_devices_changed().await?;
        drop(status_tx);
        timeout(WAIT, futures_next(&mut changed)).await?;
        assert!(!p.list_devices().await?[0].playing);
        assert!(s.state().await.is_err(), "object removed");

        // A dropped sessions module gives Unavailable, not a hang.
        drop(rx);
        let r = timeout(
            WAIT,
            p.cast(&[&format!("file://{}", file.display())], &id, "append"),
        )
        .await?;
        assert!(
            matches!(r, Err(sjurygg_dbus::Error::Unavailable(_))),
            "{r:?}"
        );
        Ok(())
    }
}
