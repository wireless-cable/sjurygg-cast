//! Backend trait and its castv2 and fcast implementations (ARCHITECTURE.md §3.3, §3.5).

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use castv2::{CastError, IdleReason, PlayerState};
use fcast_sender_sdk::context::CastContext;
use fcast_sender_sdk::device::{
    CastingDevice, DeviceConnectionState, DeviceEventHandler, DeviceFeature, DeviceInfo,
    LoadRequest, MediaTrack, MediaTrackType, Metadata, PlaybackState, QueueState, ReceiverError,
    Source, SubtitleContent, SubtitleSource, TrackList,
};
use sjurygg_core::device::sanitize_device_text;
use sjurygg_core::settings::Protocol;
use std::time::Duration;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::Instant;

/// The daemon's one FCast SDK context (REQ-ARC-004). It is never dropped: a tokio runtime that is dropped inside
/// another runtime panics.
static FCAST: OnceLock<Result<CastContext, String>> = OnceLock::new();

/// The one context, made at the first call. Discovery and every FCast connect use it.
///
/// Made on a thread with no tokio runtime: then the SDK starts its own runtime of one thread.
/// Inside a runtime the SDK would take that runtime's handle, and its tasks would die with that runtime (each test
/// has its own).
pub fn fcast_context() -> Result<&'static CastContext, String> {
    FCAST
        .get_or_init(|| {
            std::thread::spawn(CastContext::new)
                .join()
                .map_err(|_| "FCast SDK: the start panicked".to_owned())?
                .map_err(|e| format!("FCast SDK: {e:?}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// The device a session casts to. `txt` holds the mDNS TXT values; FCast v4 needs `fp` (§3.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub name: String,
    pub protocol: Protocol,
    pub addr: SocketAddr,
    pub txt: HashMap<String, String>,
}

/// One item for `load`. There is never a volume in it (REQ-CST-007).
#[derive(Debug, Clone, PartialEq)]
pub struct PlayItem {
    pub url: String,
    pub mime: String,
    pub title: Option<String>,
    /// Start position in seconds.
    pub start: f64,
    /// The selected text track, shown from the start (REQ-MED-021).
    pub text_track: Option<TextTrack>,
}

/// A WebVTT text track that the device fetches over HTTP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextTrack {
    pub id: u32,
    pub url: String,
    /// Cleaned (B3).
    pub label: String,
    /// BCP 47. `None` is "und" on Cast.
    pub language: Option<String>,
}

#[derive(Debug)]
pub enum BackendEvent {
    Status {
        state: PlayerState,
        position: f64,
        duration: Option<f64>,
    },
    /// The item stopped with a reason.
    Ended(IdleReason),
    /// A device error with no waiting request, with its reason.
    Error(String),
    /// FCast: the receiver could not go on with the item, with its reason. The session ends the item as on a Cast
    /// IDLE ERROR. No `Ended` of the same item follows.
    Failed(String),
    /// The connection is lost. No events follow.
    Lost,
    /// The app closed on the TV, or another sender took over.
    SessionEnded,
}

// ponytail: the trait lists only what the two backends need in release 1. The futures are `Send` so that a
// session task can be spawned for any backend.
pub trait Backend: Sized + Send + 'static {
    /// Connects and gets the receiver ready to load. `cfg` gives the time limits.
    fn connect(
        target: &Target,
        cfg: &castv2::Config,
    ) -> impl Future<Output = Result<Self, CastError>> + Send;
    fn load(&mut self, item: &PlayItem) -> impl Future<Output = Result<(), CastError>> + Send;
    /// REQ-WEB-050: starts the YouTube app of the device and returns its screen ID. Only Google Cast has it.
    fn youtube_screen(&mut self) -> impl Future<Output = Result<String, CastError>> + Send;
    fn pause(&mut self) -> impl Future<Output = Result<(), CastError>> + Send;
    fn resume(&mut self) -> impl Future<Output = Result<(), CastError>> + Send;
    fn seek(&mut self, seconds: f64) -> impl Future<Output = Result<(), CastError>> + Send;
    fn stop(&mut self) -> impl Future<Output = Result<(), CastError>> + Send;
    /// Only on a user action (REQ-CST-007).
    fn set_volume(&mut self, level: f64) -> impl Future<Output = Result<(), CastError>> + Send;
    fn set_text_track(
        &mut self,
        track: Option<u32>,
    ) -> impl Future<Output = Result<(), CastError>> + Send;
    /// The next event. `None`: the connection task ended. Cancel safe: it is a `select!` branch of the session.
    fn next_event(&mut self) -> impl Future<Output = Option<BackendEvent>> + Send;
    /// Ends the connection. No `Lost` event follows.
    fn close(&mut self) -> impl Future<Output = ()> + Send;
}

/// The interval of the counted Cast position.
const TICK: Duration = Duration::from_secs(1);

/// The wait from `elapsed` (since the last status) to the next whole `TICK`.
fn next_tick(elapsed: Duration) -> Duration {
    let t = TICK.as_nanos();
    Duration::from_nanos(u64::try_from(t - elapsed.as_nanos() % t).unwrap_or(0))
}

/// The position `elapsed` after status `s`: its `currentTime` plus the time at its play rate, at most the duration.
fn counted(s: &castv2::MediaStatus, elapsed: Duration) -> f64 {
    let p = s.current_time + elapsed.as_secs_f64() * s.playback_rate;
    s.duration.map_or(p, |d| p.min(d))
}

/// The `Status` event of status `s` at `position`.
fn status(s: &castv2::MediaStatus, position: f64) -> BackendEvent {
    BackendEvent::Status {
        state: s.state,
        position,
        duration: s.duration,
    }
}

/// Google Cast through the own `castv2` client.
pub struct CastBackend {
    client: castv2::Client,
    raw: mpsc::Receiver<castv2::Event>,
    /// The last status, while it is PLAYING, and the time it came. The Default Media Receiver sends MEDIA_STATUS
    /// only when the state changes, so `next_event` counts the position on from it, once per `TICK`.
    /// Each other event and each command clears it: after a command, only the device's next status is true.
    playing: Option<(castv2::MediaStatus, Instant)>,
    /// The newest media session of a status, IDLE included. A status or an end of an older media session is late
    /// news of an item before: `next_event` drops it (an IDLE FINISHED after the new item plays).
    media: Option<i64>,
    /// `media` at the last LOAD: after a LOAD, an IDLE status or an end of this session or older is of the item
    /// before, also when no status of the new item came yet (an image plays at once after the LOAD).
    loaded: Option<i64>,
    /// The app that the client joined: the Default Media Receiver or YouTube (REQ-WEB-050).
    app: &'static str,
    /// An event that `switch` read from the channel and must not drop.
    held: Option<castv2::Event>,
}

impl CastBackend {
    /// Starts `app` on the device when another app runs. The statuses of the old app that wait in the channel are
    /// dropped: its media session IDs are not those of the new app.
    async fn switch(&mut self, app: &'static str) -> Result<(), CastError> {
        if self.app == app {
            return Ok(());
        }
        // `launch_app` leaves the old app first: after a failed launch, no app is joined, and the next item must
        // launch its app again.
        self.app = "";
        self.client.launch_app(app).await?;
        self.app = app;
        (self.playing, self.media, self.loaded) = (None, None, None);
        while self.held.is_none() {
            match self.raw.try_recv() {
                Ok(castv2::Event::Status(_) | castv2::Event::Ended { .. }) => {}
                Ok(e) => self.held = Some(e),
                Err(_) => break,
            }
        }
        Ok(())
    }
}

impl Backend for CastBackend {
    async fn connect(target: &Target, cfg: &castv2::Config) -> Result<Self, CastError> {
        let (client, raw) = castv2::connect(target.addr, cfg.clone()).await?;
        if let Err(e) = client.launch().await {
            client.close().await;
            return Err(e);
        }
        Ok(Self {
            client,
            raw,
            playing: None,
            media: None,
            loaded: None,
            app: castv2::MEDIA_RECEIVER,
            held: None,
        })
    }

    async fn load(&mut self, item: &PlayItem) -> Result<(), CastError> {
        let media = castv2::Media {
            url: item.url.clone(),
            content_type: item.mime.clone(),
            title: item.title.clone(),
            start: item.start,
            text_tracks: item
                .text_track
                .iter()
                .map(|t| castv2::TextTrack {
                    id: t.id,
                    url: t.url.clone(),
                    language: t.language.clone(),
                    name: Some(t.label.clone()),
                })
                .collect(),
            active_track: item.text_track.as_ref().map(|t| t.id),
        };
        self.switch(castv2::MEDIA_RECEIVER).await?;
        self.playing = None;
        self.loaded = self.media;
        self.client.load(&media).await
    }

    async fn youtube_screen(&mut self) -> Result<String, CastError> {
        self.switch(castv2::YOUTUBE_APP).await?;
        self.client.mdx_screen_id().await
    }

    async fn pause(&mut self) -> Result<(), CastError> {
        self.playing = None;
        self.client.pause().await
    }

    async fn resume(&mut self) -> Result<(), CastError> {
        self.client.play().await
    }

    async fn seek(&mut self, seconds: f64) -> Result<(), CastError> {
        self.playing = None;
        self.client.seek(seconds).await
    }

    async fn stop(&mut self) -> Result<(), CastError> {
        self.playing = None;
        self.client.stop().await
    }

    async fn set_volume(&mut self, level: f64) -> Result<(), CastError> {
        self.client.set_volume(level).await
    }

    async fn set_text_track(&mut self, track: Option<u32>) -> Result<(), CastError> {
        self.client.set_text_track(track).await
    }

    async fn next_event(&mut self) -> Option<BackendEvent> {
        loop {
            let next = self.playing.as_ref().map(|(_, at)| next_tick(at.elapsed()));
            tokio::select! {
                e = async { match self.held.take() { Some(e) => Some(e), None => self.raw.recv().await } } => {
                    let e = e?;
                    // `(id, idle)`: only an IDLE status or an end can end an item, so only these meet the LOAD floor.
                    // A receiver that keeps the id after a LOAD still reaches Playing.
                    let id = match &e {
                        castv2::Event::Status(s) => Some((s.media_session_id, s.state == PlayerState::Idle)),
                        castv2::Event::Ended { media_session_id, .. } => Some((*media_session_id, true)),
                        _ => None,
                    };
                    // The answer to the LOAD lifts the floor, in any state. Each status after it is about
                    // the new item, also with the same id, so a stop on the device is not hidden. An IDLE in the
                    // answer itself is the load in progress: the session ignores an end while it loads. A broadcast
                    // never lifts the floor, and a lost answer ends the item as a load error (request timeout).
                    if matches!(&e, castv2::Event::Status(s) if s.load_answer) {
                        self.loaded = None;
                    }
                    if let Some((id, idle)) = id {
                        if Some(id) < self.media || idle && Some(id) <= self.loaded {
                            continue;
                        }
                        self.media = Some(id);
                    }
                    self.playing = None;
                    return Some(match e {
                        castv2::Event::Status(s) => {
                            let e = status(&s, s.current_time);
                            if s.state == PlayerState::Playing {
                                self.playing = Some((s, Instant::now()));
                            }
                            e
                        }
                        castv2::Event::Ended { reason, .. } => BackendEvent::Ended(reason),
                        castv2::Event::Error(e) => BackendEvent::Error(e.to_string()),
                        castv2::Event::Lost => BackendEvent::Lost,
                        castv2::Event::SessionEnded => BackendEvent::SessionEnded,
                    });
                }
                () = async { match next { Some(d) => tokio::time::sleep(d).await, None => std::future::pending().await } } => {
                    let (s, at) = self.playing.as_ref()?;
                    return Some(status(s, counted(s, at.elapsed())));
                }
            }
        }
    }

    async fn close(&mut self) {
        self.client.close().await;
    }
}

/// FCast v2, v3 and v4 through `fcast-sender-sdk` (REQ-CST-010). The SDK's own reconnect is off: the session
/// reconnects (REQ-CST-006).
pub struct FCastBackend {
    /// The daemon's one context: its runtime runs the device task. Kept for the test that checks the sharing.
    _context: &'static CastContext,
    device: Arc<dyn CastingDevice>,
    events: mpsc::Receiver<BackendEvent>,
    handler: Arc<Handler>,
}

#[derive(Default)]
struct Playback {
    state: Option<PlayerState>,
    position: f64,
    duration: Option<f64>,
}

/// The most events that wait for the session. The session does not read events during a load (ffprobe, the start
/// of a transcode), and a hostile receiver can send events without end (#34).
const INBOX: usize = 64;

/// The events from the SDK that wait for the forward task.
#[derive(Default)]
struct Queue {
    events: VecDeque<BackendEvent>,
    /// The queue overflowed and holds `Lost`: all later events are dropped.
    lost: bool,
    /// The handler is gone: the forward task ends when the queue is empty.
    closed: bool,
}

impl Queue {
    /// When the queue is full: queued `Status` events are dropped, a new `Status` is dropped, a new `Error` or
    /// `Failed` replaces the newest queued one of its kind. Any other event that does not fit ends the connection.
    fn push(&mut self, e: BackendEvent) {
        if self.lost {
            return;
        }
        if self.events.len() >= INBOX {
            self.events
                .retain(|q| !matches!(q, BackendEvent::Status { .. }));
        }
        if self.events.len() < INBOX {
            self.events.push_back(e);
            return;
        }
        let kind = std::mem::discriminant(&e);
        let same = self
            .events
            .iter()
            .rposition(|q| std::mem::discriminant(q) == kind);
        match (&e, same) {
            (BackendEvent::Status { .. }, _) => {}
            (BackendEvent::Error(_) | BackendEvent::Failed(_), Some(i)) => {
                self.events.remove(i);
                self.events.push_back(e);
            }
            _ => {
                tracing::info!(
                    "the FCast receiver sends too many events; the connection is closed"
                );
                self.lost = true;
                self.events.push_back(BackendEvent::Lost);
            }
        }
    }
}

/// The queue of the SDK events and the wake-up of the forward task.
#[derive(Default)]
struct Inbox {
    queue: Mutex<Queue>,
    wake: Notify,
}

/// The SDK calls this from its own tasks, which must not block. It puts each event in a bounded queue
/// (`Queue::push`); a forward task passes them to the session's bounded channel and drops only `Status` events when
/// that channel is full.
struct Handler {
    inbox: Arc<Inbox>,
    connected: Mutex<Option<oneshot::Sender<Result<(), String>>>>,
    playback: Mutex<Playback>,
    /// Set by `Failed`, cleared when an item buffers or plays: a later end of the failed item is not a second end.
    failed: AtomicBool,
    /// When the session last sent a command other than load. A v4 `Error` names no command (fcastend B1).
    command_at: Mutex<Option<Instant>>,
}

/// A v4 `Error` this soon after a command answers that command. Receiver Desktop 3.0.4 answers in less than 10 ms.
const COMMAND_WINDOW: Duration = Duration::from_secs(2);

impl Handler {
    /// Must run inside the tokio runtime: it starts the forward task.
    fn new(
        capacity: usize,
        ready: oneshot::Sender<Result<(), String>>,
    ) -> (Arc<Self>, mpsc::Receiver<BackendEvent>) {
        let inbox = Arc::new(Inbox::default());
        let (out, events) = mpsc::channel(capacity);
        let queued = inbox.clone();
        tokio::spawn(async move {
            loop {
                let (next, closed) = {
                    let mut q = queued.queue.lock().unwrap_or_else(PoisonError::into_inner);
                    (q.events.pop_front(), q.closed)
                };
                let Some(e) = next else {
                    if closed {
                        return;
                    }
                    tokio::select! {
                        () = queued.wake.notified() => continue,
                        () = out.closed() => return,
                    }
                };
                let gone = match e {
                    BackendEvent::Status { .. } => {
                        matches!(out.try_send(e), Err(mpsc::error::TrySendError::Closed(_)))
                    }
                    e => out.send(e).await.is_err(),
                };
                if gone {
                    return;
                }
            }
        });
        let h = Self {
            inbox,
            connected: Mutex::new(Some(ready)),
            playback: Mutex::default(),
            failed: AtomicBool::new(false),
            command_at: Mutex::default(),
        };
        (Arc::new(h), events)
    }

    /// Call before each command other than load.
    fn command_sent(&self) {
        *self
            .command_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
    }

    fn send(&self, e: BackendEvent) {
        self.inbox
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(e);
        self.inbox.wake.notify_one();
    }

    /// Receiver Desktop 3.0.4 sends nothing more after a playback error (fcastend, on Xvfb with v2, v3 and v4).
    fn fail(&self, why: &str) {
        self.failed.store(true, Ordering::Relaxed);
        // As after `Ended`: no Status of the failed item may reach the load of the next one.
        *self.playback.lock().unwrap_or_else(PoisonError::into_inner) = Playback::default();
        self.send(BackendEvent::Failed(sanitize_device_text(why)));
    }

    fn status(&self, f: impl FnOnce(&mut Playback)) {
        let mut p = self.playback.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut p);
        if let Some(state) = p.state {
            self.send(BackendEvent::Status {
                state,
                position: p.position,
                duration: p.duration,
            });
        }
    }
}

/// As the drop of a sender: the session gets the queued events, then the end of the channel.
impl Drop for Handler {
    fn drop(&mut self) {
        self.inbox
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed = true;
        self.inbox.wake.notify_one();
    }
}

/// SDK and receiver text is cleaned at the source: no control characters, no token (B4, §8.2).
fn sdk_err(e: impl std::fmt::Display) -> CastError {
    CastError::Protocol(sanitize_device_text(&e.to_string()))
}

// §3.5: the trait has no default methods, so all 14 are here.
impl DeviceEventHandler for Handler {
    fn connection_state_changed(&self, state: DeviceConnectionState) {
        let waiting = self
            .connected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match (state, waiting) {
            (DeviceConnectionState::Connected { .. }, Some(w)) => {
                let _ = w.send(Ok(()));
            }
            (DeviceConnectionState::Disconnected, Some(w)) => {
                let _ = w.send(Err("the receiver refused the connection".into()));
            }
            (DeviceConnectionState::Disconnected | DeviceConnectionState::Reconnecting, None) => {
                self.send(BackendEvent::Lost);
            }
            (_, w) => {
                // Connecting: keep waiting.
                *self
                    .connected
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = w;
            }
        }
    }
    fn volume_changed(&self, _: f64) {}
    fn time_changed(&self, time: f64) {
        self.status(|p| p.position = time);
    }
    fn playback_state_changed(&self, state: PlaybackState) {
        let s = match state {
            PlaybackState::Idle => PlayerState::Idle,
            PlaybackState::Buffering | PlaybackState::Playing => {
                // The failed item never plays again: this is the next item (SDK `fcast.rs:1890`).
                self.failed.store(false, Ordering::Relaxed);
                if state == PlaybackState::Buffering {
                    PlayerState::Buffering
                } else {
                    PlayerState::Playing
                }
            }
            PlaybackState::Paused => PlayerState::Paused,
            PlaybackState::Ended if self.failed.load(Ordering::Relaxed) => return,
            PlaybackState::Ended => {
                // No Status of the ended item may reach the load of the next one.
                *self.playback.lock().unwrap_or_else(PoisonError::into_inner) = Playback::default();
                self.send(BackendEvent::Ended(IdleReason::Finished));
                return;
            }
        };
        self.status(|p| p.state = Some(s));
    }
    fn duration_changed(&self, d: f64) {
        self.status(|p| p.duration = (d.is_finite() && d > 0.0).then_some(d));
    }
    fn speed_changed(&self, _: f64) {}
    fn source_changed(&self, _: Source) {}
    fn playback_stopped(&self) {
        if !self.failed.load(Ordering::Relaxed) {
            self.send(BackendEvent::Ended(IdleReason::Cancelled));
        }
    }
    fn playback_error(&self, message: String) {
        self.fail(&message);
    }
    fn tracks_available(&self, _: Vec<MediaTrack>) {}
    fn track_selected(&self, _: Option<u32>, _: MediaTrackType) {}
    fn tracks_changed(&self, _: TrackList) {}
    fn queue_changed(&self, _: QueueState) {}
    fn command_error(&self, error: ReceiverError) {
        // v4 has no PlaybackError: a broken stream is an Error of kind Internal (Receiver Desktop 3.0.4). A subtitle
        // that the receiver cannot get gives ResourceNotFound, a bad seek SeekOutOfRange, a bad volume
        // VolumeOutOfRange (fcastend B1). An Error in the window after a command answers that command.
        let after_command = self
            .command_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some_and(|t| t.elapsed() < COMMAND_WINDOW);
        if !after_command
            && let ReceiverError::Internal
            | ReceiverError::ResourceNotFound
            | ReceiverError::UnsupportedFormat = error
        {
            self.fail(&format!("the receiver could not play the item: {error:?}"));
            return;
        }
        let text = format!("the receiver refused a command: {error:?}");
        self.send(BackendEvent::Error(sanitize_device_text(&text)));
    }
}

/// Ends the SDK's device task on the shared context, also for a connect that was cancelled.
impl Drop for FCastBackend {
    fn drop(&mut self) {
        let _ = self.device.disconnect();
    }
}

impl Backend for FCastBackend {
    async fn connect(target: &Target, cfg: &castv2::Config) -> Result<Self, CastError> {
        let context = fcast_context().map_err(CastError::Protocol)?;
        // §3.5: convert with std::net::IpAddr and `.into()`. `txt` carries `fp` for the v4 TLS upgrade.
        let info = DeviceInfo::fcast(
            target.name.clone(),
            vec![target.addr.ip().into()],
            target.addr.port(),
            target.txt.clone(),
        );
        let device = context.create_device_from_info(info);
        let (ready_tx, ready) = oneshot::channel();
        let (handler, events) = Handler::new(64, ready_tx);
        // Made before the wait: a cancelled connect drops it, and the drop ends the SDK task.
        let backend = Self {
            _context: context,
            device,
            events,
            handler: handler.clone(),
        };
        backend.device.connect(None, handler, 0).map_err(sdk_err)?;
        // §3.5: load only after `Connected`.
        match tokio::time::timeout(cfg.request_timeout, ready).await {
            // REQ-DSC-012: the SDK refuses a v2 or v3 answer for a pinned device (`fcast.rs:442`), but a receiver
            // that never answers the Version packet still gets `Connected` after 2 s, in plain TCP at v2
            // (`fcast.rs:47,2274-2283`, `DEFAULT_SESSION_VERSION`). Only a v4 session went through TLS with the pin
            // (`fcast.rs:1805-1856`, `supports_feature` at 2600).
            // The check holds only while these stay true:
            // - Each connect makes a new SDK device (`create_device_from_info` above), so `session_version` starts
            //   at 2 (`fcast.rs:155`).
            // - The SDK reconnect interval is 0 (`device.connect(None, handler, 0)`), so the SDK never connects again
            //   on its own (`utils.rs:125`). A reconnect is a new `connect` here.
            // - The SDK never sets `session_version` back: it sets it only at `fcast.rs:1650,1674,1856`.
            Ok(Ok(Ok(())))
                if target.txt.contains_key("fp")
                    && !backend.device.supports_feature(DeviceFeature::Queue) =>
            {
                Err(CastError::Protocol(
                    "the receiver is pinned but did not start FCast v4 with TLS; no media is sent"
                        .into(),
                ))
            }
            Ok(Ok(Ok(()))) => Ok(backend),
            Err(_) => Err(CastError::Timeout),
            Ok(Ok(Err(why))) => Err(CastError::Protocol(why)),
            Ok(Err(_)) => Err(CastError::Closed),
        }
    }

    async fn load(&mut self, item: &PlayItem) -> Result<(), CastError> {
        let request = LoadRequest::Url {
            content_type: item.mime.clone(),
            url: item.url.clone(),
            resume_position: Some(item.start),
            speed: None,
            volume: None,
            metadata: Some(Metadata {
                title: item.title.clone(),
                thumbnail_url: None,
            }),
            request_headers: None,
        };
        self.device.load(request, Some(1000)).map_err(sdk_err)?;
        // REQ-MED-021 on FCast v4: the receiver adds the track to the media that it loads. FCast v2 and v3 have no
        // external subtitles: the item plays without the track.
        if let Some(t) = &item.text_track {
            let source = SubtitleSource {
                content: SubtitleContent::Url { url: t.url.clone() },
                select: true,
                name: Some(t.label.clone()),
            };
            self.handler.command_sent();
            if let Err(e) = self.device.add_subtitle_source(source) {
                tracing::info!("the receiver did not take the text track: {}", sdk_err(e));
            }
        }
        Ok(())
    }

    async fn youtube_screen(&mut self) -> Result<String, CastError> {
        Err(CastError::Protocol(
            "an FCast receiver has no YouTube app".into(),
        ))
    }

    async fn pause(&mut self) -> Result<(), CastError> {
        self.handler.command_sent();
        self.device.pause_playback().map_err(sdk_err)
    }

    async fn resume(&mut self) -> Result<(), CastError> {
        self.handler.command_sent();
        self.device.resume_playback().map_err(sdk_err)
    }

    async fn seek(&mut self, seconds: f64) -> Result<(), CastError> {
        self.handler.command_sent();
        self.device.seek(seconds).map_err(sdk_err)
    }

    async fn stop(&mut self) -> Result<(), CastError> {
        self.handler.command_sent();
        self.device.stop_playback().map_err(sdk_err)
    }

    async fn set_volume(&mut self, level: f64) -> Result<(), CastError> {
        self.handler.command_sent();
        self.device
            .change_volume(level.clamp(0.0, 1.0))
            .map_err(sdk_err)
    }

    async fn set_text_track(&mut self, track: Option<u32>) -> Result<(), CastError> {
        self.handler.command_sent();
        self.device
            .change_track(track, MediaTrackType::Subtitle)
            .map_err(sdk_err)
    }

    async fn next_event(&mut self) -> Option<BackendEvent> {
        self.events.recv().await
    }

    async fn close(&mut self) {
        let _ = self.device.disconnect();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn cast_position_count() {
        let mut s = castv2::MediaStatus {
            media_session_id: 1,
            state: PlayerState::Playing,
            idle_reason: None,
            current_time: 10.0,
            playback_rate: 1.5,
            duration: Some(12.0),
            active_track_ids: vec![],
            load_answer: false,
        };
        assert_eq!(counted(&s, Duration::from_secs(1)), 11.5);
        assert_eq!(
            counted(&s, Duration::from_secs(9)),
            12.0,
            "at most the duration"
        );
        s.duration = None;
        assert_eq!(counted(&s, Duration::from_secs(4)), 16.0);
        assert_eq!(
            next_tick(Duration::from_millis(300)),
            Duration::from_millis(700)
        );
        assert_eq!(
            next_tick(Duration::from_millis(1000)),
            Duration::from_secs(1)
        );
    }

    async fn drain(rx: &mut mpsc::Receiver<BackendEvent>) -> Vec<BackendEvent> {
        let mut out = Vec::new();
        while let Ok(Some(e)) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
            out.push(e);
        }
        out
    }

    #[tokio::test]
    async fn fcast_full_channel_drops_only_status() {
        let (h, mut rx) = Handler::new(1, oneshot::channel().0);
        let ip = std::net::IpAddr::from([127, 0, 0, 1]);
        h.connection_state_changed(DeviceConnectionState::Connected {
            used_remote_addr: ip.into(),
            local_addr: ip.into(),
            capabilities: None,
        });
        h.playback_state_changed(PlaybackState::Playing);
        for t in 0..10 {
            h.time_changed(f64::from(t));
        }
        // Not a playback error: the end after that one is dropped (fcastend).
        h.command_error(ReceiverError::InvalidState);
        h.playback_state_changed(PlaybackState::Ended);
        h.playback_error("bad".into());
        h.connection_state_changed(DeviceConnectionState::Disconnected);
        let got = drain(&mut rx).await;
        let rest: Vec<_> = got
            .iter()
            .filter(|e| !matches!(e, BackendEvent::Status { .. }))
            .map(|e| format!("{e:?}"))
            .collect();
        assert_eq!(
            rest,
            [
                "Error(\"the receiver refused a command: InvalidState\")",
                "Ended(Finished)",
                "Failed(\"bad\")",
                "Lost"
            ]
        );
    }

    /// A fake FCast v2 receiver on localhost: it answers the sender's Version packet with version 2 and keeps the
    /// connection open. An unpinned device can use v2 (REQ-DSC-011).
    async fn fake_fcast_v2(n: usize) -> std::io::Result<SocketAddr> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = l.local_addr()?;
        tokio::spawn(async move {
            let mut open = Vec::new();
            for _ in 0..n {
                let Ok((mut s, _)) = l.accept().await else {
                    return;
                };
                let mut buf = [0u8; 64];
                let _ = s.read(&mut buf).await;
                let body = br#"{"version":2}"#;
                let mut packet = u32::try_from(body.len() + 1)
                    .unwrap_or_default()
                    .to_le_bytes()
                    .to_vec();
                packet.push(11); // Opcode::Version
                packet.extend_from_slice(body);
                let _ = s.write_all(&packet).await;
                open.push(s);
            }
            std::future::pending::<()>().await;
        });
        Ok(addr)
    }

    /// REQ-ARC-004: every FCast connect uses the one context of the daemon.
    #[tokio::test]
    async fn fcast_connects_share_one_context() -> Result<(), Box<dyn std::error::Error>> {
        let ctx = fcast_context()?;
        let addr = fake_fcast_v2(2).await?;
        let target = Target {
            name: "fake".into(),
            protocol: Protocol::Fcast,
            addr,
            txt: HashMap::new(),
        };
        let cfg = castv2::Config::default();
        let mut a = FCastBackend::connect(&target, &cfg).await?;
        let mut b = FCastBackend::connect(&target, &cfg).await?;
        assert!(std::ptr::eq(a._context, ctx) && std::ptr::eq(b._context, ctx));
        assert!(std::ptr::eq(fcast_context()?, ctx));
        a.close().await;
        b.close().await;
        Ok(())
    }

    /// A connect that is cancelled while it waits for `Connected` closes the TCP connection.
    #[tokio::test]
    async fn cancelled_fcast_connect_closes_the_connection()
    -> Result<(), Box<dyn std::error::Error>> {
        use tokio::io::AsyncReadExt;
        let l = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let target = Target {
            name: "fake".into(),
            protocol: Protocol::Fcast,
            addr: l.local_addr()?,
            txt: HashMap::new(),
        };
        let connect = tokio::spawn(async move {
            FCastBackend::connect(&target, &castv2::Config::default()).await
        });
        let (mut s, _) = tokio::time::timeout(Duration::from_secs(5), l.accept()).await??;
        // The receiver never answers the Version packet: the connect waits.
        let mut buf = [0u8; 256];
        let n = s.read(&mut buf).await?;
        assert!(n > 0, "the sender sends Version first");
        connect.abort();
        let eof = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match s.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
            }
        });
        assert!(eof.await.is_ok(), "the connection stays open");
        Ok(())
    }

    /// #34: a receiver floods errors while the session does not read (a load). The queue stays bounded and keeps
    /// the newest error of each kind; the connection stays.
    #[tokio::test]
    async fn fcast_error_flood_stays_bounded() {
        let (h, mut rx) = Handler::new(1, oneshot::channel().0);
        h.playback_state_changed(PlaybackState::Playing);
        for i in 0..10_000 {
            h.time_changed(f64::from(i));
            h.command_error(ReceiverError::InvalidState);
            h.playback_error(format!("bad {i}"));
        }
        assert!(h.inbox.queue.lock().map(|q| q.events.len()).unwrap_or(0) <= INBOX);
        let got = drain(&mut rx).await;
        assert!(got.len() <= INBOX + 1, "{} events", got.len());
        assert!(!got.iter().any(|e| matches!(e, BackendEvent::Lost)));
        assert!(
            matches!(got.last(), Some(BackendEvent::Failed(w)) if w == "bad 9999"),
            "{:?}",
            got.last()
        );
    }

    /// #34: a flood of events that cannot be merged ends the connection with one `Lost`.
    #[tokio::test]
    async fn fcast_end_flood_closes_the_connection() {
        let (h, mut rx) = Handler::new(1, oneshot::channel().0);
        for _ in 0..10_000 {
            h.playback_stopped();
        }
        let got = drain(&mut rx).await;
        assert!(got.len() <= INBOX + 1, "{} events", got.len());
        assert_eq!(
            got.iter()
                .filter(|e| matches!(e, BackendEvent::Lost))
                .count(),
            1
        );
        assert!(matches!(got.last(), Some(BackendEvent::Lost)));
    }

    #[tokio::test]
    async fn fcast_no_status_after_ended() {
        let (h, mut rx) = Handler::new(64, oneshot::channel().0);
        h.playback_state_changed(PlaybackState::Playing);
        h.playback_state_changed(PlaybackState::Ended);
        h.time_changed(3.0);
        let got = drain(&mut rx).await;
        assert!(
            matches!(got.last(), Some(BackendEvent::Ended(IdleReason::Finished))),
            "{got:?}"
        );
    }

    /// The media URL of the downgrade tests. A receiver that gets it can fetch the item.
    const SECRET: &str = "http://127.0.0.1:9/t/0123456789abcdef0123456789abcdef";

    #[derive(Clone, Copy, Debug)]
    pub(crate) enum Answer {
        /// Never answer the Version packet.
        Silent,
        /// Answer with this version, then speak plain TCP.
        Plain(u32),
        /// Answer with version 4, then accept TLS with the fake-cast certificate.
        Tls,
    }

    fn packet(opcode: u8, body: &[u8]) -> Vec<u8> {
        let mut p = u32::try_from(body.len() + 1)
            .unwrap_or_default()
            .to_le_bytes()
            .to_vec();
        p.push(opcode);
        p.extend_from_slice(body);
        p
    }

    /// A fake FCast receiver on localhost. Each connection gets `answer`, so a session can connect again. It keeps
    /// every byte that it reads (after TLS: the plain text) in the returned buffer.
    pub(crate) async fn fake_fcast(
        answer: Answer,
    ) -> std::io::Result<(SocketAddr, Arc<Mutex<Vec<u8>>>)> {
        let l = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = l.local_addr()?;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let keep = move |b: &[u8]| {
            if let Ok(mut v) = log.lock() {
                v.extend_from_slice(b);
            }
        };
        tokio::spawn(async move {
            while let Ok((s, _)) = l.accept().await {
                tokio::spawn(answer_fcast(s, answer, keep.clone()));
            }
        });
        Ok((addr, seen))
    }

    /// One connection of [`fake_fcast`].
    async fn answer_fcast(
        mut s: tokio::net::TcpStream,
        answer: Answer,
        keep: impl Fn(&[u8]) + Send + 'static,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut buf = vec![0u8; 64 * 1024];
        let Ok(n) = s.read(&mut buf).await else {
            return;
        };
        keep(&buf[..n]);
        let version = match answer {
            Answer::Silent => None,
            Answer::Plain(v) => Some(v),
            Answer::Tls => Some(4),
        };
        if let Some(v) = version {
            let body = format!("{{\"version\":{v}}}");
            // Opcode::Version
            if s.write_all(&packet(11, body.as_bytes())).await.is_err() {
                return;
            }
        }
        if let Answer::Tls = answer
            && let Ok(acceptor) = fake_cast::tls_acceptor()
            && let Ok(mut t) = acceptor.accept(&mut s).await
        {
            while let Ok(n) = t.read(&mut buf).await {
                if n == 0 {
                    return;
                }
                keep(&buf[..n]);
            }
            return;
        }
        // Plain TCP, also after a failed TLS handshake.
        while let Ok(n) = s.read(&mut buf).await {
            if n == 0 {
                return;
            }
            keep(&buf[..n]);
        }
    }

    /// Connects to a fake that answers `answer`, with `fp` in the TXT values, and loads [`SECRET`] when the connect
    /// succeeds. Returns the connect result and whether the fake got the URL.
    async fn try_cast(answer: Answer, fp: Option<&str>) -> (Result<(), String>, bool) {
        let Ok((addr, seen)) = fake_fcast(answer).await else {
            return (Err("no fake".into()), false);
        };
        let target = Target {
            name: "fake".into(),
            protocol: Protocol::Fcast,
            addr,
            txt: fp
                .map(|f| ("fp".to_owned(), f.to_owned()))
                .into_iter()
                .collect(),
        };
        let got = || {
            seen.lock()
                .map(|v| String::from_utf8_lossy(&v).contains(SECRET))
                .unwrap_or(false)
        };
        let r = match FCastBackend::connect(&target, &castv2::Config::default()).await {
            Ok(mut b) => {
                let item = PlayItem {
                    url: SECRET.into(),
                    mime: "video/mp4".into(),
                    title: None,
                    start: 0.0,
                    text_track: None,
                };
                let r = b.load(&item).await.map_err(|e| e.to_string());
                for _ in 0..100 {
                    if got() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                b.close().await;
                r
            }
            Err(e) => Err(e.to_string()),
        };
        (r, got())
    }

    /// fcastend: a playback error is `Failed`, also a v4 Error of kind Internal (Receiver Desktop 3.0.4 sends it on a
    /// broken stream). An Error less than 2 s after a command answers that command: the item plays on (B1). An end
    /// or a stop of the failed item gives no event, until the next item buffers or plays (B2).
    #[tokio::test]
    async fn fcast_playback_error_ends_the_item_once() {
        let (ready, _) = oneshot::channel();
        let (h, mut events) = Handler::new(32, ready);
        h.command_error(ReceiverError::SeekOutOfRange);
        h.command_sent(); // a seek
        h.command_error(ReceiverError::Internal);
        h.command_sent(); // a subtitle that the receiver cannot get
        h.command_error(ReceiverError::ResourceNotFound);
        *h.command_at.lock().unwrap_or_else(PoisonError::into_inner) =
            Instant::now().checked_sub(COMMAND_WINDOW * 2);
        h.command_error(ReceiverError::Internal);
        h.playback_state_changed(PlaybackState::Ended);
        h.playback_stopped();
        h.playback_state_changed(PlaybackState::Playing); // the next item
        h.playback_state_changed(PlaybackState::Ended);
        h.playback_stopped();
        h.playback_error("Could not read".into());
        drop(h);
        let mut got = Vec::new();
        while let Some(e) = events.recv().await {
            got.push(format!("{e:?}"));
        }
        assert_eq!(
            got,
            [
                r#"Error("the receiver refused a command: SeekOutOfRange")"#,
                r#"Error("the receiver refused a command: Internal")"#,
                r#"Error("the receiver refused a command: ResourceNotFound")"#,
                r#"Failed("the receiver could not play the item: Internal")"#,
                "Status { state: Playing, position: 0.0, duration: None }",
                "Ended(Finished)",
                "Ended(Cancelled)",
                r#"Failed("Could not read")"#,
            ]
        );
    }

    /// REQ-DSC-012, IT-DSC-012: a pinned device whose receiver offers v2 or v3, or never answers the Version packet,
    /// gets no media URL, and the connect fails with a reason.
    #[tokio::test(flavor = "multi_thread")]
    async fn dsc_012_pinned_device_never_downgrades() {
        let fp = Some(crate::devices::tests::FP);
        for answer in [Answer::Plain(2), Answer::Plain(3), Answer::Silent] {
            let (r, got) = try_cast(answer, fp).await;
            assert!(r.is_err() && !got, "{answer:?}: {r:?} {got}");
            // v2 and v3 fail in the SDK (`fcast.rs:442`). Only a silent receiver reaches the check in `connect`.
            if let Answer::Silent = answer {
                assert!(
                    r.as_ref()
                        .is_err_and(|e| e.contains("did not start FCast v4 with TLS")),
                    "{r:?}"
                );
            }
        }
    }

    /// The control: the same fakes give the URL to an unpinned device (REQ-DSC-011: v3 without TLS).
    #[tokio::test(flavor = "multi_thread")]
    async fn dsc_012_unpinned_device_uses_plain_fcast() {
        for answer in [Answer::Plain(2), Answer::Plain(3), Answer::Silent] {
            let (r, got) = try_cast(answer, None).await;
            assert!(r.is_ok() && got, "{answer:?}: {r:?} {got}");
        }
    }

    /// v4 with TLS: the right pin connects and the URL goes inside TLS. A wrong pin fails the handshake.
    #[tokio::test(flavor = "multi_thread")]
    async fn dsc_012_v4_tls_checks_the_pin() {
        let (r, got) = try_cast(Answer::Tls, Some(fake_cast::CERT_FP)).await;
        assert!(r.is_ok() && got, "{r:?} {got}");
        let (r, got) = try_cast(Answer::Tls, Some(crate::devices::tests::FP)).await;
        assert!(r.is_err() && !got, "{r:?} {got}");
    }

    /// REQ-DSC-011: an unpinned discovered device that announces a new `fp` connects with the new one.
    /// The old `fp` would fail the handshake (above).
    #[tokio::test(flavor = "multi_thread")]
    async fn dsc_011_new_mdns_fp_connects_with_the_new_fp() {
        let mut reg = crate::devices::Registry::default();
        let mut d = crate::devices::Device {
            id: "fcast:TV".into(),
            name: "TV".into(),
            protocol: Some(Protocol::Fcast),
            addresses: vec![],
            host: None,
            port: Some(46899),
            fingerprint: Some(crate::devices::tests::FP.into()),
            manual: false,
            instance: None,
        };
        reg.upsert(d.clone());
        d.fingerprint = Some(fake_cast::CERT_FP.into());
        reg.upsert(d);
        let fp = reg.get("fcast:TV").and_then(|d| d.fingerprint.clone());
        assert_eq!(fp.as_deref(), Some(fake_cast::CERT_FP));
        let (r, got) = try_cast(Answer::Tls, fp.as_deref()).await;
        assert!(r.is_ok() && got, "{r:?} {got}");
    }
}
