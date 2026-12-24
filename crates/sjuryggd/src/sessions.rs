//! One actor task per device with a queue (ARCHITECTURE.md §3.2, §3.6).
//!
//! [`spawn`] starts the task. Other modules send [`SessionCommand`]s on [`Session::commands`] and read
//! [`SessionState`] on [`Session::state`]. The task owns the queue, the backend connection and the state machine of
//! `sjurygg_core::session`. It ends in `Stopped` or `Failed`; the last state stays readable on the `watch` channel.

use std::collections::{BTreeSet, VecDeque};
use std::future::{Future, pending};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use castv2::{CastError, IdleReason, PlayerState};
use sjurygg_core::device::sanitize_device_text;
use sjurygg_core::plan::Capabilities;
use sjurygg_core::queue::Queue;
use sjurygg_core::session::{
    Effect, Event, MAX_ATTEMPTS, PAUSE_INHIBIT_MINUTES, SessionError, State,
};
use sjurygg_core::settings::{DeviceLimit, Gpu, ImageAdvance, ImageTransition, Protocol};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, sleep_until};

use crate::backend::{
    Backend, BackendEvent, CastBackend, FCastBackend, PlayItem, Target, TextTrack,
};
use crate::http::{Http, HttpItem, HttpSession};
use crate::sources;
use crate::subs;
use crate::transcode::{Hls, Tools};
use crate::weburl::WebItem;

/// How new files join the queue (REQ-CST-021). The question "ask" is answered before the command is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastMode {
    Append,
    Replace,
}

#[derive(Debug)]
pub enum SessionCommand {
    /// Absolute paths of files that the D-Bus layer checked (trust boundary B1). The session answers on `ack` when
    /// it takes the command. A command that the session never takes drops `ack`: the files did not get in.
    Cast {
        files: Vec<QueueItem>,
        mode: CastMode,
        ack: Option<oneshot::Sender<()>>,
    },
    Pause,
    Resume,
    Next,
    Previous,
    /// Seconds from the start.
    Seek(f64),
    Stop,
    /// 0.0 … 1.0. Only on a user action (REQ-CST-007).
    SetVolume(f64),
    /// A text track ID, or `None` for no text track.
    SetTextTrack(Option<u32>),
    /// Burn picture subtitles in, from the next item on (REQ-MED-022).
    SetBurnIn(bool),
}

/// One file or web video in the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueItem {
    /// The canonical path that the D-Bus layer checked (trust boundary B1). Empty for a web video.
    pub path: PathBuf,
    /// The name that the user selected: the name in the folder, also for a symbolic link. For a web
    /// video: the title of the caller.
    pub title: String,
    /// A web video of `CastUrl` (REQ-WEB-001), checked by [`crate::weburl::check`].
    pub web: Option<Arc<WebItem>>,
}

impl SessionCommand {
    /// Answers `ack`: the session has the command.
    fn taken(mut self) -> Self {
        if let Self::Cast { ack, .. } = &mut self
            && let Some(a) = ack.take()
        {
            let _ = a.send(());
        }
        self
    }
}

/// The last error, for the messages of mockup 5 (REQ-UI-030).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorInfo {
    pub kind: SessionError,
    /// The queue index of the item, for `ItemFailed`.
    pub item: Option<usize>,
    /// The reason from the device or the planner, in English. It never contains a token. For `FetchBlocked`: the
    /// local address and port of the HTTP server.
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionState {
    pub state: State,
    pub queue: Vec<QueueItem>,
    pub current: Option<usize>,
    /// Seconds, from the last status of the device.
    pub position: f64,
    pub duration: Option<f64>,
    pub error: Option<ErrorInfo>,
    /// The session wants the suspend inhibit now (REQ-CST-030). The system module acts on it.
    pub inhibit: bool,
    /// The current item plays through a transcode.
    pub transcode: bool,
    /// The text tracks of the current item: ID and cleaned label (REQ-MED-020).
    pub text_tracks: Vec<(u32, String)>,
    /// Why the session ended (REQ-WEB-002): `finished`, `item_failed`, `stopped`, `connect_failed` or
    /// `device_lost`. `None` while it runs.
    pub end: Option<&'static str>,
}

#[derive(Clone)]
pub struct SessionConfig {
    pub cast: castv2::Config,
    /// Wait before a reconnect, and before connect attempts 2 and 3.
    pub retry_delay: Duration,
    /// After a connection that lasted this long, the reconnect attempts start again at 1 (REQ-CST-006).
    pub steady: Duration,
    pub caps: Capabilities,
    pub limit: DeviceLimit,
    pub burn_in: bool,
    pub tools: Tools,
    /// A transcode that was paused longer than this restarts at the position on resume.
    pub max_pause: Duration,
    /// When an image gives way to the next item (REQ-SET-003, REQ-CST-022).
    pub image_advance: ImageAdvance,
    /// The transition between two images of a slideshow (REQ-SET-004).
    pub image_transition: ImageTransition,
    /// REQ-NET-011: the time after a load in which the device must connect to the HTTP server.
    pub fetch_wait: Duration,
    /// REQ-CST-008: the device buffers at one position, and reads no data, for this long: the session stops.
    pub stall_limit: Duration,
    /// REQ-DSC-011: the ID of the device when its announced fingerprint is not its pin. A failed connect then gives
    /// `KeyChanged`.
    pub key_changed: Option<String>,
    /// The HTTP client of web casts. `None`: the one of the daemon, with the system roots (tests set their own).
    pub web: Option<Arc<crate::webfetch::Fetcher>>,
    /// Tests only: the fake `youtube.com` of REQ-WEB-050. `None`: `www.youtube.com`.
    #[cfg(test)]
    pub lounge: Option<Arc<crate::youtube::Lounge>>,
}

/// An IDLE ERROR this long or less before the end of the item counts as its normal end.
const END_MARGIN: f64 = 10.0;

/// Longer than the 15 s after which a silent device counts as lost (REQ-CST-005): a connection that is dead from its
/// start is not a steady one.
const STEADY: Duration = Duration::from_secs(30);

/// The most device errors of one item in the log at info (B4). The receiver selects the text and the rate.
const MAX_ERRORS_LOGGED: u8 = 5;

/// REQ-CST-022: the image time starts at most this long after the device took the image, also when the device still
/// reads it.
const IMAGE_LOAD_LIMIT: Duration = Duration::from_secs(60);

/// REQ-CST-022: the end of the image `time` for a LOAD at `since` and the last data of the HTTP server at `last`.
fn image_end(since: Instant, last: Instant, time: Duration) -> Instant {
    last.min(since + IMAGE_LOAD_LIMIT) + time
}

/// The slideshow that the device plays (REQ-CST-023): one stream for the queue items `first` … `first + count − 1`.
struct Slides {
    first: usize,
    count: usize,
    /// Seconds for each picture.
    period: u32,
    /// Gives the places in the show of the pictures that cannot be read. `None` when no more can come.
    failed: Option<mpsc::UnboundedReceiver<(usize, String)>>,
    /// The places that `failed` gave. The screen shows the picture before each one.
    bad: BTreeSet<usize>,
    /// The place that the user selected, until the device reports a position in it, at most until this time. Before
    /// the seek, a late status has the old position.
    target: Option<(usize, Instant)>,
}

/// A receiver can report a little less than the position of a seek.
const SLOT_MARGIN: f64 = 0.25;
/// The longest time that a late status cannot change the picture that the user selected.
const TARGET_LIMIT: Duration = Duration::from_secs(10);

impl Slides {
    /// The place of the picture at `position` seconds of the stream.
    fn place(&self, position: f64) -> usize {
        let i = ((position + SLOT_MARGIN) / f64::from(self.period)).max(0.0) as usize;
        i.min(self.count - 1)
    }

    /// The start of the picture at `place` in the stream.
    fn start(&self, place: usize) -> f64 {
        place as f64 * f64::from(self.period)
    }

    /// The place of the picture on the screen at `place`: the last one that sjurygg can read. The screen is black
    /// when there is none, and the failed picture stays the current item.
    fn shown(&self, place: usize) -> usize {
        let readable = |p: &usize| !self.bad.contains(p);
        (0..=place).rev().find(readable).unwrap_or(place)
    }

    /// The next or the previous readable place, seen from the picture on the screen at `place`.
    fn adjacent(&self, place: usize, next: bool) -> Option<usize> {
        let readable = |p: &usize| !self.bad.contains(p);
        if next {
            (place + 1..self.count).find(readable)
        } else {
            (0..place).rev().find(readable)
        }
    }

    /// The queue index of the picture that shows at `position`, or `None` while the device still seeks.
    fn index_at(&mut self, position: f64, now: Instant) -> Option<usize> {
        let place = self.place(position);
        if self.target.is_some_and(|(t, end)| t != place && now < end) {
            return None;
        }
        self.target = None;
        Some(self.first + self.shown(place))
    }
}

/// REQ-CST-008. Evidence: a TV that went to its home screen sent BUFFERING, then nothing, and stopped reading the
/// HTTP socket.
const STALL_LIMIT: Duration = Duration::from_secs(600);

/// REQ-CST-008: `None` when the session is stalled at `now`, else the time of the next check. The device buffers at
/// one position since `buffering`, and the HTTP server sent its last data at `last_data`.
fn stall_check(
    buffering: Instant,
    last_data: Instant,
    limit: Duration,
    now: Instant,
) -> Option<Instant> {
    let next = buffering.max(last_data) + limit;
    (now < next).then_some(next)
}

impl SessionConfig {
    pub fn new(caps: Capabilities) -> Self {
        Self {
            cast: castv2::Config::default(),
            retry_delay: Duration::from_secs(2),
            steady: STEADY,
            caps,
            limit: DeviceLimit::default(),
            burn_in: false,
            tools: Tools::new(Gpu::Auto),
            max_pause: crate::transcode::MAX_PAUSE,
            image_advance: ImageAdvance::default(),
            image_transition: ImageTransition::default(),
            fetch_wait: Duration::from_secs(sjurygg_core::session::FETCH_WAIT_SECONDS),
            stall_limit: STALL_LIMIT,
            key_changed: None,
            web: None,
            #[cfg(test)]
            lounge: None,
        }
    }
}

pub struct Session {
    pub commands: mpsc::Sender<SessionCommand>,
    pub state: watch::Receiver<SessionState>,
    /// Each error, also one that repeats the one before. `state.error` holds only the latest.
    pub errors: mpsc::Receiver<ErrorInfo>,
}

/// Starts a session for `target` with `files` as the queue. `files` must not be empty.
pub fn spawn(target: Target, files: Vec<QueueItem>, http: Http, cfg: SessionConfig) -> Session {
    match target.protocol {
        Protocol::Cast => spawn_with::<CastBackend>(target, files, http, cfg),
        Protocol::Fcast => spawn_with::<FCastBackend>(target, files, http, cfg),
    }
}

pub fn spawn_with<B: Backend>(
    target: Target,
    files: Vec<QueueItem>,
    http: Http,
    cfg: SessionConfig,
) -> Session {
    let (actor, session) = actor::<B>(target, files, http, cfg);
    tokio::spawn(actor.run());
    session
}

fn actor<B: Backend>(
    target: Target,
    files: Vec<QueueItem>,
    http: Http,
    cfg: SessionConfig,
) -> (Actor<B>, Session) {
    let (cmd_tx, cmds) = mpsc::channel(16);
    let (err_tx, errors) = mpsc::channel(16);
    let queue = Queue::new(files);
    let (state_tx, state) = watch::channel(SessionState {
        state: State::start().0,
        end: None,
        queue: queue.items().to_vec(),
        current: queue.current_index(),
        position: 0.0,
        duration: None,
        error: None,
        inhibit: false,
        transcode: false,
        text_tracks: Vec::new(),
    });
    let actor = Actor::<B> {
        cmds: Some(cmds),
        deferred: VecDeque::new(),
        target,
        cfg,
        http,
        lease: None,
        published: None,
        hls: None,
        offset: 0.0,
        seek_to: None,
        pause_after_load: false,
        paused_since: None,
        end: None,
        image: false,
        show: None,
        alone_until: 0,
        image_deadline: None,
        load_sent: None,
        ahead: None,
        fetch_deadline: None,
        buffering: None,
        stall_deadline: None,
        tracks: Vec::new(),
        track_on: None,
        track_item: None,
        vtt: None,
        state: State::start().0,
        queue,
        backend: None,
        connecting: None,
        connected: (0, Instant::now()),
        position: 0.0,
        play_position: 0.0,
        play_before: 0.0,
        device_error: None,
        errors_logged: 0,
        web_fail: None,
        duration: None,
        error: None,
        reason: None,
        tool_missing: false,
        no_sandbox: false,
        fetch_blocked: false,
        inhibit: false,
        pause_deadline: None,
        pending: VecDeque::new(),
        stop_media: false,
        tx: state_tx,
        err_tx,
    };
    let session = Session {
        commands: cmd_tx,
        state,
        errors,
    };
    (actor, session)
}

/// Device and error text for a log line or `ErrorInfo.reason`: no control characters, no token (B4, §8.2).
/// A receiver text that names no cause: the receiver says only "Internal", or gives no reason. For a web item, the
/// failure of the relay then tells more.
fn no_cause(text: &str) -> bool {
    matches!(
        text.rsplit(": ").next(),
        Some("Internal" | "no reason given")
    )
}

fn clean(e: impl std::fmt::Display) -> String {
    sanitize_device_text(&e.to_string())
}

/// ARCHITECTURE.md §8.2: no full path in a log line. Each word with a `/` that is not a URL keeps only the part
/// after the last `/`. A URL token is already `<token>` (`clean`).
pub(crate) fn no_paths(text: &str) -> String {
    let words = text.split(' ').map(|w| match w.rsplit_once('/') {
        Some((_, name)) if !w.contains("://") => name,
        _ => w,
    });
    clean(words.collect::<Vec<_>>().join(" "))
}

type Connecting<B> = Pin<Box<dyn Future<Output = Result<B, CastError>> + Send>>;

enum Wake<B> {
    Connected(Result<B, CastError>),
    Backend(Option<BackendEvent>),
    Command(Option<SessionCommand>),
    PauseTimer,
    /// The image time of REQ-CST-022 is over.
    ImageTimer,
    /// The fetch time of REQ-NET-011 is over.
    FetchTimer,
    /// REQ-CST-008: check for a stalled session.
    StallTimer,
    /// A picture of the slideshow cannot be read: its place and the reason. `None`: no more come.
    Picture(Option<(usize, String)>),
    /// ffmpeg ended: `true` for a success.
    Ffmpeg(bool),
}

struct Actor<B> {
    /// `None` only while `load` reads it.
    cmds: Option<mpsc::Receiver<SessionCommand>>,
    /// Commands that came during a load. They run after it.
    deferred: VecDeque<SessionCommand>,
    target: Target,
    cfg: SessionConfig,
    http: Http,
    /// Opened when the session starts. Dropping it revokes all items and can close the port (REQ-NET-001).
    lease: Option<HttpSession>,
    /// The item the device can fetch now. Only this one (REQ-NET-003).
    published: Option<HttpItem>,
    /// The transcode of the published item. Dropping it ends ffmpeg and deletes its folder (REQ-MED-011).
    hls: Option<Hls>,
    /// Seconds of the item before the start of the transcode. The device reports positions from that start.
    offset: f64,
    /// A seek in a transcode: the next `LoadCurrent` starts a new transcode at this position (REQ-MED-011).
    seek_to: Option<f64>,
    /// Pause when the item that a seek loaded plays.
    pause_after_load: bool,
    /// When the session went to `Paused`.
    paused_since: Option<Instant>,
    /// The reason of the first terminal state ([`SessionState::end`]).
    end: Option<&'static str>,
    /// The current item is an image (REQ-CST-022). The device status does not move its state.
    image: bool,
    /// The slideshow in the published stream. To the state machine it is a video.
    show: Option<Slides>,
    /// The queue items before this index are pictures of a slideshow that failed before it showed. They go one by one, so
    /// that each of them does not start a new slideshow that fails.
    alone_until: usize,
    /// The end of the image time. It runs only in `Playing`, and starts again after a pause.
    image_deadline: Option<Instant>,
    /// When the LOAD of the current item went to the device. `None` before it, and for a YouTube video.
    load_sent: Option<Instant>,
    /// The next item when it is an image: its path, and the task that converts it ([`sources::ahead`]) while the
    /// current image shows. The drop of the set ends the task.
    ahead: Option<(PathBuf, JoinSet<Option<sources::Ready>>)>,
    /// REQ-NET-011: the device must connect to the HTTP server before this time.
    fetch_deadline: Option<Instant>,
    /// REQ-CST-008: the device reports BUFFERING at this position since this time.
    buffering: Option<(Instant, f64)>,
    stall_deadline: Option<Instant>,
    /// The text tracks of the current item (REQ-MED-020).
    tracks: Vec<subs::Track>,
    /// The selected text track, by its source: the ID can change in a new list. A new item starts with none.
    track_on: Option<subs::Source>,
    /// The queue place and path of the item that `track_on` belongs to.
    track_item: Option<(Option<usize>, PathBuf)>,
    /// The published WebVTT of the selected track.
    vtt: Option<HttpItem>,
    state: State,
    queue: Queue<QueueItem>,
    backend: Option<B>,
    connecting: Option<Connecting<B>>,
    /// The reconnect attempt that made the connection (0: the first connect), and its time.
    connected: (u8, Instant),
    position: f64,
    /// The position of the last status that was not IDLE: an IDLE status can say 0.
    play_position: f64,
    /// `play_position` before the last status that was not IDLE.
    play_before: f64,
    /// The last device error of the current item, for the text of `ItemStopped`.
    device_error: Option<String>,
    /// The device errors of the current item in the log at info, at most [`MAX_ERRORS_LOGGED`].
    errors_logged: u8,
    /// The last failure of the relay of a web item: it names the web server, where the receiver says only
    /// "Internal" (sjurygg2go).
    web_fail: Option<crate::webrelay::LastFail>,
    duration: Option<f64>,
    error: Option<ErrorInfo>,
    /// The reason for the next `ShowError`.
    reason: Option<String>,
    /// The next `ShowError(ItemFailed)` is `FfmpegMissing` (REQ-MED-014).
    tool_missing: bool,
    /// The next `ShowError(ItemFailed)` is `SandboxMissing` (REQ-ARC-007).
    no_sandbox: bool,
    /// The next `ShowError(ItemFailed)` is `FetchBlocked` (REQ-NET-011).
    fetch_blocked: bool,
    inhibit: bool,
    pause_deadline: Option<Instant>,
    /// Events that effects caused. They run before the next command or device event.
    pending: VecDeque<Event>,
    /// The user stopped: send STOP to the device before the connection closes.
    stop_media: bool,
    tx: watch::Sender<SessionState>,
    err_tx: mpsc::Sender<ErrorInfo>,
}

impl<B: Backend> Actor<B> {
    async fn run(mut self) {
        // The receiver can fetch nothing without the server: fail once, not on each item.
        match self.http.open(self.target.addr.ip()).await {
            Ok(l) => self.lease = Some(l),
            Err(e) => {
                self.state = State::Failed;
                self.show_error(ErrorInfo {
                    kind: SessionError::ConnectFailed,
                    item: None,
                    reason: clean(format!("could not start the HTTP server: {e}")),
                });
                self.publish();
                return;
            }
        }
        let (_, fx) = State::start();
        self.effects(fx).await;
        while !self.state.is_terminal() {
            if let Some(e) = self.pending.pop_front() {
                self.apply(e).await;
                continue;
            }
            if let Some(c) = self.deferred.pop_front() {
                self.on_command(c).await;
                continue;
            }
            self.prepare_next();
            self.publish();
            let wake = {
                let Self {
                    cmds,
                    connecting,
                    backend,
                    pause_deadline,
                    image_deadline,
                    fetch_deadline,
                    stall_deadline,
                    hls,
                    show,
                    ..
                } = &mut self;
                let failed = show.as_mut().and_then(|s| s.failed.as_mut());
                tokio::select! {
                    r = async { match connecting.as_mut() { Some(f) => f.await, None => pending().await } } =>
                        Wake::Connected(r),
                    e = async { match backend.as_mut() { Some(b) => b.next_event().await, None => pending().await } } =>
                        Wake::Backend(e),
                    c = async { match cmds.as_mut() { Some(c) => c.recv().await, None => pending().await } } =>
                        Wake::Command(c),
                    () = async { match *pause_deadline { Some(d) => sleep_until(d).await, None => pending().await } } =>
                        Wake::PauseTimer,
                    () = async { match *image_deadline { Some(d) => sleep_until(d).await, None => pending().await } } =>
                        Wake::ImageTimer,
                    () = async { match *fetch_deadline { Some(d) => sleep_until(d).await, None => pending().await } } =>
                        Wake::FetchTimer,
                    () = async { match *stall_deadline { Some(d) => sleep_until(d).await, None => pending().await } } =>
                        Wake::StallTimer,
                    p = async { match failed { Some(f) => f.recv().await, None => pending().await } } =>
                        Wake::Picture(p),
                    ok = async { match hls.as_mut() { Some(h) => h.ended().await, None => pending().await } } =>
                        Wake::Ffmpeg(ok),
                }
            };
            match wake {
                Wake::Connected(r) => self.on_connected(r),
                Wake::Backend(e) => self.on_backend(e),
                Wake::Command(Some(c)) => self.on_command(c.taken()).await,
                // Every handle is gone: nobody can stop the session later.
                Wake::Command(None) => {
                    self.stop_media = true;
                    self.apply(Event::Stop).await;
                }
                Wake::PauseTimer => {
                    self.pause_deadline = None;
                    self.pending.push_back(Event::PauseTimeout);
                }
                Wake::ImageTimer => {
                    self.image_deadline = self.image_still_shows();
                    if self.image_deadline.is_some() {
                        continue;
                    }
                    let has_next = self.queue.has_next();
                    // The last image ends the queue: the device stops showing it.
                    self.stop_media |= !has_next;
                    self.pending.push_back(Event::ItemEnded { has_next });
                }
                Wake::FetchTimer => {
                    self.fetch_deadline = None;
                    if let Some(l) = self.lease.as_ref().filter(|l| !l.reached()) {
                        let addr = l.addr().to_string();
                        self.show_error(ErrorInfo {
                            kind: SessionError::FetchBlocked,
                            item: None,
                            reason: addr,
                        });
                    }
                }
                Wake::StallTimer => {
                    self.stall_deadline = None;
                    let last = self
                        .lease
                        .as_ref()
                        .map_or(Instant::now(), |l| l.last_data());
                    let limit = self.cfg.stall_limit;
                    match self
                        .buffering
                        .map(|(t, _)| stall_check(t, last, limit, Instant::now()))
                    {
                        Some(None) => {
                            tracing::warn!(
                                "the device buffered for {} s and read no data: the session stops (REQ-CST-008)",
                                limit.as_secs()
                            );
                            // As a Stop from sjurygg: the device app stops too.
                            self.deferred.push_back(SessionCommand::Stop);
                        }
                        Some(next) => self.stall_deadline = next,
                        None => {}
                    }
                }
                Wake::Picture(Some((place, why))) => self.on_failed_picture(place, why),
                Wake::Picture(None) => {
                    if let Some(s) = &mut self.show {
                        s.failed = None;
                    }
                }
                // A success: the playlist is complete, and the device plays it to the end.
                Wake::Ffmpeg(true) => {}
                Wake::Ffmpeg(false) => self.on_ffmpeg_failed().await,
            }
        }
        // A send fails from now on. Commands still in the queue are dropped, and with them their `ack`.
        if let Some(c) = self.cmds.as_mut() {
            c.close();
        }
        self.connecting = None;
        if let Some(mut b) = self.backend.take() {
            if self.stop_media
                && let Err(e) = b.stop().await
            {
                tracing::info!("stop on the device failed: {}", clean(e));
            }
            b.close().await;
        }
        self.published = None;
        self.hls = None;
        self.lease = None;
        self.inhibit = false;
        self.publish();
    }

    /// Starts the work on the next item while an image shows. The work for an item that is no longer the next one ends.
    fn prepare_next(&mut self) {
        let shows = matches!(self.state, State::Playing | State::Paused { .. });
        if !self.image || !shows {
            return;
        }
        let next = self.queue.current_index().map(|i| i + 1);
        let Some(q) = next
            .and_then(|i| self.queue.items().get(i))
            .filter(|q| q.web.is_none())
        else {
            self.ahead = None;
            return;
        };
        if self.ahead.as_ref().is_some_and(|(p, _)| *p == q.path) {
            return;
        }
        let (path, cfg) = (q.path.clone(), self.cfg.clone());
        let mut task = JoinSet::new();
        task.spawn(async move { sources::ahead(&path, &cfg).await });
        self.ahead = Some((q.path.clone(), task));
    }

    /// REQ-CST-022, at the end of the image time: the new end when the device read data of the image after the time
    /// started, else `None`. No receiver reports that an image shows: FCast v2 and v3 send nothing after the load.
    /// Each receiver is black until it has the whole file, so the time counts from the last data that the HTTP
    /// server sent. A device that reads nothing, or never stops reading, does not hold the queue.
    fn image_still_shows(&self) -> Option<Instant> {
        let since = self.load_sent?;
        let time = self.cfg.image_advance.timer_seconds()?;
        let last = self.lease.as_ref()?.last_data();
        if last < since {
            tracing::info!("the device did not read the picture");
        }
        let end = image_end(since, last, Duration::from_secs(u64::from(time)));
        (end > Instant::now()).then_some(end)
    }

    fn publish(&self) {
        let now = SessionState {
            state: self.state,
            end: self.end,
            queue: self.queue.items().to_vec(),
            current: self.queue.current_index(),
            // A slideshow has no time line for a client, as a single picture.
            position: if self.show.is_some() {
                0.0
            } else {
                self.position
            },
            duration: self.duration.filter(|_| self.show.is_none()),
            error: self.error.clone(),
            inhibit: self.inhibit,
            transcode: self.hls.is_some() && self.show.is_none(),
            text_tracks: self
                .tracks
                .iter()
                .map(|t| (t.id, t.label.clone()))
                .collect(),
        };
        self.tx.send_if_modified(|s| {
            let changed = *s != now;
            *s = now;
            changed
        });
    }

    async fn apply(&mut self, e: Event) {
        let (next, fx) = match self.state.on(e) {
            Ok(t) => t,
            Err(err) => {
                tracing::debug!("session ignores: {err}");
                return;
            }
        };
        let paused = |s: State| matches!(s, State::Paused { .. });
        if !paused(next) {
            self.paused_since = None;
        } else if !paused(self.state) {
            self.paused_since = Some(Instant::now());
        }
        let before = std::mem::replace(&mut self.state, next);
        if next.is_terminal() && self.end.is_none() {
            self.end = Some(match e {
                // The last item failed: the user left the item error, or the device ended it.
                Event::ItemEnded { .. } if before == State::ItemError => "item_failed",
                Event::ItemEnded { .. } => "finished",
                Event::ConnectFailed => "connect_failed",
                Event::ReconnectFailed | Event::ConnectionLost { .. } => "device_lost",
                _ => "stopped",
            });
        }
        // REQ-NET-011: a lost connection is not a blocked port. A reload after the reconnect starts a new timer.
        if matches!(
            next,
            State::Connecting { .. } | State::Reconnecting { .. } | State::ItemError
        ) || next.is_terminal()
        {
            self.fetch_deadline = None;
        }
        // REQ-CST-008: no device, no stall. The device reports its state again after the reconnect.
        if matches!(next, State::Connecting { .. } | State::Reconnecting { .. })
            || next.is_terminal()
        {
            (self.buffering, self.stall_deadline) = (None, None);
        }
        // REQ-CST-022: the image time runs while the image shows.
        if next != State::Playing {
            self.image_deadline = None;
        } else if self.image && self.image_deadline.is_none() {
            self.image_deadline = self
                .cfg
                .image_advance
                .timer_seconds()
                .map(|n| Instant::now() + Duration::from_secs(u64::from(n)));
        }
        if matches!(e, Event::ConnectionLost { .. })
            && let Some(mut b) = self.backend.take()
        {
            b.close().await;
        }
        self.effects(fx).await;
        // REQ-CST-004: the error ends the item. The queue goes on.
        if next == State::ItemError {
            let has_next = self.queue.has_next();
            self.pending.push_back(Event::ItemEnded { has_next });
        }
        self.publish();
    }

    async fn effects(&mut self, fx: Vec<Effect>) {
        for f in fx {
            match f {
                Effect::Connect { attempt } => {
                    let delay = if attempt > 1 {
                        self.cfg.retry_delay
                    } else {
                        Duration::ZERO
                    };
                    self.start_connect(delay);
                }
                Effect::Reconnect { .. } => self.start_connect(self.cfg.retry_delay),
                Effect::LoadCurrent => {
                    let at = self.seek_to.take().unwrap_or(0.0);
                    self.load(at).await;
                }
                Effect::LoadNext => {
                    self.pause_after_load = false;
                    self.queue.go_next();
                    self.load(0.0).await;
                }
                Effect::ReloadAtPosition => {
                    // The position is the one of the stream: the same show loads again.
                    if let Some(s) = &self.show {
                        self.queue.set_current(s.first);
                        self.alone_until = 0;
                    }
                    self.load(self.position).await;
                }
                Effect::HoldInhibit => self.inhibit = true,
                Effect::ReleaseInhibit => self.inhibit = false,
                Effect::StartPauseTimer => {
                    let wait = Duration::from_secs(u64::from(PAUSE_INHIBIT_MINUTES) * 60);
                    self.pause_deadline = Some(Instant::now() + wait);
                }
                Effect::CancelPauseTimer => self.pause_deadline = None,
                Effect::ShowError(kind) => {
                    let kind = match kind {
                        SessionError::ItemFailed if std::mem::take(&mut self.tool_missing) => {
                            SessionError::FfmpegMissing
                        }
                        SessionError::ItemFailed if std::mem::take(&mut self.no_sandbox) => {
                            SessionError::SandboxMissing
                        }
                        SessionError::ItemFailed if std::mem::take(&mut self.fetch_blocked) => {
                            SessionError::FetchBlocked
                        }
                        SessionError::ItemFailed => {
                            // Only a web item has a relay failure. It replaces a receiver text that names no
                            // cause ("Internal"), not a real one such as MEDIA_DECODE.
                            if self.reason.as_deref().is_none_or(no_cause)
                                && let Some(t) = self.web_fail_text()
                            {
                                self.reason = Some(t);
                            }
                            SessionError::ItemFailed
                        }
                        SessionError::ConnectFailed if self.cfg.key_changed.is_some() => {
                            tracing::info!(
                                "the receiver has a new key: {}",
                                self.reason.as_deref().unwrap_or_default()
                            );
                            self.reason = self.cfg.key_changed.clone();
                            SessionError::KeyChanged
                        }
                        k => k,
                    };
                    let e = ErrorInfo {
                        kind,
                        item: matches!(
                            kind,
                            SessionError::ItemFailed
                                | SessionError::FfmpegMissing
                                | SessionError::SandboxMissing
                        )
                        .then(|| self.queue.current_index())
                        .flatten(),
                        reason: self.reason.take().unwrap_or_default(),
                    };
                    self.show_error(e);
                }
            }
        }
    }

    /// The error event is dropped when nobody reads fast enough: the watch still has it.
    /// Sends the `Error` signal and logs it once (the CLI does not show the signal).
    fn show_error(&mut self, e: ErrorInfo) {
        let title = e
            .item
            .and_then(|i| self.queue.items().get(i))
            .map(|q| q.title.as_str());
        tracing::info!("{:?} {:?}: {}", e.kind, title, no_paths(&e.reason));
        let _ = self.err_tx.try_send(e.clone());
        self.error = Some(e);
    }

    fn start_connect(&mut self, delay: Duration) {
        let (target, cfg) = (self.target.clone(), self.cfg.cast.clone());
        self.connecting = Some(Box::pin(async move {
            sleep(delay).await;
            B::connect(&target, &cfg).await
        }));
    }

    fn on_connected(&mut self, r: Result<B, CastError>) {
        self.connecting = None;
        let again = matches!(self.state, State::Reconnecting { .. });
        let e = match r {
            Ok(b) => {
                self.backend = Some(b);
                let attempt = match self.state {
                    State::Reconnecting { attempt } => attempt,
                    _ => 0,
                };
                self.connected = (attempt, Instant::now());
                if again {
                    Event::Reconnected
                } else {
                    Event::Connected
                }
            }
            Err(e) => {
                let e = clean(e);
                tracing::info!("connect to the device failed: {e}");
                self.reason = Some(e);
                if again {
                    Event::ReconnectFailed
                } else {
                    Event::ConnectFailed
                }
            }
        };
        self.pending.push_back(e);
    }

    /// The event of a lost connection. The attempts start again at 1 only after a connection that lasted
    /// `cfg.steady`: each reconnect loads the item again, with a new probe and a new transcode.
    fn connection_lost(&mut self) -> Event {
        let (attempt, since) = self.connected;
        if since.elapsed() >= self.cfg.steady {
            return Event::ConnectionLost { attempt: 1 };
        }
        if attempt >= MAX_ATTEMPTS {
            self.reason = Some("the connection closed again after each reconnect".into());
        }
        Event::ConnectionLost {
            attempt: attempt + 1,
        }
    }

    /// The last failure of the relay of the web item, when there is one. Only for a web item.
    fn web_fail_text(&self) -> Option<String> {
        self.web_fail
            .as_ref()
            .and_then(|f| f.lock().unwrap_or_else(PoisonError::into_inner).clone())
    }

    async fn load(&mut self, start: f64) {
        self.position = start;
        (self.play_position, self.play_before, self.device_error) = (start, start, None);
        self.errors_logged = 0;
        self.web_fail = None;
        self.duration = None;
        (self.buffering, self.stall_deadline) = (None, None);
        if let Some(l) = &self.lease {
            for p in [self.published.take(), self.vtt.take()]
                .into_iter()
                .flatten()
            {
                l.revoke(&p);
            }
        }
        // The old track list stays until the new one replaces it.
        self.hls = None;
        self.offset = 0.0;
        self.seek_to = None;
        self.image = false;
        self.show = None;
        self.image_deadline = None;
        self.fetch_deadline = None;
        self.load_sent = None;
        // REQ-WEB-050: the device gets a YouTube video from YouTube, never from the HTTP server of sjurygg.
        let youtube = self
            .queue
            .current()
            .and_then(|q| q.web.as_ref())
            .is_some_and(|w| w.youtube.is_some());
        // Commands still get through while the file is probed and the device loads it (Stop at once).
        let Some(mut cmds) = self.cmds.take() else {
            return;
        };
        let mut later = VecDeque::new();
        // When the last Next came before the end of the load. It runs after the load.
        let mut next = None;
        let r = {
            let load = self.try_load(start);
            tokio::pin!(load);
            loop {
                tokio::select! {
                    r = &mut load => break Some(r),
                    c = cmds.recv() => match c {
                        Some(SessionCommand::Stop) | None => break None,
                        Some(c) => {
                            if matches!(c, SessionCommand::Next) {
                                next = Some(Instant::now());
                            }
                            later.push_back(c.taken());
                        }
                    },
                }
            }
        };
        self.cmds = Some(cmds);
        self.deferred.extend(later);
        if let (Some(sent), Some(l)) = (self.load_sent, &self.lease)
            && (r.is_none() || next.is_some_and(|n| n >= sent))
        {
            let yes = |b: bool| if b { "yes" } else { "no" };
            tracing::info!(
                "{} came while the device did not answer the LOAD. The LOAD waited {:.1} s. The device connected to \
                 the HTTP server in this session: {}. It read data of this item: {}",
                if r.is_none() { "a Stop" } else { "a Next" },
                sent.elapsed().as_secs_f64(),
                yes(l.reached()),
                yes(l.last_data() >= sent),
            );
        }
        let Some(r) = r else {
            // The load is dropped: ffprobe is killed, the device request is not awaited. Its URLs end now.
            if let Some(l) = &self.lease {
                for p in [self.published.take(), self.vtt.take()]
                    .into_iter()
                    .flatten()
                {
                    l.revoke(&p);
                }
            }
            self.stop_media = true;
            self.pending.push_front(Event::Stop);
            return;
        };
        // REQ-NET-011: after a load, the device must connect. After one connection the port is open: no more checks.
        if r.is_ok() && !youtube && self.lease.as_ref().is_some_and(|l| !l.reached()) {
            self.fetch_deadline = Some(Instant::now() + self.cfg.fetch_wait);
        }
        match r {
            // The state does not wait for a device status: what each device reports for an image differs.
            // `image_still_shows` corrects the image time.
            Ok(()) if self.image => self.pending.push_back(Event::MediaPlaying),
            Ok(()) => {}
            // The connection is gone, not the item.
            Err(Err(CastError::Closed | CastError::Io(_))) => {
                let e = self.connection_lost();
                self.pending.push_back(e);
            }
            Err(why) => {
                // REQ-NET-011 on Google Cast: the receiver answers the LOAD only after its fetch. With the port
                // blocked, the answer is LOAD_FAILED or none, and the timer of the Ok path never runs. When the
                // device never connected, the probable cause is the firewall: the item error becomes
                // `FetchBlocked`, not "the TV cannot play this format". The state goes to ItemError as for any
                // failed item, so the queue goes on.
                let blocked = (!youtube
                    && matches!(why, Err(CastError::LoadFailed(_) | CastError::Timeout)))
                .then(|| {
                    self.lease
                        .as_ref()
                        .filter(|l| !l.reached())
                        .map(|l| l.addr())
                })
                .flatten();
                let why = clean(why.unwrap_or_else(|e| e.to_string()));
                self.reason = Some(match blocked {
                    Some(addr) => {
                        tracing::info!("load failed without a fetch: {why}");
                        self.fetch_blocked = true;
                        addr.to_string()
                    }
                    None => why,
                });
                self.pending.push_back(Event::LoadError);
            }
        }
    }

    /// `Err(Ok(text))` is an item problem, `Err(Err(e))` a device answer.
    async fn try_load(&mut self, start: f64) -> Result<(), Result<String, CastError>> {
        let ahead = self.ahead.take();
        self.tool_missing = false;
        self.no_sandbox = false;
        self.fetch_blocked = false;
        let path = self
            .queue
            .current()
            .cloned()
            .ok_or_else(|| Ok("the queue is empty".to_owned()))?;
        let QueueItem { path, title, web } = path;
        if let Some(web) = web {
            return self.load_web(web, title, start).await;
        }
        if let Some(n) = self.cfg.image_advance.timer_seconds()
            && self.load_show(n, start).await?
        {
            return Ok(());
        }
        let lease = self
            .lease
            .as_ref()
            .ok_or_else(|| Ok("the HTTP server is closed".to_owned()))?;
        // The work for another item is dropped: the queue changed.
        let ahead = match ahead {
            Some((p, mut task)) if p == path => {
                task.join_next().await.and_then(Result::ok).flatten()
            }
            _ => None,
        };
        let prepared = match sources::prepare(&path, lease, &self.cfg, start, ahead).await {
            Ok(p) => p,
            Err(e) => {
                self.tracks.clear();
                self.tool_missing = matches!(e, sources::PrepareError::ToolMissing(_));
                self.no_sandbox = matches!(e, sources::PrepareError::NoSandbox(_));
                return Err(Ok(e.to_string()));
            }
        };
        // The session owns the URLs from here on: a dropped load revokes them.
        let url = prepared.item.url.clone();
        self.published = Some(prepared.item);
        self.hls = prepared.hls;
        // REQ-MED-020: a new item starts with subtitles off. A new load of the same item keeps the selection.
        let place = (self.queue.current_index(), path);
        if self.track_item.as_ref() != Some(&place) {
            self.track_on = None;
            self.track_item = Some(place);
        }
        // The selection is found again by its source; if it is gone, subtitles are off.
        let selected = self
            .track_on
            .as_ref()
            .and_then(|k| prepared.tracks.iter().find(|t| &t.source == k));
        self.track_on = selected.map(|t| t.source.clone());
        let mut text_track = None;
        if let Some(t) = selected {
            match subs::to_webvtt(t, &prepared.media, prepared.demuxer, &self.cfg.tools.ffmpeg)
                .await
            {
                Ok(vtt) => {
                    let p = lease
                        .publish(vtt, "text/vtt")
                        .map_err(|e| Ok(format!("could not publish the subtitle: {e}")))?;
                    text_track = Some(TextTrack {
                        id: t.id,
                        url: p.url.clone(),
                        label: t.label.clone(),
                        language: t.language.clone(),
                    });
                    self.vtt = Some(p);
                }
                // The item plays without the track. ponytail: the log only; a client message needs an error
                // code that is not in the interface yet.
                Err(e) => {
                    tracing::warn!("text track {} failed: {}", t.id, clean(e));
                    self.track_on = None;
                }
            }
        }
        self.tracks = prepared.tracks;
        // A live transcode starts at `start`: the device plays it from its own 0 s. A VOD transcode has the time line
        // of the item.
        let transcoded = self.hls.as_ref().is_some_and(|h| h.vod().is_none());
        let item = PlayItem {
            url,
            mime: prepared.mime.to_owned(),
            title: Some(title),
            start: if transcoded { 0.0 } else { start },
            text_track,
        };
        self.image = prepared.image;
        self.duration = prepared.duration;
        self.offset = if transcoded { start } else { 0.0 };
        self.load_sent = Some(Instant::now());
        let b = self.backend.as_mut().ok_or(Err(CastError::Closed))?;
        b.load(&item).await.map_err(Err)
    }

    /// REQ-CST-023: the pictures from the current item on as one stream, from `start` seconds on. `false`: the current
    /// item is not the first of two or more pictures.
    async fn load_show(
        &mut self,
        period: u32,
        start: f64,
    ) -> Result<bool, Result<String, CastError>> {
        let (Some(first), Some(lease)) = (self.queue.current_index(), &self.lease) else {
            return Ok(false);
        };
        if first < self.alone_until {
            return Ok(false);
        }
        let paths = self.queue.items()[first..]
            .iter()
            .take_while(|q| q.web.is_none())
            .take(crate::transcode::show_limit(period))
            .map(|q| q.path.clone())
            .collect();
        let show = sources::prepare_show(paths, period, lease, &self.cfg, start).await;
        let p = match show {
            Ok(Some(p)) => p,
            Ok(None) => return Ok(false),
            Err((count, e)) => {
                tracing::warn!("no slideshow, the pictures go one by one: {e}");
                self.alone_until = first + count;
                return Ok(false);
            }
        };
        // Until it plays.
        self.alone_until = first + p.count;
        let item = PlayItem {
            url: p.item.url.clone(),
            mime: "application/vnd.apple.mpegurl".to_owned(),
            // The device gets one title for the whole stream, and it is wrong from the second picture on.
            title: None,
            start,
            text_track: None,
        };
        self.published = Some(p.item);
        self.hls = Some(p.hls);
        self.tracks.clear();
        let show = Slides {
            first,
            count: p.count,
            period,
            failed: Some(p.failed),
            bad: BTreeSet::new(),
            target: None,
        };
        self.duration = Some(show.start(p.count));
        self.queue.set_current(first + show.place(start));
        self.show = Some(show);
        self.load_sent = Some(Instant::now());
        let b = self.backend.as_mut().ok_or(Err(CastError::Closed))?;
        b.load(&item).await.map_err(Err)?;
        Ok(true)
    }

    /// A picture of the slideshow cannot be read. The stream goes on with the picture before it. The error can come later
    /// than the place, so the current item can change here.
    fn on_failed_picture(&mut self, place: usize, why: String) {
        let Some(s) = &mut self.show else { return };
        s.bad.insert(place);
        let now = s.target.map_or_else(|| s.place(self.position), |t| t.0);
        self.queue.set_current(s.first + s.shown(now));
        let item = Some(s.first + place);
        self.show_error(ErrorInfo {
            kind: SessionError::ItemFailed,
            item,
            reason: clean(why),
        });
        self.publish();
    }

    /// Next or Previous: to the adjacent picture in the running slideshow, else the load of the adjacent item.
    async fn step(&mut self, next: bool) -> Result<(), CastError> {
        self.alone_until = 0;
        let runs = matches!(
            self.state,
            State::Playing | State::Paused { .. } | State::Buffering
        );
        let place = |s: &Slides| {
            let at = self.queue.current_index()?.checked_sub(s.first)?;
            s.adjacent(at, next).filter(|_| runs)
        };
        if let Some(s) = &mut self.show
            && let Some(to) = place(s)
            && let Some(b) = self.backend.as_mut()
        {
            let at = s.start(to);
            b.seek(at).await?;
            s.target = Some((to, Instant::now() + TARGET_LIMIT));
            self.queue.set_current(s.first + to);
            self.position = at;
            return Ok(());
        }
        // The end of the slideshow: the failed pictures there are no items to go to.
        if let Some(s) = self.show.as_ref().filter(|_| runs) {
            let edge = if next { s.first + s.count - 1 } else { s.first };
            let more = if next {
                edge + 1 < self.queue.items().len()
            } else {
                edge > 0
            };
            if !more {
                return Ok(());
            }
            self.queue.set_current(edge);
        }
        let moved = if next {
            self.queue.go_next()
        } else {
            self.queue.go_previous()
        };
        if moved.is_some() {
            self.jump().await;
        }
        Ok(())
    }

    /// REQ-WEB-010: a web video plays through the relay of the daemon. The receiver gets only the token URL; no
    /// probe and no `ffmpeg` run.
    async fn load_web(
        &mut self,
        web: Arc<WebItem>,
        title: String,
        start: f64,
    ) -> Result<(), Result<String, CastError>> {
        // The start of the call for the first load; the position of the device for a reload.
        let at = if start > 0.0 {
            start
        } else {
            web.start.unwrap_or(0.0)
        };
        if let Some(video) = &web.youtube {
            return self.load_youtube(video, at).await;
        }
        let fetcher = match self.cfg.web.clone() {
            Some(f) => f,
            None => crate::webfetch::shared().map_err(|e| Ok(e.to_string()))?,
        };
        let lease = self
            .lease
            .as_ref()
            .ok_or_else(|| Ok("the HTTP server is closed".to_owned()))?;
        let relay = crate::webrelay::Relay::new(web, fetcher);
        let mime = relay.mime();
        self.web_fail = Some(relay.last_fail());
        let published = lease
            .publish_web(relay)
            .map_err(|e| Ok(format!("could not publish the item: {e}")))?;
        let item = PlayItem {
            url: published.url.clone(),
            mime,
            title: Some(title),
            start: at,
            text_track: None,
        };
        self.published = Some(published);
        self.hls = None;
        self.tracks.clear();
        self.image = false;
        self.duration = None;
        self.offset = 0.0;
        self.load_sent = Some(Instant::now());
        let b = self.backend.as_mut().ok_or(Err(CastError::Closed))?;
        b.load(&item).await.map_err(Err)
    }

    /// REQ-WEB-050: the YouTube app of the device plays `video` from `at` seconds. A failure of the lounge interface
    /// is the item error [`crate::youtube::UNAVAILABLE`]; the log has the step.
    async fn load_youtube(
        &mut self,
        video: &str,
        at: f64,
    ) -> Result<(), Result<String, CastError>> {
        (
            self.published,
            self.hls,
            self.image,
            self.duration,
            self.offset,
        ) = (None, None, false, None, 0.0);
        self.tracks.clear();
        #[cfg(test)]
        let lounge = self.cfg.lounge.clone();
        #[cfg(not(test))]
        let lounge = None;
        let lounge = match lounge {
            Some(l) => l,
            None => Arc::new(crate::youtube::Lounge::production().map_err(Ok)?),
        };
        let b = self.backend.as_mut().ok_or(Err(CastError::Closed))?;
        let steps = async {
            let screen = b.youtube_screen().await.map_err(Err)?;
            lounge.play(&screen, video, at).await.map_err(|why| {
                tracing::info!("YouTube lounge failed: {why}");
                Ok(crate::youtube::UNAVAILABLE.to_owned())
            })
        };
        tokio::time::timeout(crate::youtube::DEADLINE, steps)
            .await
            .unwrap_or_else(|_| {
                tracing::info!(
                    "YouTube: the app and the lounge did not answer in {} s",
                    crate::youtube::DEADLINE.as_secs()
                );
                Err(Ok(crate::youtube::UNAVAILABLE.to_owned()))
            })
    }

    fn on_backend(&mut self, e: Option<BackendEvent>) {
        use State as S;
        // The next item is the one after the show, also when the last status was before its last picture.
        if let (Some(s), Some(BackendEvent::Ended(IdleReason::Finished))) = (&self.show, &e) {
            self.queue.set_current(s.first + s.count - 1);
        }
        let has_next = self.queue.has_next();
        // fcastend: an FCast playback error during the item ends it as a Cast IDLE ERROR does. While the item loads,
        // and when no item plays, it stays a device error.
        let e = match e {
            Some(BackendEvent::Failed(why))
                if matches!(self.state, S::Playing | S::Paused { .. } | S::Buffering) =>
            {
                self.device_error = Some(clean(why));
                Some(BackendEvent::Ended(IdleReason::Error))
            }
            e => e,
        };
        let e = match e {
            // An image has no position, and only the timer or the user ends it. A device error still counts.
            Some(BackendEvent::Status { .. } | BackendEvent::Ended(IdleReason::Finished))
                if self.image =>
            {
                None
            }
            Some(BackendEvent::Status {
                state,
                position,
                duration,
            }) => {
                // REQ-CST-008: only BUFFERING at one position counts; any other state, or a new position, ends it.
                if state != PlayerState::Buffering {
                    (self.buffering, self.stall_deadline) = (None, None);
                } else if self.buffering.is_none_or(|(_, p)| p != position) {
                    let now = Instant::now();
                    self.buffering = Some((now, position));
                    self.stall_deadline = Some(now + self.cfg.stall_limit);
                }
                self.position = self.offset + position;
                // An IDLE status can say 0.
                if state != PlayerState::Idle
                    && let Some(i) = self
                        .show
                        .as_mut()
                        .and_then(|s| s.index_at(position, Instant::now()))
                {
                    self.queue.set_current(i);
                }
                if state != PlayerState::Idle {
                    (self.play_before, self.play_position) = (self.play_position, self.position);
                } else if position == 0.0
                    && self.position == self.play_position
                    && self.play_before > 0.0
                {
                    // FCast v3: the SDK gives an idle update at 0 s as a time under the old state, then the state
                    // (Receiver Desktop 3.0.4 on a broken stream, fcastend). That time is not a position played.
                    self.play_position = self.play_before;
                }
                // The playlist of a transcode grows: its duration is not the duration of the item.
                if self.hls.is_none() {
                    self.duration = duration.or(self.duration);
                }
                match (state, self.state) {
                    (PlayerState::Playing, S::Loading | S::Buffering) => {
                        if std::mem::take(&mut self.pause_after_load) {
                            // Runs after `MediaPlaying`: pending events go before deferred commands.
                            self.deferred.push_back(SessionCommand::Pause);
                        }
                        if self.show.is_some() {
                            self.alone_until = 0;
                        }
                        Some(Event::MediaPlaying)
                    }
                    // The receiver resumed by itself, but its position left the playlist.
                    (PlayerState::Playing, S::Paused { .. }) if self.restart_on_resume() => {
                        self.seek_to = Some(self.position);
                        Some(Event::Jump)
                    }
                    (PlayerState::Playing, S::Paused { .. }) => Some(Event::Resume),
                    (PlayerState::Buffering, S::Playing) => Some(Event::BufferingStarted),
                    (PlayerState::Paused, S::Playing) => Some(Event::Pause),
                    _ => None,
                }
            }
            Some(BackendEvent::Ended(IdleReason::Finished)) => Some(Event::ItemEnded { has_next }),
            Some(BackendEvent::Ended(IdleReason::Error)) if self.state == S::Loading => {
                self.reason = Some("the device stopped the item with an error".into());
                Some(Event::LoadError)
            }
            Some(BackendEvent::Ended(IdleReason::Error)) => {
                // An error before the last END_MARGIN of the item is a message, then the
                // queue goes on. Near the end, or with no duration, it is the normal end. A live transcode has no
                // duration of its own playlist: also the normal end.
                // Also in Paused and Buffering: the core ends the item there too, and the queue goes on.
                let live = self.hls.as_ref().is_some_and(|h| h.vod().is_none());
                if self.image {
                    tracing::info!(
                        "the device could not show the picture: {}",
                        no_paths(self.device_error.as_deref().unwrap_or("no reason given"))
                    );
                }
                if matches!(self.state, S::Playing | S::Paused { .. } | S::Buffering)
                    && !live
                    && self
                        .duration
                        .is_some_and(|d| self.play_position < d - END_MARGIN)
                {
                    let reason = match self.device_error.take() {
                        Some(d) if !no_cause(&d) => Some(d),
                        d => self.web_fail_text().or(d),
                    }
                    .unwrap_or_else(|| "the TV reported an error".into());
                    self.show_error(ErrorInfo {
                        kind: SessionError::ItemStopped,
                        item: self.queue.current_index(),
                        reason,
                    });
                }
                Some(Event::ItemEnded { has_next })
            }
            // The item before ends while the new one loads (FCast playback_stopped, a Cast IDLE CANCELLED).
            Some(BackendEvent::Ended(IdleReason::Cancelled)) if self.state == S::Loading => None,
            Some(BackendEvent::Ended(IdleReason::Cancelled) | BackendEvent::SessionEnded) => {
                Some(Event::Stop)
            }
            // A new LOAD interrupts the item before it.
            Some(BackendEvent::Ended(IdleReason::Interrupted)) => None,
            Some(BackendEvent::Error(why) | BackendEvent::Failed(why))
                if self.state == S::Loading =>
            {
                self.reason = Some(clean(why));
                Some(Event::LoadError)
            }
            Some(BackendEvent::Error(why) | BackendEvent::Failed(why)) => {
                let why = clean(why);
                // A receiver can send errors without end: a repeated one, and all after the first few of an item, are
                // logged at debug.
                if self.device_error.as_deref() == Some(why.as_str()) {
                    tracing::debug!("device error: {why}");
                } else if self.errors_logged < MAX_ERRORS_LOGGED {
                    self.errors_logged += 1;
                    tracing::info!("device error: {why}");
                    if self.errors_logged == MAX_ERRORS_LOGGED {
                        tracing::info!("more device errors of this item are logged at debug");
                    }
                } else {
                    tracing::debug!("device error: {why}");
                }
                self.device_error = Some(why);
                None
            }
            Some(BackendEvent::Lost) | None => Some(self.connection_lost()),
        };
        self.pending.extend(e);
    }

    /// Next, previous and replace. In `Connecting` and `Reconnecting` the core refuses `Jump`: the session holds it,
    /// and the load after the (re)connect starts the moved queue at 0 s.
    async fn jump(&mut self) {
        self.position = 0.0;
        self.show = None;
        self.pause_after_load = false;
        // A jump of the user starts the item with subtitles off, also the same file again.
        self.track_on = None;
        if !matches!(
            self.state,
            State::Connecting { .. } | State::Reconnecting { .. }
        ) {
            self.apply(Event::Jump).await;
        }
        self.publish();
    }

    /// ffmpeg failed during the item. The device would wait for segments for ever: the item ends with the reason.
    async fn on_ffmpeg_failed(&mut self) {
        let why = "ffmpeg stopped while it converted the file".to_owned();
        if self.state == State::Loading {
            self.reason = Some(why);
            self.pending.push_back(Event::LoadError);
            return;
        }
        self.show_error(ErrorInfo {
            kind: SessionError::ItemFailed,
            item: self.queue.current_index(),
            reason: why,
        });
        if self.queue.go_next().is_some() {
            self.jump().await;
        } else {
            self.stop_media = true;
            self.apply(Event::Stop).await;
        }
    }

    /// The current transcode was paused longer than its playlist lasts.
    fn restart_on_resume(&self) -> bool {
        // A VOD transcode restarts ffmpeg itself when the receiver asks for a removed segment.
        self.hls.as_ref().is_some_and(|h| h.vod().is_none())
            && self
                .paused_since
                .is_some_and(|t| t.elapsed() > self.cfg.max_pause)
    }

    /// A value that is not finite is ignored. The position is limited to 0 s … the duration − 1 s.
    async fn seek(&mut self, s: f64) -> Result<(), CastError> {
        // An image and a slideshow have no time line for the user.
        if !s.is_finite() || self.image || self.show.is_some() {
            return Ok(());
        }
        let s = s.clamp(
            0.0,
            self.duration.map_or(f64::INFINITY, |d| (d - 1.0).max(0.0)),
        );
        // A VOD transcode has the whole time line: the receiver seeks, and the HTTP server restarts ffmpeg at the
        // segment that it asks for.
        if self.hls.as_ref().is_none_or(|h| h.vod().is_some()) {
            return match self.backend.as_mut() {
                Some(b) => b.seek(s).await.map(|()| self.position = s),
                None => Ok(()),
            };
        }
        // The receiver has only the part of a transcode that ffmpeg made: a new transcode starts at `s`. A paused
        // item stays paused.
        self.pause_after_load |= matches!(self.state, State::Paused { .. });
        self.seek_to = Some(s);
        self.position = s;
        self.apply(Event::Jump).await;
        Ok(())
    }

    /// REQ-MED-021: the device gets text track `id` of the list with a new load of the item at the position.
    async fn select_track(&mut self, id: u32) {
        let Some(key) = self
            .tracks
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.source.clone())
        else {
            return;
        };
        let active = matches!(
            self.state,
            State::Loading | State::Playing | State::Paused { .. } | State::Buffering
        );
        if !active || self.track_on.as_ref() == Some(&key) {
            return;
        }
        self.track_on = Some(key);
        self.pause_after_load |= matches!(self.state, State::Paused { .. });
        self.seek_to = Some(self.position);
        self.apply(Event::Jump).await;
    }

    async fn on_command(&mut self, c: SessionCommand) {
        use SessionCommand as C;
        let r = match c {
            C::Cast { files, .. } if files.is_empty() => Ok(()),
            C::Cast {
                files,
                mode: CastMode::Append,
                ..
            } => {
                self.queue.append(files);
                self.publish();
                Ok(())
            }
            C::Cast {
                files,
                mode: CastMode::Replace,
                ..
            } => {
                self.queue.replace(files);
                self.alone_until = 0;
                self.jump().await;
                Ok(())
            }
            C::Next => self.step(true).await,
            C::Previous => self.step(false).await,
            C::Stop => {
                self.track_on = None;
                self.stop_media = true;
                self.apply(Event::Stop).await;
                Ok(())
            }
            // REQ-MED-011: the playlist moved on during a long pause. A new transcode starts at the position.
            C::Resume if self.restart_on_resume() => {
                self.seek_to = Some(self.position);
                self.apply(Event::Jump).await;
                Ok(())
            }
            C::Pause | C::Resume => {
                let (e, pause) = match c {
                    C::Pause => (Event::Pause, true),
                    _ => (Event::Resume, false),
                };
                match (self.state.on(e), self.backend.as_mut()) {
                    (Ok(_), Some(b)) => {
                        let r = if pause {
                            b.pause().await
                        } else {
                            b.resume().await
                        };
                        if r.is_ok() {
                            self.apply(e).await;
                        }
                        r
                    }
                    _ => Ok(()),
                }
            }
            C::Seek(s) => self.seek(s).await,
            C::SetVolume(l) => match self.backend.as_mut() {
                Some(b) => b.set_volume(l).await,
                None => Ok(()),
            },
            C::SetTextTrack(Some(id)) => {
                self.select_track(id).await;
                Ok(())
            }
            C::SetTextTrack(None) => {
                self.track_on = None;
                match self.backend.as_mut() {
                    Some(b) => b.set_text_track(None).await,
                    None => Ok(()),
                }
            }
            C::SetBurnIn(on) => {
                self.cfg.burn_in = on;
                Ok(())
            }
        };
        if let Err(e) = r {
            tracing::info!("session command failed: {}", clean(e));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// REQ-CST-022: the end of the image time follows the last data of the image, for at most `IMAGE_LOAD_LIMIT`.
    #[tokio::test(start_paused = true)]
    async fn ut_cst_022_image_end() {
        let since = Instant::now();
        let s = Duration::from_secs;
        assert_eq!(image_end(since, since + s(5), s(8)), since + s(13));
        let late = since + s(600);
        assert_eq!(image_end(since, late, s(8)), since + s(68));
    }

    /// REQ-CST-023: the picture from the position. After a seek, a status outside the target does not count, for at most
    /// `TARGET_LIMIT`.
    #[tokio::test(start_paused = true)]
    async fn ut_cst_023_item_from_the_position() {
        let mut s = Slides {
            first: 2,
            count: 3,
            period: 8,
            failed: None,
            bad: BTreeSet::new(),
            target: None,
        };
        let now = Instant::now();
        let at = |s: &mut Slides, p: f64| s.index_at(p, now);
        for (p, want) in [(0.0, 2), (7.5, 2), (7.9, 3), (8.0, 3), (16.0, 4), (99.0, 4)] {
            assert_eq!(at(&mut s, p), Some(want), "{p}");
        }
        s.target = Some((0, now + TARGET_LIMIT));
        assert_eq!(at(&mut s, 16.5), None, "a late status");
        assert_eq!(at(&mut s, 0.1), Some(2));
        assert_eq!(at(&mut s, 16.5), Some(4));
        s.target = Some((0, now + TARGET_LIMIT));
        assert_eq!(s.index_at(16.5, now + TARGET_LIMIT), Some(4));
        // The picture at place 1 cannot be read: the one before it stays, and Next and Previous skip it.
        s.bad.insert(1);
        assert_eq!(at(&mut s, 8.0), Some(2));
        assert_eq!(
            (s.adjacent(0, true), s.adjacent(2, false)),
            (Some(2), Some(0))
        );
        // No picture comes before it: the screen is black, and the failed item stays the current one.
        s.bad.insert(0);
        assert_eq!((at(&mut s, 0.0), at(&mut s, 8.0)), (Some(2), Some(3)));
        assert_eq!((s.adjacent(1, true), s.adjacent(2, false)), (Some(2), None));
    }

    /// REQ-CST-008: the stall ends the session after the limit; data within the limit starts the time again.
    #[tokio::test(start_paused = true)]
    async fn ut_cst_008_stall_check() {
        let limit = STALL_LIMIT;
        let t0 = Instant::now();
        tokio::time::advance(limit - Duration::from_secs(1)).await;
        assert_eq!(stall_check(t0, t0, limit, Instant::now()), Some(t0 + limit));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(
            stall_check(t0, t0, limit, Instant::now()),
            None,
            "no stop after the limit"
        );
        // The server sent data 5 min after the start of the buffering.
        let data = t0 + Duration::from_secs(300);
        assert_eq!(
            stall_check(t0, data, limit, Instant::now()),
            Some(data + limit)
        );
        tokio::time::advance(Duration::from_secs(300)).await;
        assert_eq!(stall_check(t0, data, limit, Instant::now()), None);
    }
}

/// IT-CST-*: sessions against the scripted receiver of `crates/fake-cast`, on localhost.
#[cfg(all(test, feature = "it"))]
pub(crate) mod it {
    use std::collections::HashMap;
    use std::io;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::path::Path;

    use castv2::NS_MEDIA;
    use fake_cast::{FakeCast, Peer, TRANSPORT_ID, media_status, media_status_at};
    use serde_json::json;
    use sjurygg_core::plan::DeviceModel;
    use sjurygg_core::settings::ImageAdvance;

    use super::*;
    use crate::http::tests::get;

    const LOCAL: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    const WAIT: Duration = Duration::from_secs(10);

    fn err(e: impl std::fmt::Display) -> io::Error {
        io::Error::other(e.to_string())
    }

    /// `names` as copies of one 1 s H.264 + AAC MP4 that ffmpeg makes.
    pub(crate) fn media(dir: &Path, names: &[&str]) -> io::Result<Vec<PathBuf>> {
        media_len(dir, names, 1)
    }

    /// The same with `secs` seconds of play time.
    fn media_len(dir: &Path, names: &[&str], secs: u32) -> io::Result<Vec<PathBuf>> {
        let first = dir.join(names[0]);
        let ok = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                &format!("testsrc=duration={secs}:size=160x120:rate=25"),
            ])
            .args([
                "-f",
                "lavfi",
                "-i",
                &format!("sine=duration={secs}"),
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .args(["-c:a", "aac", "-shortest"])
            .arg(&first)
            .status()
            .map_err(|e| {
                err(format!(
                    "the it tests need ffmpeg (with libx264) on PATH: {e}"
                ))
            })?
            .success();
        if !ok {
            return Err(err("ffmpeg (with libx264) could not make the test file"));
        }
        let mut out = vec![first.clone()];
        for n in &names[1..] {
            std::fs::copy(&first, dir.join(n))?;
            out.push(dir.join(n));
        }
        Ok(out)
    }

    /// Queue items titled by their file names.
    pub(crate) fn items(files: Vec<PathBuf>) -> Vec<QueueItem> {
        files
            .into_iter()
            .map(|path| QueueItem {
                title: path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                path,
                web: None,
            })
            .collect()
    }

    fn start(addr: SocketAddr, files: Vec<PathBuf>) -> Session {
        start_with(addr, files, Http::new(0), |_| {})
    }

    fn start_with(
        addr: SocketAddr,
        files: Vec<PathBuf>,
        http: Http,
        f: impl FnOnce(&mut SessionConfig),
    ) -> Session {
        let target = Target {
            name: "fake".into(),
            protocol: Protocol::Cast,
            addr,
            txt: HashMap::new(),
        };
        let mut cfg = SessionConfig::new(DeviceModel::ChromecastGen3.capabilities());
        cfg.cast = castv2::Config {
            ping_interval: Duration::from_secs(1),
            lost_after: Duration::from_secs(3),
            request_timeout: Duration::from_secs(5),
        };
        cfg.retry_delay = Duration::from_millis(100);
        f(&mut cfg);
        spawn(target, items(files), http, cfg)
    }

    async fn until(
        s: &mut Session,
        what: &str,
        f: impl FnMut(&SessionState) -> bool,
    ) -> io::Result<SessionState> {
        let r = match tokio::time::timeout(WAIT, s.state.wait_for(f)).await {
            Ok(Ok(st)) => Some(st.clone()),
            _ => None,
        };
        r.ok_or_else(|| {
            err(format!(
                "timed out waiting for {what}; last: {:?}",
                *s.state.borrow()
            ))
        })
    }

    /// The fake's reads wait for ever while PINGs come in. These time limits end a test that hangs.
    pub(crate) async fn expect(peer: &mut Peer, kind: &str) -> io::Result<fake_cast::Msg> {
        tokio::time::timeout(WAIT, peer.expect(kind))
            .await
            .map_err(|_| err(format!("no {kind}")))?
    }

    pub(crate) async fn accept(fake: &FakeCast) -> io::Result<Peer> {
        let r = tokio::time::timeout(WAIT, async {
            let mut peer = fake.accept().await?;
            peer.handshake().await?;
            Ok::<_, io::Error>(peer)
        });
        r.await.map_err(|_| err("no connect and handshake"))?
    }

    /// Reads the next LOAD and returns its title, URL and start position.
    pub(crate) async fn load(peer: &mut Peer) -> io::Result<(fake_cast::Msg, String, String, f64)> {
        let m = expect(peer, "LOAD").await?;
        let title = m.payload["media"]["metadata"]["title"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let url = m.payload["media"]["contentId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let at = m.payload["currentTime"].as_f64().unwrap_or(-1.0);
        Ok((m, title, url, at))
    }

    async fn push(peer: &mut Peer, id: i64, state: &str, idle: Option<&str>) -> io::Result<()> {
        peer.send(NS_MEDIA, TRANSPORT_ID, "*", media_status(id, state, idle))
            .await
    }

    /// The text of each log event of the test binary. A global subscriber: with a thread-local one, a test on
    /// another thread can make tracing cache "no subscriber" for a call site.
    #[derive(Clone, Default)]
    pub(crate) struct Logs(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    pub(crate) fn logs() -> &'static Logs {
        static LOGS: std::sync::OnceLock<Logs> = std::sync::OnceLock::new();
        LOGS.get_or_init(|| {
            use tracing_subscriber::Layer;
            use tracing_subscriber::layer::SubscriberExt;
            let l = Logs::default();
            let info = l
                .clone()
                .with_filter(tracing_subscriber::filter::LevelFilter::INFO);
            let _ =
                tracing::subscriber::set_global_default(tracing_subscriber::registry().with(info));
            l
        })
    }

    impl Logs {
        /// The lines of the calling test only. `#[tokio::test]` runs the session on the thread of the test.
        pub(crate) fn own(&self) -> String {
            let id = format!("{:?} ", std::thread::current().id());
            let l = self.0.lock().map(|l| l.join("\n")).unwrap_or_default();
            l.lines()
                .filter_map(|t| t.strip_prefix(&id))
                .collect::<Vec<_>>()
                .join("\n")
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Logs {
        fn on_event(&self, e: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
            struct Text(String);
            impl tracing::field::Visit for Text {
                fn record_debug(&mut self, _: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                    self.0.push_str(&format!("{v:?} "));
                }
            }
            let mut t = Text(format!("{:?} ", std::thread::current().id()));
            e.record(&mut t);
            if let Ok(mut l) = self.0.lock() {
                l.push(t.0);
            }
        }
    }

    /// The receiver refuses the new item after the LOAD answer (FCast `command_error`, here a Cast
    /// `LOAD_FAILED` with no request). The item error is in the log, with its reason: a client that does not show
    /// `Error` signals still leaves a trace.
    #[tokio::test]
    async fn item_error_is_logged() -> io::Result<()> {
        let logs = logs();
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["logged.mp4"])?);
        let mut peer = accept(&fake).await?;
        let (m, _, _, _) = load(&mut peer).await?;
        let refused = serde_json::json!({"type": "LOAD_FAILED", "reason": "Internal"});
        peer.send(NS_MEDIA, TRANSPORT_ID, "*", refused).await?;
        peer.reply(&m, media_status(1, "BUFFERING", None)).await?;
        let st = until(&mut s, "the item error", |s| s.error.is_some()).await?;
        assert_eq!(st.error.map(|e| e.kind), Some(SessionError::ItemFailed));
        let l = logs.0.lock().map(|l| l.join("\n")).unwrap_or_default();
        assert!(l.contains("logged.mp4") && l.contains("Internal"), "{l}");
        Ok(())
    }

    /// A receiver that sends the same error again and again gives one info line (#41).
    #[tokio::test]
    async fn repeated_device_error_is_logged_once() -> io::Result<()> {
        let logs = logs();
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4"])?);
        let mut peer = playing(&fake, &mut s).await?;
        let flood = serde_json::json!({"type": "ERROR", "reason": "flood41"});
        for _ in 0..100 {
            peer.send(NS_MEDIA, TRANSPORT_ID, "*", flood.clone())
                .await?;
        }
        // The session reads the events in order: when it is paused, it has read all errors.
        push(&mut peer, 1, "PAUSED", None).await?;
        until(&mut s, "Paused", |s| {
            matches!(s.state, State::Paused { .. })
        })
        .await?;
        let n = logs
            .0
            .lock()
            .map(|l| l.iter().filter(|t| t.contains("flood41")).count())
            .unwrap_or_default();
        assert_eq!(n, 1);
        Ok(())
    }

    /// B4: a receiver that sends a different error each time gives a limited number of info lines for one item.
    #[tokio::test]
    async fn b4_changing_device_errors_are_logged_a_few_times() -> io::Result<()> {
        let logs = logs();
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4"])?);
        let mut peer = playing(&fake, &mut s).await?;
        for i in 0..100 {
            let e = serde_json::json!({"type": "ERROR", "reason": format!("changing{i}")});
            peer.send(NS_MEDIA, TRANSPORT_ID, "*", e).await?;
        }
        // The session reads the events in order: when it is paused, it has read all errors.
        push(&mut peer, 1, "PAUSED", None).await?;
        until(&mut s, "Paused", |s| {
            matches!(s.state, State::Paused { .. })
        })
        .await?;
        let n = logs.own().matches("changing").count();
        assert_eq!(n, usize::from(MAX_ERRORS_LOGGED));
        assert_eq!(logs.own().matches("more device errors").count(), 1);
        Ok(())
    }

    #[test]
    fn logged_reason_has_no_path() {
        assert_eq!(
            no_paths("cannot read /home/u/Videos/a b.mp4: denied, see http://h:1/t/x"),
            "cannot read a b.mp4: denied, see http://h:1/t/x"
        );
    }

    /// An image plays at once after the LOAD. A late `IDLE ERROR` of the item before, before any
    /// status of the new image, does not end the image (an image ignores a FINISHED, not an ERROR).
    #[tokio::test]
    async fn it_cst_022_error_of_the_item_before_is_ignored() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let files = vec![
            image_file(dir.path(), "land.jpg")?,
            image_file(dir.path(), "rot6.jpg")?,
            image_file(dir.path(), "land.tiff")?,
        ];
        let mut s = start_with(fake.addr()?, files, Http::new(0), |c| {
            c.image_advance = ImageAdvance::Manual;
        });
        let mut peer = playing(&fake, &mut s).await?;
        s.commands.send(SessionCommand::Next).await.map_err(err)?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "rot6.jpg");
        push(&mut peer, 1, "IDLE", Some("ERROR")).await?;
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        until(&mut s, "image 2 shows", |s| {
            s.state == State::Playing && s.current == Some(1)
        })
        .await?;
        // A skip would load land.tiff.
        let next = tokio::time::timeout(Duration::from_millis(500), peer.recv()).await;
        assert!(next.is_err(), "{next:?}");
        let st = s.state.borrow().clone();
        assert_eq!((st.state, st.current), (State::Playing, Some(1)));
        assert!(st.error.is_none(), "{:?}", st.error);
        Ok(())
    }

    /// A receiver that answers a LOAD with the media session of the item before still plays the
    /// new item (no stall in Loading).
    #[tokio::test]
    async fn it_cst_020_same_media_session_after_load_plays() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4", "b.mp4"])?);
        let mut peer = playing(&fake, &mut s).await?;
        s.commands.send(SessionCommand::Next).await.map_err(err)?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "b.mp4");
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        until(&mut s, "b.mp4 plays", |s| {
            s.state == State::Playing && s.current == Some(1)
        })
        .await?;
        Ok(())
    }

    /// A Next at the end of an item. The device reports `IDLE FINISHED` of the item before (media session 1)
    /// before or after the answer to the new LOAD. The new item plays on; the queue does not skip.
    #[tokio::test]
    async fn it_cst_020_finished_of_the_item_before_is_ignored() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        for late in [false, true] {
            let files = media(dir.path(), &["a.mp4", "b.mp4", "c.mp4"])?;
            let fake = FakeCast::start().await?;
            let mut s = start(fake.addr()?, files);
            let mut peer = playing(&fake, &mut s).await?;
            s.commands.send(SessionCommand::Next).await.map_err(err)?;
            let (m, title, _, _) = load(&mut peer).await?;
            assert_eq!(title, "b.mp4");
            if !late {
                push(&mut peer, 1, "IDLE", Some("FINISHED")).await?;
            }
            peer.reply(&m, media_status(2, "PLAYING", None)).await?;
            until(&mut s, "b.mp4 plays", |s| {
                s.state == State::Playing && s.current == Some(1)
            })
            .await?;
            if late {
                push(&mut peer, 1, "IDLE", Some("FINISHED")).await?;
            }
            // A skip would load c.mp4.
            let next = tokio::time::timeout(Duration::from_millis(500), peer.recv()).await;
            assert!(next.is_err(), "late {late}: {next:?}");
            let st = s.state.borrow().clone();
            assert_eq!(
                (st.state, st.current),
                (State::Playing, Some(1)),
                "late {late}"
            );
        }
        Ok(())
    }

    /// IT-CST-001, IT-CST-020, IT-NET-001: the queue plays through; each item has its own URL; the port closes
    /// at the end.
    #[tokio::test]
    async fn it_cst_020_queue_plays_through() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let files = media(dir.path(), &["a.mp4", "b.mp4"])?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, files);
        let mut peer = accept(&fake).await?;

        let (m, title, url, at) = load(&mut peer).await?;
        assert_eq!((title.as_str(), at), ("a.mp4", 0.0));
        assert!(
            url.starts_with("http://127.0.0.1:") && !url.contains("a.mp4"),
            "{url}"
        );
        assert_eq!(m.payload["media"]["contentType"], "video/mp4");
        assert!(m.payload.get("volume").is_none(), "REQ-CST-007");
        // The device fetches the item.
        let (code, _, body) = get(LOCAL, &url, "Range: bytes=0-99\r\n").await?;
        assert_eq!((code, body.len()), (206, 100));
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        let st = until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        assert!(st.inhibit);

        push(&mut peer, 1, "IDLE", Some("FINISHED")).await?;
        let (m, title, url2, _) = load(&mut peer).await?;
        assert_eq!(title, "b.mp4");
        assert_ne!(url, url2);
        assert_eq!(
            get(LOCAL, &url, "").await?.0,
            404,
            "the item before is revoked"
        );
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        until(&mut s, "item 2 plays", |s| {
            s.state == State::Playing && s.current == Some(1)
        })
        .await?;

        push(&mut peer, 2, "IDLE", Some("FINISHED")).await?;
        let st = until(&mut s, "Stopped", |s| s.state == State::Stopped).await?;
        assert!(!st.inhibit && st.error.is_none());
        assert_eq!(st.end, Some("finished"), "REQ-WEB-002");
        // The task ends: it drops the command receiver.
        tokio::time::timeout(WAIT, s.commands.closed())
            .await
            .map_err(err)?;
        assert!(
            get(LOCAL, &url2, "").await.is_err(),
            "no queue: the port is closed"
        );
        Ok(())
    }

    /// IT-NET-011: a device that does not connect to the HTTP server after a load gets `FetchBlocked` with the port.
    /// A device that connects gets no such error, also on the next item.
    #[tokio::test]
    async fn it_net_011_no_fetch_is_a_blocked_port() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let wait = Duration::from_millis(300);
        let fake = FakeCast::start().await?;
        let mut s = start_with(
            fake.addr()?,
            media(dir.path(), &["a.mp4"])?,
            Http::new(0),
            |c| {
                c.fetch_wait = wait;
            },
        );
        let mut peer = accept(&fake).await?;
        let (m, _, url, _) = load(&mut peer).await?;
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        let st = until(&mut s, "FetchBlocked", |s| s.error.is_some()).await?;
        let e = st.error.ok_or_else(|| err("no error"))?;
        assert_eq!((e.kind, e.item), (SessionError::FetchBlocked, None));
        let addr = url.split('/').nth(2);
        assert_eq!(Some(e.reason.as_str()), addr, "{url}");
        assert_eq!(st.state, State::Playing, "only a message: the state stays");

        let fake = FakeCast::start().await?;
        let mut s = start_with(
            fake.addr()?,
            media(dir.path(), &["b.mp4", "c.mp4"])?,
            Http::new(0),
            |c| c.fetch_wait = wait,
        );
        let mut peer = accept(&fake).await?;
        let (m, _, url, _) = load(&mut peer).await?;
        assert_eq!(get(LOCAL, &url, "Range: bytes=0-9\r\n").await?.0, 206);
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        push(&mut peer, 1, "IDLE", Some("FINISHED")).await?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "c.mp4");
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        tokio::time::sleep(wait * 3).await;
        let st = until(&mut s, "item 2 plays", |s| s.current == Some(1)).await?;
        assert!(st.error.is_none(), "{:?}", st.error);
        Ok(())
    }

    /// IT-CST-004: LOAD_FAILED ends the item with the reason; the queue goes on. A file that ffprobe cannot read
    /// fails the same way.
    #[tokio::test]
    async fn it_cst_004_load_failed_then_next_item() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut files = media(dir.path(), &["a.mp4", "c.mp4"])?;
        let junk = dir.path().join("b.mp4");
        std::fs::write(&junk, b"not media")?;
        files.insert(1, junk);
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, files);
        let mut peer = accept(&fake).await?;

        let (m, _, url, _) = load(&mut peer).await?;
        // The device fetched, then refused: an item error, not a blocked port (REQ-NET-011).
        get(LOCAL, &url, "Range: bytes=0-9\r\n").await?;
        peer.reply(
            &m,
            json!({"type": "LOAD_FAILED", "reason": "MEDIA_SRC_NOT_SUPPORTED"}),
        )
        .await?;
        let st = until(&mut s, "error of item 0", |s| s.error.is_some()).await?;
        let e = st.error.ok_or_else(|| err("no error"))?;
        assert_eq!((e.kind, e.item), (SessionError::ItemFailed, Some(0)));
        assert!(e.reason.contains("MEDIA_SRC_NOT_SUPPORTED"), "{}", e.reason);

        // Item 1 is junk: no LOAD for it. Item 2 loads.
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "c.mp4");
        let st = until(&mut s, "error of item 1", |s| {
            s.error.as_ref().is_some_and(|e| e.item == Some(1))
        })
        .await?;
        assert!(st.error.is_some_and(|e| e.reason.contains("ffprobe")));
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        until(&mut s, "Playing", |s| {
            s.state == State::Playing && s.current == Some(2)
        })
        .await?;
        Ok(())
    }

    /// Each item error is an event, also when the watch moved on before a reader saw it.
    #[tokio::test]
    async fn each_error_is_an_event() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut files = media(dir.path(), &["c.mp4"])?;
        for n in ["a.mp4", "b.mp4"] {
            std::fs::write(dir.path().join(n), b"not media")?;
            files.insert(files.len() - 1, dir.path().join(n));
        }
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, files);
        let mut peer = accept(&fake).await?;
        let (_, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "c.mp4");
        let mut items = Vec::new();
        for _ in 0..2 {
            let e = tokio::time::timeout(WAIT, s.errors.recv())
                .await
                .map_err(err)?
                .ok_or_else(|| err("no error event"))?;
            assert_eq!(e.kind, SessionError::ItemFailed);
            items.push(e.item);
        }
        assert_eq!(items, [Some(0), Some(1)]);
        Ok(())
    }

    /// IT-MED-020, IT-MED-021: the item lists its side-car files and starts with subtitles off. A selected track
    /// goes to the device as WebVTT in a new LOAD at the position; `None` sends `EDIT_TRACKS_INFO`. The next item
    /// starts with subtitles off again, and the old WebVTT URL is revoked.
    #[tokio::test]
    async fn it_med_021_text_track_on_cast() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let files = media(dir.path(), &["a.mp4", "b.mp4"])?;
        let srt = "1\n00:00:00,000 --> 00:00:01,000\nHello <b>there</b>\n";
        for n in ["a.srt", "a.en.srt", "b.srt"] {
            std::fs::write(dir.path().join(n), srt)?;
        }
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, files);
        let mut peer = accept(&fake).await?;
        let (m, _, _, _) = load(&mut peer).await?;
        assert!(m.payload["media"].get("tracks").is_none(), "{}", m.payload);
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        // Select only in Playing, so the new load is at the position of the device.
        let st = until(&mut s, "Playing with the tracks of a.mp4", |s| {
            s.state == State::Playing && !s.text_tracks.is_empty()
        })
        .await?;
        let tracks = [(1, "a.en.srt".to_owned()), (2, "a.srt".to_owned())];
        assert_eq!(st.text_tracks, tracks);
        let select = |id| SessionCommand::SetTextTrack(Some(id));
        s.commands.send(select(2)).await.map_err(err)?;
        let (m, title, _, at) = load(&mut peer).await?;
        let p = &m.payload;
        assert_eq!((title.as_str(), at), ("a.mp4", 1.5));
        // The list stays while the item loads again.
        assert_eq!(s.state.borrow().text_tracks, tracks);
        assert_eq!(p["activeTrackIds"], serde_json::json!([2]));
        assert_eq!(p["media"]["tracks"][0]["trackId"], 2);
        assert_eq!(p["media"]["tracks"][0]["name"], "a.srt");
        assert_eq!(p["media"]["tracks"][0]["language"], "und");
        let vtt = p["media"]["tracks"][0]["trackContentId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let (code, head, body) = get(LOCAL, &vtt, "").await?;
        let body = String::from_utf8_lossy(&body);
        assert_eq!(code, 200);
        assert!(
            head.contains("text/vtt") && head.contains("access-control-allow-origin: *"),
            "{head}"
        );
        assert!(
            body.starts_with("WEBVTT") && body.contains("00:00.000 --> 00:01.000"),
            "{body}"
        );
        assert!(body.contains("Hello <b>there</b>"), "{body}");
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        s.commands
            .send(SessionCommand::SetTextTrack(None))
            .await
            .map_err(err)?;
        let m = expect(&mut peer, "EDIT_TRACKS_INFO").await?;
        assert_eq!(m.payload["activeTrackIds"], serde_json::json!([]));
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        s.commands.send(select(1)).await.map_err(err)?;
        let (m, _, _, _) = load(&mut peer).await?;
        assert_eq!(m.payload["activeTrackIds"], serde_json::json!([1]));
        let vtt = m.payload["media"]["tracks"][0]["trackContentId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        peer.reply(&m, media_status(3, "PLAYING", None)).await?;
        until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        s.commands.send(SessionCommand::Next).await.map_err(err)?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "b.mp4");
        assert!(m.payload["media"].get("tracks").is_none(), "{}", m.payload);
        assert!(m.payload.get("activeTrackIds").is_none(), "{}", m.payload);
        assert_eq!(get(LOCAL, &vtt, "").await?.0, 404);
        peer.reply(&m, media_status(4, "PLAYING", None)).await?;
        let st = until(&mut s, "tracks of b.mp4", |s| {
            s.current == Some(1) && !s.text_tracks.is_empty()
        })
        .await?;
        assert_eq!(st.text_tracks, [(1, "b.srt".to_owned())]);
        Ok(())
    }

    /// Plays `a.mp4` with side-cars `names` on a fake device. Returns the session, the device and the first track
    /// list.
    async fn with_side_cars(
        dir: &Path,
        names: &[&str],
        fake: &FakeCast,
        f: impl FnOnce(&mut SessionConfig),
    ) -> io::Result<(Session, Peer, Vec<(u32, String)>)> {
        let files = media(dir, &["a.mp4"])?;
        for n in names {
            std::fs::write(dir.join(n), "1\n00:00:00,000 --> 00:00:01,000\nHi\n")?;
        }
        let mut s = start_with(fake.addr()?, files, Http::new(0), f);
        let peer = playing(fake, &mut s).await?;
        let st = until(&mut s, "tracks", |s| !s.text_tracks.is_empty()).await?;
        Ok((s, peer, st.text_tracks))
    }

    fn track_names(m: &fake_cast::Msg) -> Vec<String> {
        m.payload["media"]["tracks"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| t["name"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    /// A new list after a reconnect has other IDs. The selected file stays selected; the new
    /// `TextTracks` shows the new IDs.
    #[tokio::test]
    async fn it_med_021_selection_follows_the_file() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let (mut s, mut peer, tracks) =
            with_side_cars(dir.path(), &["a.en.srt", "a.srt"], &fake, |_| {}).await?;
        assert_eq!(
            tracks,
            [(1, "a.en.srt".to_owned()), (2, "a.srt".to_owned())]
        );
        s.commands
            .send(SessionCommand::SetTextTrack(Some(2)))
            .await
            .map_err(err)?;
        let (m, _, _, _) = load(&mut peer).await?;
        assert_eq!(track_names(&m), ["a.srt"]);
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        std::fs::write(dir.path().join("a.de.srt"), "x")?;
        drop(peer);
        let mut peer = accept(&fake).await?;
        let (m, _, _, _) = load(&mut peer).await?;
        assert_eq!(track_names(&m), ["a.srt"]);
        assert_eq!(m.payload["activeTrackIds"], serde_json::json!([3]));
        peer.reply(&m, media_status(3, "PLAYING", None)).await?;
        let st = until(&mut s, "the new list", |s| s.text_tracks.len() == 3).await?;
        assert_eq!(st.text_tracks[2], (3, "a.srt".to_owned()));
        Ok(())
    }

    /// A jump of the user starts with subtitles off, also to the same file.
    #[tokio::test]
    async fn it_med_020_replace_starts_with_subtitles_off() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let (mut s, mut peer, _) = with_side_cars(dir.path(), &["a.srt"], &fake, |_| {}).await?;
        s.commands
            .send(SessionCommand::SetTextTrack(Some(1)))
            .await
            .map_err(err)?;
        let (m, _, _, _) = load(&mut peer).await?;
        assert_eq!(track_names(&m), ["a.srt"]);
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        let files = vec![QueueItem {
            path: dir.path().join("a.mp4"),
            web: None,
            title: "a.mp4".into(),
        }];
        s.commands
            .send(SessionCommand::Cast {
                files,
                mode: CastMode::Replace,
                ack: None,
            })
            .await
            .map_err(err)?;
        let (m, _, _, _) = load(&mut peer).await?;
        assert!(m.payload["media"].get("tracks").is_none(), "{}", m.payload);
        Ok(())
    }

    /// A Stop while the subtitle converts drops the load. The URL of the media file ends
    /// at once, not only when the session ends.
    #[tokio::test]
    async fn it_med_021_stop_during_the_conversion_revokes() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let slow = dir.path().join("slow-ffmpeg");
        // No exec: the shell keeps the script path in its command line, and the test sees the start in /proc. The
        // sandbox has no writable path for a mark file.
        crate::transcode::it::script(&slow, "#!/bin/sh\nsleep 20\n")?;
        let fake = FakeCast::start().await?;
        let http = Http::new(0);
        let files = media(dir.path(), &["a.mp4"])?;
        std::fs::write(
            dir.path().join("a.srt"),
            "1\n00:00:00,000 --> 00:00:01,000\nHi\n",
        )?;
        let mut s = start_with(fake.addr()?, files, http.clone(), |c| {
            c.tools.ffmpeg = slow.clone()
        });
        let mut peer = playing(&fake, &mut s).await?;
        until(&mut s, "tracks", |s| !s.text_tracks.is_empty()).await?;
        s.commands
            .send(SessionCommand::SetTextTrack(Some(1)))
            .await
            .map_err(err)?;
        // The fake answers PING only while it reads. A task reads it during the wait, else the session ends the
        // connection as lost after 3 s (FLAKY2: BrokenPipe under load). It returns the next message: the STOP.
        let reader = tokio::spawn(async move {
            let m = tokio::time::timeout(WAIT * 3, peer.expect("STOP")).await;
            (peer, m)
        });
        // Under the gate load the new URL can come later than a fixed wait: wait for it, with a deadline.
        let end = tokio::time::Instant::now() + WAIT;
        let name = slow.as_os_str().as_encoded_bytes().to_vec();
        let converts = || {
            std::fs::read_dir("/proc")
                .into_iter()
                .flatten()
                .flatten()
                .any(|e| {
                    std::fs::read(e.path().join("cmdline"))
                        .is_ok_and(|c| c.windows(name.len()).any(|w| w == name))
                })
        };
        while !(converts() && http.item_count() == 1) && tokio::time::Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            http.item_count(),
            1,
            "the new media URL while the subtitle converts"
        );
        s.commands.send(SessionCommand::Stop).await.map_err(err)?;
        // The session revokes the URLs before it sends STOP, and waits for the answer.
        let (mut peer, m) = reader.await.map_err(err)?;
        let m = m.map_err(|_| err("no STOP"))??;
        assert_eq!(http.item_count(), 0);
        peer.reply(&m, media_status(1, "IDLE", Some("CANCELLED")))
            .await?;
        // A Stop from sjurygg closes the app after the media.
        peer.expect_app_stop().await?;
        until(&mut s, "Stopped", |s| s.state.is_terminal()).await?;
        Ok(())
    }

    /// A paused item stays paused after two selections, also when the second one comes while
    /// the first load runs.
    #[tokio::test]
    async fn it_med_021_selections_keep_the_pause() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let files = media(dir.path(), &["a.mp4"])?;
        for n in ["a.srt", "a.en.srt"] {
            std::fs::write(dir.path().join(n), "1\n00:00:00,000 --> 00:00:01,000\nHi\n")?;
        }
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, files);
        let mut peer = playing(&fake, &mut s).await?;
        until(&mut s, "tracks", |s| !s.text_tracks.is_empty()).await?;
        s.commands.send(SessionCommand::Pause).await.map_err(err)?;
        let m = expect(&mut peer, "PAUSE").await?;
        peer.reply(&m, media_status(1, "PAUSED", None)).await?;
        until(&mut s, "Paused", |s| {
            matches!(s.state, State::Paused { .. })
        })
        .await?;
        let select = |id| SessionCommand::SetTextTrack(Some(id));
        s.commands.send(select(1)).await.map_err(err)?;
        let (m, _, _, _) = load(&mut peer).await?;
        s.commands.send(select(2)).await.map_err(err)?;
        // The load waits for the reply: the second selection comes in Loading.
        tokio::time::sleep(Duration::from_millis(200)).await;
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        // The second selection loads again; the pause comes after the last load.
        let mut kinds = Vec::new();
        while let Ok(m) = tokio::time::timeout(WAIT, peer.recv()).await {
            let m = m?;
            kinds.push(m.kind().to_owned());
            match m.kind() {
                "LOAD" => peer.reply(&m, media_status(3, "PLAYING", None)).await?,
                "PAUSE" => {
                    peer.reply(&m, media_status(3, "PAUSED", None)).await?;
                    if kinds.iter().any(|k| k == "LOAD") {
                        break;
                    }
                }
                _ => {}
            }
            if kinds.len() > 6 {
                break;
            }
        }
        assert_eq!(kinds.last().map(String::as_str), Some("PAUSE"), "{kinds:?}");
        assert!(kinds.iter().any(|k| k == "LOAD"), "{kinds:?}");
        let st = until(&mut s, "Paused", |s| {
            matches!(s.state, State::Paused { .. })
        })
        .await?;
        assert_eq!(st.error, None);
        Ok(())
    }

    /// REQ-MED-022: `SetBurnIn` applies from the next item. With burn-in on, a file with picture subtitles plays
    /// through a transcode with the subtitle burned in (`it_med_022_burn_in_a_pgs_stream` checks the pixels).
    #[tokio::test]
    async fn set_burn_in_applies_to_the_next_item() -> io::Result<()> {
        use sjurygg_core::plan::{AudioCodec, Container, VideoCodec};
        let dir = tempfile::tempdir()?;
        let src = media(dir.path(), &["src.mp4"])?;
        let sup = dir.path().join("x.sup");
        std::fs::write(
            &sup,
            crate::transcode::it::pgs(160, 120, (10, 80, 100, 20), 1),
        )?;
        let mut files = Vec::new();
        for n in ["a.mkv", "b.mkv"] {
            let ok = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-y", "-i"])
                .arg(&src[0])
                .args(["-f", "sup", "-i"])
                .arg(&sup)
                .args(["-map", "0", "-map", "1", "-c", "copy"])
                .arg(dir.path().join(n))
                .status()?
                .success();
            assert!(ok, "ffmpeg could not make {n}");
            files.push(dir.path().join(n));
        }
        let fake = FakeCast::start().await?;
        let mut s = start_with(fake.addr()?, files, Http::new(0), |c| {
            c.caps
                .video_pairs
                .push((Container::Matroska, VideoCodec::H264));
            c.caps
                .audio_pairs
                .push((Container::Matroska, AudioCodec::Aac));
        });
        let mut peer = playing(&fake, &mut s).await?;
        assert!(!s.state.borrow().transcode, "a.mkv plays direct");
        s.commands
            .send(SessionCommand::SetBurnIn(true))
            .await
            .map_err(err)?;
        s.commands.send(SessionCommand::Next).await.map_err(err)?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "b.mkv");
        assert_eq!(
            m.payload["media"]["contentType"],
            "application/vnd.apple.mpegurl"
        );
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        let st = until(&mut s, "b.mkv plays", |s| s.current == Some(1)).await?;
        assert!(st.transcode && st.error.is_none(), "{st:?}");
        Ok(())
    }

    /// IT-MED-010: an HEVC 10-bit MKV for Chromecast 3rd gen loads as an HLS transcode. The device fetches the
    /// playlist and an H.264 segment. The next item revokes the playlist and is direct play again.
    #[tokio::test]
    async fn it_med_010_hevc_10bit_mkv_plays_as_hls() -> io::Result<()> {
        use crate::transcode::it::{HEVC_10BIT, make};
        let dir = tempfile::tempdir()?;
        let mkv = dir.path().join("a.mkv");
        make(&mkv, "320x240", 9, HEVC_10BIT)?;
        let mut files = vec![mkv];
        files.extend(media(dir.path(), &["b.mp4"])?);
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, files);
        let mut peer = accept(&fake).await?;
        let (m, title, url, at) = load(&mut peer).await?;
        assert_eq!((title.as_str(), at), ("a.mkv", 0.0));
        assert_eq!(
            m.payload["media"]["contentType"],
            "application/vnd.apple.mpegurl"
        );
        let (code, _, body) = get(LOCAL, &url, "").await?;
        let playlist = String::from_utf8_lossy(&body).into_owned();
        assert_eq!(code, 200);
        assert!(playlist.contains("\ns0.ts\n"), "{playlist}");
        let seg = url.replace("index.m3u8", "s0.ts");
        let (code, _, ts) = get(LOCAL, &seg, "").await?;
        assert_eq!(
            (code, ts.first()),
            (200, Some(&0x47)),
            "an MPEG-TS sync byte"
        );
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        let st = until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        assert!(st.transcode);
        assert!(
            st.duration.is_some_and(|d| (d - 9.0).abs() < 0.5),
            "{:?}",
            st.duration
        );

        push(&mut peer, 1, "IDLE", Some("FINISHED")).await?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(
            (title.as_str(), m.payload["media"]["contentType"].as_str()),
            ("b.mp4", Some("video/mp4"))
        );
        assert_eq!(get(LOCAL, &url, "").await?.0, 404);
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        let st = until(&mut s, "item 2 plays", |s| {
            s.state == State::Playing && s.current == Some(1)
        })
        .await?;
        assert!(!st.transcode);
        Ok(())
    }

    /// IT-MED-011: a transcode has a VOD playlist of the whole item. A seek to 01:00:00 is a Cast SEEK, and the
    /// receiver asks for the segment of 01:00:00: the HTTP server restarts ffmpeg there and gives it within 10 s.
    #[tokio::test]
    async fn it_med_011_seek_to_one_hour_in_a_transcode() -> io::Result<()> {
        use crate::transcode::it::make_video;
        let dir = tempfile::tempdir()?;
        let mkv = dir.path().join("long.mkv");
        // MPEG-4 part 2 needs a transcode. A gray picture keeps the file small. At 1 frame per second, the libx264
        // look-ahead of 40 frames would hold the first segment back for 40 s at `-readrate 1`.
        make_video(
            &mkv,
            "color=c=gray:size=160x120:rate=10:duration=3605",
            &["-c:v", "mpeg4"],
        )?;
        let fake = FakeCast::start().await?;
        let tools = Tools::new(Gpu::Auto);
        // The encoder test is not part of the time of the seek.
        tools.warm().await;
        let mut s = start_with(fake.addr()?, vec![mkv], Http::new(0), |c| c.tools = tools);
        let mut peer = accept(&fake).await?;
        let (m, _, url, _) = load(&mut peer).await?;
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        // 3605 s: 902 segments, the last of 1 s.
        let (code, _, body) = get(LOCAL, &url, "").await?;
        let playlist = String::from_utf8_lossy(&body).into_owned();
        assert_eq!(code, 200);
        assert!(
            playlist.contains("#EXT-X-PLAYLIST-TYPE:VOD") && playlist.contains("#EXT-X-ENDLIST"),
            "{playlist}"
        );
        assert_eq!(playlist.matches("#EXTINF:").count(), 902);
        let t0 = std::time::Instant::now();
        s.commands
            .send(SessionCommand::Seek(3600.0))
            .await
            .map_err(err)?;
        let m = expect(&mut peer, "SEEK").await?;
        assert_eq!(m.payload["currentTime"].as_f64(), Some(3600.0));
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        let segment = url.replace(crate::transcode::PLAYLIST, "s900.ts");
        let (code, head, body) = get(LOCAL, &segment, "").await?;
        let took = t0.elapsed();
        assert_eq!(code, 200, "{head} {} {took:?}", body.len());
        assert!(took < Duration::from_secs(10), "{took:?}");
        // The segment has the times of the item: it starts at 01:00:00 (and the 1.4 s of the TS muxer).
        let ts = dir.path().join("s900.ts");
        std::fs::write(&ts, &body)?;
        let start = crate::transcode::it::start_time(&ts)?;
        assert!((start - 3601.4).abs() < 0.2, "{start}");
        let st = until(&mut s, "still Playing", |s| s.state == State::Playing).await?;
        assert!(
            st.transcode && st.duration.is_some_and(|d| d > 3600.0),
            "{st:?}"
        );
        Ok(())
    }

    /// A copied video with AC-3 audio: a live transcode (ffmpeg cuts at the key frames of the source).
    fn live_item(dir: &Path) -> io::Result<PathBuf> {
        let mkv = dir.join("live.mkv");
        let h264 = [
            "-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p", "-g", "25",
        ];
        crate::transcode::it::make(&mkv, "320x240", 9, &h264)?;
        Ok(mkv)
    }

    /// The playlist of `url` is live: no `#EXT-X-PLAYLIST-TYPE`.
    async fn assert_live(url: &str) -> io::Result<()> {
        let (code, _, body) = get(LOCAL, url, "").await?;
        let p = String::from_utf8_lossy(&body).into_owned();
        assert!(code == 200 && !p.contains("PLAYLIST-TYPE"), "{code} {p}");
        Ok(())
    }

    /// REQ-MED-011: a seek in a live transcode is a `Jump`: a new transcode and a new LOAD at its 0 s.
    /// The session adds the seek position to each position that the device reports.
    #[tokio::test]
    async fn it_med_011_seek_in_a_live_transcode_loads_again() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, vec![live_item(dir.path())?]);
        let mut peer = accept(&fake).await?;
        let (m, _, url, _) = load(&mut peer).await?;
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        assert_live(&url).await?;
        s.commands
            .send(SessionCommand::Seek(4.0))
            .await
            .map_err(err)?;
        let (m, _, url, at) = load(&mut peer).await?;
        assert_eq!(at, 0.0);
        assert_live(&url).await?;
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        // media_status reports 1.5 s of the new transcode.
        let st = until(&mut s, "Playing at 5.5 s", |s| {
            s.state == State::Playing && s.position == 5.5
        })
        .await?;
        assert!(st.transcode && st.error.is_none(), "{st:?}");
        Ok(())
    }

    /// REQ-MED-011: in a live transcode, resume after a pause longer than `max_pause` starts
    /// a new transcode at the paused position.
    #[tokio::test]
    async fn it_med_011_long_pause_in_a_live_transcode_loads_again() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start_with(
            fake.addr()?,
            vec![live_item(dir.path())?],
            Http::new(0),
            |c| {
                c.max_pause = Duration::from_millis(300);
            },
        );
        let mut peer = accept(&fake).await?;
        let (m, _, url, _) = load(&mut peer).await?;
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        assert_live(&url).await?;
        s.commands.send(SessionCommand::Pause).await.map_err(err)?;
        let m = expect(&mut peer, "PAUSE").await?;
        peer.reply(&m, media_status(1, "PAUSED", None)).await?;
        until(&mut s, "Paused", |s| {
            matches!(s.state, State::Paused { .. })
        })
        .await?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        s.commands.send(SessionCommand::Resume).await.map_err(err)?;
        let (m, _, _, at) = load(&mut peer).await?;
        assert_eq!(at, 0.0);
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        // The new transcode starts at the paused position, 1.5 s.
        let st = until(&mut s, "Playing at 3 s", |s| {
            s.state == State::Playing && s.position == 3.0
        })
        .await?;
        assert_eq!(st.error, None);
        Ok(())
    }

    /// REQ-MED-011: a seek value that is not finite is ignored, and a seek past the end goes to the duration − 1 s.
    /// The item stays. In a VOD transcode each seek is a Cast SEEK, also while paused.
    #[tokio::test]
    async fn it_med_011_seek_past_the_end_keeps_the_item() -> io::Result<()> {
        use crate::transcode::it::{HEVC_10BIT, make};
        let dir = tempfile::tempdir()?;
        let mkv = dir.path().join("a.mkv");
        make(&mkv, "320x240", 9, HEVC_10BIT)?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, vec![mkv]);
        let mut peer = playing(&fake, &mut s).await?;
        for v in [f64::NAN, f64::INFINITY, 1e12] {
            s.commands
                .send(SessionCommand::Seek(v))
                .await
                .map_err(err)?;
        }
        // The duration is 9 s: the seek goes to 8 s. The probed duration can be up to one frame (25 fps) longer: ffmpeg
        // 9.1 gives 9.006 s.
        let m = expect(&mut peer, "SEEK").await?;
        let at = m.payload["currentTime"].as_f64().unwrap_or(f64::NAN);
        assert!((8.0..=8.04).contains(&at), "seek to {at}");
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;

        s.commands.send(SessionCommand::Pause).await.map_err(err)?;
        let m = expect(&mut peer, "PAUSE").await?;
        peer.reply(&m, media_status(1, "PAUSED", None)).await?;
        until(&mut s, "Paused", |s| {
            matches!(s.state, State::Paused { .. })
        })
        .await?;
        s.commands
            .send(SessionCommand::Seek(-5.0))
            .await
            .map_err(err)?;
        let m = expect(&mut peer, "SEEK").await?;
        assert_eq!(m.payload["currentTime"].as_f64(), Some(0.0));
        peer.reply(&m, media_status(1, "PAUSED", None)).await?;
        let st = until(&mut s, "still Paused", |s| {
            matches!(s.state, State::Paused { .. })
        })
        .await?;
        assert_eq!(st.error, None);
        Ok(())
    }

    /// A request past the segments of a finished run gets 404. A receiver that then stops with an
    /// error ends the item as a finished one: the next item plays, with no error.
    #[tokio::test]
    async fn vod_error_at_the_end_plays_the_next_item() -> io::Result<()> {
        use crate::transcode::it::{HEVC_10BIT, make};
        let dir = tempfile::tempdir()?;
        let mut files = Vec::new();
        for n in ["a.mkv", "b.mkv"] {
            let p = dir.path().join(n);
            make(&p, "320x240", 9, HEVC_10BIT)?;
            files.push(p);
        }
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, files);
        let mut peer = accept(&fake).await?;
        let (m, _, url, _) = load(&mut peer).await?;
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        // 9 s: s0 and s1 of 4 s, s2 of 1 s. The short item is read at full speed, so the run ends at once.
        let (code, _, body) = get(LOCAL, &url, "").await?;
        assert_eq!(code, 200);
        assert_eq!(
            String::from_utf8_lossy(&body).matches("#EXTINF:").count(),
            3
        );
        let seg = |n: &str| url.replace(crate::transcode::PLAYLIST, n);
        assert_eq!(get(LOCAL, &seg("s2.ts"), "").await?.0, 200);
        // s3 is past the playlist (k >= segments): 404 at once.
        assert_eq!(get(LOCAL, &seg("s3.ts"), "").await?.0, 404);
        push(&mut peer, 1, "IDLE", Some("ERROR")).await?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "b.mkv");
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        let st = until(&mut s, "item 2 plays", |s| {
            s.state == State::Playing && s.current == Some(1)
        })
        .await?;
        assert_eq!(st.error, None);
        Ok(())
    }

    /// REQ-CST-008: a device that reports BUFFERING and reads nothing ends the session after the limit, as a Stop
    /// from sjurygg (STOP to the device).
    #[tokio::test]
    async fn it_cst_008_buffering_without_data_stops_the_session() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start_with(
            fake.addr()?,
            media(dir.path(), &["a.mp4"])?,
            Http::new(0),
            |c| {
                c.stall_limit = Duration::from_millis(500);
            },
        );
        let mut peer = playing(&fake, &mut s).await?;
        let t0 = std::time::Instant::now();
        push(&mut peer, 1, "BUFFERING", None).await?;
        let m = expect(&mut peer, "STOP").await?;
        assert!(
            t0.elapsed() >= Duration::from_millis(500),
            "{:?}",
            t0.elapsed()
        );
        peer.reply(&m, media_status(1, "IDLE", Some("CANCELLED")))
            .await?;
        // A Stop from sjurygg closes the app after the media.
        peer.expect_app_stop().await?;
        let st = until(&mut s, "Stopped", |s| s.state.is_terminal()).await?;
        assert_eq!((st.state, st.error), (State::Stopped, None));
        Ok(())
    }

    /// REQ-CST-008: a buffering device that reads data within the limit plays on. A paused device never stalls.
    #[tokio::test]
    async fn it_cst_008_data_or_pause_keeps_the_session() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start_with(
            fake.addr()?,
            media(dir.path(), &["a.mp4"])?,
            Http::new(0),
            |c| {
                c.stall_limit = Duration::from_secs(2);
            },
        );
        let mut peer = accept(&fake).await?;
        let (m, _, url, _) = load(&mut peer).await?;
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        push(&mut peer, 1, "BUFFERING", None).await?;
        // Data each 1 s for 5 s: 2.5 times the limit. The wait reads the connection, so that the fake answers the
        // heartbeat.
        for _ in 0..5 {
            let quiet = tokio::time::timeout(Duration::from_secs(1), peer.expect("STOP")).await;
            assert!(quiet.is_err(), "STOP while the device reads data");
            assert_eq!(get(LOCAL, &url, "Range: bytes=0-999\r\n").await?.0, 206);
        }
        push(&mut peer, 1, "PLAYING", None).await?;
        until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        s.commands.send(SessionCommand::Pause).await.map_err(err)?;
        let m = expect(&mut peer, "PAUSE").await?;
        peer.reply(&m, media_status(1, "PAUSED", None)).await?;
        until(&mut s, "Paused", |s| {
            matches!(s.state, State::Paused { .. })
        })
        .await?;
        // No data in the pause, for 2.5 times the limit.
        let quiet = tokio::time::timeout(Duration::from_secs(5), peer.expect("STOP")).await;
        assert!(quiet.is_err(), "STOP in a pause");
        assert!(matches!(s.state.borrow().state, State::Paused { .. }));
        Ok(())
    }

    /// REQ-MED-011: a VOD transcode keeps its item after a pause longer than `max_pause`: resume is a
    /// PLAY to the device, with no new LOAD. (A removed segment restarts ffmpeg: `vod_wait_holds_or_restarts`.)
    #[tokio::test]
    async fn it_med_011_long_pause_resumes_on_the_device() -> io::Result<()> {
        use crate::transcode::it::{HEVC_10BIT, make};
        let dir = tempfile::tempdir()?;
        let mkv = dir.path().join("a.mkv");
        make(&mkv, "320x240", 9, HEVC_10BIT)?;
        let fake = FakeCast::start().await?;
        let mut s = start_with(fake.addr()?, vec![mkv], Http::new(0), |c| {
            c.max_pause = Duration::from_millis(300);
        });
        let mut peer = playing(&fake, &mut s).await?;
        s.commands.send(SessionCommand::Pause).await.map_err(err)?;
        let m = expect(&mut peer, "PAUSE").await?;
        peer.reply(&m, media_status(1, "PAUSED", None)).await?;
        until(&mut s, "Paused", |s| {
            matches!(s.state, State::Paused { .. })
        })
        .await?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        s.commands.send(SessionCommand::Resume).await.map_err(err)?;
        let m = expect(&mut peer, "PLAY").await?;
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        let st = until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        assert_eq!(st.error, None);
        Ok(())
    }

    /// Kills the ffmpeg that each running `wrapper` script started (the script runs it without `exec`, so its path is
    /// in its command line). Waits until there is one and returns how many it killed.
    async fn kill_wrapped_ffmpeg(wrapper: &Path) -> io::Result<usize> {
        let name = wrapper.as_os_str().as_encoded_bytes().to_vec();
        let end = tokio::time::Instant::now() + WAIT;
        loop {
            let shells: Vec<_> = std::fs::read_dir("/proc")?
                .flatten()
                .filter(|e| {
                    std::fs::read(e.path().join("cmdline"))
                        .is_ok_and(|c| c.windows(name.len()).any(|w| w == name))
                })
                .collect();
            let mut killed = 0;
            for e in shells {
                let pid = e.file_name();
                let kids =
                    std::fs::read_to_string(e.path().join("task").join(&pid).join("children"))
                        .unwrap_or_default();
                // The sandbox (bwrap) has the path in its command line too: kill only ffmpeg itself.
                for kid in kids.split_whitespace().filter(|k| {
                    std::fs::read_to_string(format!("/proc/{k}/comm"))
                        .is_ok_and(|c| c.trim() == "ffmpeg")
                }) {
                    std::process::Command::new("kill")
                        .args(["-KILL", kid])
                        .status()?;
                    killed += 1;
                }
            }
            if killed > 0 {
                return Ok(killed);
            }
            if tokio::time::Instant::now() > end {
                return Err(err("no ffmpeg of the wrapper runs"));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// REQ-MED-010: an ffmpeg that dies ends the item with a reason, in `Loading` and in `Playing`. The queue goes
    /// on. The test kills ffmpeg when the item is in the state under test, not on a timer (FLAKY: under load a 2 s
    /// timer killed it before the first LOAD).
    #[tokio::test]
    async fn it_med_010_ffmpeg_that_dies_ends_the_item() -> io::Result<()> {
        use crate::transcode::it::{make, script};
        let dir = tempfile::tempdir()?;
        // Not named ffmpeg: the kill picks the processes named ffmpeg, not this script.
        let wrapper = dir.path().join("dying-ffmpeg");
        script(&wrapper, "#!/bin/sh\nffmpeg \"$@\"\n")?;
        let mut files = Vec::new();
        // 60 s: longer than `SHORT_ITEM`, so ffmpeg reads at the play speed and is still busy at the kill.
        for n in ["a.mkv", "b.mkv"] {
            let p = dir.path().join(n);
            make(&p, "320x240", 60, &["-c:v", "mpeg4"])?;
            files.push(p);
        }
        files.extend(media(dir.path(), &["c.mp4"])?);
        let fake = FakeCast::start().await?;
        let mut s = start_with(fake.addr()?, files, Http::new(0), |c| {
            c.tools.ffmpeg = wrapper.clone()
        });
        let mut peer = accept(&fake).await?;
        // Item 0 stays in Loading: the device buffers.
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "a.mkv");
        peer.reply(&m, media_status(1, "BUFFERING", None)).await?;
        assert_eq!(
            kill_wrapped_ffmpeg(&wrapper).await?,
            1,
            "only the ffmpeg of a.mkv"
        );
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "b.mkv");
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        until(&mut s, "b.mkv plays", |s| {
            s.state == State::Playing && s.current == Some(1)
        })
        .await?;
        assert_eq!(
            kill_wrapped_ffmpeg(&wrapper).await?,
            1,
            "only the ffmpeg of b.mkv"
        );
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "c.mp4");
        peer.reply(&m, media_status(3, "PLAYING", None)).await?;
        until(&mut s, "c.mp4 plays", |s| {
            s.state == State::Playing && s.current == Some(2)
        })
        .await?;
        let mut items = Vec::new();
        while let Ok(e) = s.errors.try_recv() {
            assert!(e.reason.contains("ffmpeg stopped"), "{}", e.reason);
            items.push((e.kind, e.item));
        }
        assert_eq!(
            items,
            [
                (SessionError::ItemFailed, Some(0)),
                (SessionError::ItemFailed, Some(1))
            ]
        );
        // c.mp4 is direct play: no ffmpeg exit fires again.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(s.state.borrow().state, State::Playing);
        Ok(())
    }

    /// IT-MED-014: without ffmpeg, a file that needs a transcode or a conversion fails with `FfmpegMissing` and how
    /// to install ffmpeg, and a file that needs none plays. Both with and without ffprobe.
    #[tokio::test]
    async fn it_med_014_without_ffmpeg() -> io::Result<()> {
        use crate::transcode::it::{HEVC_10BIT, make};
        let dir = tempfile::tempdir()?;
        let mkv = dir.path().join("a.mkv");
        make(&mkv, "320x240", 1, HEVC_10BIT)?;
        let mut files = vec![mkv, image_file(dir.path(), "portrait.heic")?];
        files.extend(media(dir.path(), &["b.mp4"])?);
        for (ffmpeg, ffprobe, text) in [
            ("/nonexistent/ffmpeg", "ffprobe", "ffmpeg is not installed"),
            (
                "/nonexistent/ffmpeg",
                "/nonexistent/ffprobe",
                "ffmpeg is not installed",
            ),
            ("ffmpeg", "/nonexistent/ffprobe", "ffprobe is not installed"),
        ] {
            let fake = FakeCast::start().await?;
            let mut s = start_with(fake.addr()?, files.clone(), Http::new(0), |c| {
                c.tools.ffmpeg = ffmpeg.into();
                c.tools.ffprobe = ffprobe.into();
            });
            let mut peer = accept(&fake).await?;
            let (m, title, _, _) = load(&mut peer).await?;
            assert_eq!(
                (title.as_str(), m.payload["media"]["contentType"].as_str()),
                ("b.mp4", Some("video/mp4")),
                "{ffprobe}"
            );
            peer.reply(&m, media_status(1, "PLAYING", None)).await?;
            until(&mut s, "b.mp4 plays", |s| {
                s.state == State::Playing && s.current == Some(2)
            })
            .await?;
            let mut items = Vec::new();
            while let Ok(e) = s.errors.try_recv() {
                assert!(
                    e.reason.contains(text) && e.reason.contains("sudo apt install ffmpeg"),
                    "{ffmpeg} {ffprobe}: {}",
                    e.reason
                );
                items.push((e.kind, e.item));
            }
            let missing = SessionError::FfmpegMissing;
            assert_eq!(
                items,
                [(missing, Some(0)), (missing, Some(1))],
                "{ffmpeg} {ffprobe}"
            );
        }
        Ok(())
    }

    /// B1, B2: an item path that becomes a symbolic link after the check is not served.
    #[tokio::test]
    async fn symlink_swapped_in_after_spawn_is_not_served() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let files = media(dir.path(), &["a.mp4", "b.mp4"])?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, files.clone());
        // The session waits in Connecting until the fake accepts.
        std::fs::remove_file(&files[0])?;
        std::os::unix::fs::symlink(&files[1], &files[0])?;
        let mut peer = accept(&fake).await?;
        let (_, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "b.mp4");
        let st = until(&mut s, "error of item 0", |s| s.error.is_some()).await?;
        assert_eq!(st.error.map(|e| e.item), Some(Some(0)));
        Ok(())
    }

    /// B5: a FIFO in the queue is an item error and does not block the session.
    #[tokio::test]
    async fn fifo_is_an_item_error() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut files = media(dir.path(), &["b.mp4"])?;
        let fifo = dir.path().join("a.mp4");
        let ok = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()?
            .success();
        assert!(ok, "mkfifo failed");
        files.insert(0, fifo);
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, files);
        let mut peer = accept(&fake).await?;
        let (_, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "b.mp4");
        let st = until(&mut s, "error of item 0", |s| s.error.is_some()).await?;
        let e = st.error.ok_or_else(|| err("no error"))?;
        assert_eq!(e.item, Some(0));
        assert!(e.reason.contains("not a regular file"), "{}", e.reason);
        Ok(())
    }

    /// B4, §8.2: a device reason that names the item URL reaches ErrorInfo without the token.
    #[tokio::test]
    async fn device_reason_has_no_token() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4"])?);
        let mut peer = accept(&fake).await?;
        let (m, _, url, _) = load(&mut peer).await?;
        // A fetch first: without one, the error is `FetchBlocked` with no device reason (REQ-NET-011).
        get(LOCAL, &url, "Range: bytes=0-9\r\n").await?;
        let reason = format!("cannot fetch {url}");
        peer.reply(&m, json!({"type": "LOAD_FAILED", "reason": reason}))
            .await?;
        let st = until(&mut s, "error", |s| s.error.is_some()).await?;
        let r = st.error.map(|e| e.reason).unwrap_or_default();
        let token = url.rsplit('/').next().unwrap_or_default();
        assert!(!r.contains(token) && r.contains("/t/<token>"), "{r}");
        Ok(())
    }

    /// Stop during a load that the device does not answer ends the session at once, not after the request time
    /// limit (5 s).
    #[tokio::test]
    async fn stop_during_a_load_ends_the_session_at_once() -> io::Result<()> {
        let logs = logs();
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4"])?);
        let mut peer = accept(&fake).await?;
        load(&mut peer).await?;
        let t0 = std::time::Instant::now();
        s.commands.send(SessionCommand::Stop).await.map_err(err)?;
        let st = until(&mut s, "Stopped", |s| s.state == State::Stopped).await?;
        assert!(t0.elapsed() < Duration::from_secs(1), "{:?}", t0.elapsed());
        assert_eq!(st.end, Some("stopped"), "REQ-WEB-002");
        let l = logs.own();
        assert_eq!(l.matches("The LOAD waited 0.").count(), 1, "{l}");
        assert!(l.contains("a Stop came") && !l.contains("a.mp4"), "{l}");
        assert!(
            l.contains("in this session: no. It read data of this item: no"),
            "{l}"
        );
        Ok(())
    }

    /// A Next that comes while the LOAD waits gives one log line, also when the device read the file. A Next after the
    /// answer gives none.
    #[tokio::test]
    async fn next_during_a_load_is_logged() -> io::Result<()> {
        let logs = logs();
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(
            fake.addr()?,
            media(dir.path(), &["a.mp4", "b.mp4", "c.mp4"])?,
        );
        let mut peer = accept(&fake).await?;
        let (m, _, url, _) = load(&mut peer).await?;
        assert_eq!(get(LOCAL, &url, "").await?.0, 200);
        // The session takes the commands in order, also while the LOAD waits: the `ack` of the second one shows that it
        // has the Next.
        let (ack, taken) = oneshot::channel();
        s.commands.send(SessionCommand::Next).await.map_err(err)?;
        s.commands
            .send(SessionCommand::Cast {
                files: Vec::new(),
                mode: CastMode::Append,
                ack: Some(ack),
            })
            .await
            .map_err(err)?;
        taken.await.map_err(err)?;
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "b.mp4");
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        until(&mut s, "Playing", |s| {
            s.state == State::Playing && s.current == Some(1)
        })
        .await?;
        s.commands.send(SessionCommand::Next).await.map_err(err)?;
        assert_eq!(load(&mut peer).await?.1, "c.mp4");
        let l = logs.own();
        assert_eq!(l.matches("The LOAD waited").count(), 1, "{l}");
        assert!(l.contains("a Next came") && !l.contains(".mp4"), "{l}");
        assert!(
            l.contains("in this session: yes. It read data of this item: yes"),
            "{l}"
        );
        Ok(())
    }

    /// A real Google Cast device: cast, Next and Stop while the device has not answered the first LOAD. The STOP
    /// goes to the receiver with the app's session ID, so the device stops loading (it has no media session ID
    /// yet).
    #[tokio::test]
    async fn stop_before_the_load_answer_stops_the_device() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4", "b.mp4"])?);
        let mut peer = accept(&fake).await?;
        load(&mut peer).await?;
        s.commands.send(SessionCommand::Next).await.map_err(err)?;
        s.commands.send(SessionCommand::Stop).await.map_err(err)?;
        let m = expect(&mut peer, "STOP").await?;
        assert_eq!(
            (m.namespace.as_str(), m.destination.as_str()),
            (castv2::NS_RECEIVER, "receiver-0")
        );
        assert_eq!(m.payload["sessionId"], fake_cast::SESSION_ID);
        peer.reply(&m, fake_cast::receiver_status(&[])).await?;
        until(&mut s, "Stopped", |s| s.state == State::Stopped).await?;
        tokio::time::timeout(WAIT, s.commands.closed())
            .await
            .map_err(err)?;
        Ok(())
    }

    /// A Next during a load is not lost: it runs after the load.
    #[tokio::test]
    async fn next_during_a_load_runs_after_it() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4", "b.mp4"])?);
        let mut peer = accept(&fake).await?;
        let (m, _, _, _) = load(&mut peer).await?;
        s.commands.send(SessionCommand::Next).await.map_err(err)?;
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        let (_, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "b.mp4");
        until(&mut s, "queue moved", |s| s.current == Some(1)).await?;
        Ok(())
    }

    /// IDLE CANCELLED for the item before, while the new item loads, does not stop the session. FCast sends
    /// `playback_stopped` in that window.
    #[tokio::test]
    async fn cancelled_while_loading_does_not_stop() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4"])?);
        let mut peer = accept(&fake).await?;
        let (m, _, _, _) = load(&mut peer).await?;
        push(&mut peer, 1, "IDLE", Some("CANCELLED")).await?;
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        let st = until(&mut s, "Playing or Stopped", |s| {
            matches!(s.state, State::Playing | State::Stopped)
        })
        .await?;
        assert_eq!(st.state, State::Playing);
        Ok(())
    }

    /// REQ-CST-003: a stop on the device (TV remote, Google Home) ends the session. The exact messages of
    /// a given receiver are not known, so each form that a Cast receiver can send is a variant.
    #[tokio::test]
    async fn stop_on_the_device_ends_the_session() -> io::Result<()> {
        use castv2::{NS_CONNECTION, NS_RECEIVER};
        use serde_json::json;
        let variants: [(&str, &[(&str, serde_json::Value)]); 6] = [
            (
                "IDLE CANCELLED",
                &[("m", media_status(1, "IDLE", Some("CANCELLED")))],
            ),
            (
                "IDLE without a reason",
                &[("m", media_status(1, "IDLE", None))],
            ),
            (
                "PAUSED, then IDLE CANCELLED",
                &[
                    ("m", media_status(1, "PAUSED", None)),
                    ("m", media_status(1, "IDLE", Some("CANCELLED"))),
                ],
            ),
            (
                "an empty status list",
                &[("m", json!({"type": "MEDIA_STATUS", "status": []}))],
            ),
            ("the app stops", &[("r", fake_cast::receiver_status(&[]))]),
            ("the transport closes", &[("c", json!({"type": "CLOSE"}))]),
        ];
        let mut failed = Vec::new();
        for (name, msgs) in variants {
            let dir = tempfile::tempdir()?;
            let fake = FakeCast::start().await?;
            let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4", "b.mp4"])?);
            let mut peer = playing(&fake, &mut s).await?;
            for (kind, v) in msgs {
                match *kind {
                    "m" => peer.send(NS_MEDIA, TRANSPORT_ID, "*", v.clone()).await?,
                    "r" => peer.send(NS_RECEIVER, "receiver-0", "*", v.clone()).await?,
                    _ => {
                        peer.send(NS_CONNECTION, TRANSPORT_ID, "sender-0", v.clone())
                            .await?
                    }
                }
            }
            let st = until(&mut s, name, |s| s.state.is_terminal()).await;
            if !st.as_ref().is_ok_and(|st| st.state == State::Stopped) {
                failed.push(format!("{name}: {:?}", st.map(|st| st.state)));
            }
        }
        assert!(failed.is_empty(), "{failed:#?}");
        Ok(())
    }

    /// A receiver that keeps the media session ID after a LOAD: the stop of the second item ends
    /// the session. The LOAD floor must not hide it.
    #[tokio::test]
    async fn stop_on_the_device_after_a_load_with_the_same_id() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4", "b.mp4"])?);
        let mut peer = playing(&fake, &mut s).await?;
        s.commands.send(SessionCommand::Next).await.map_err(err)?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "b.mp4");
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        until(&mut s, "b.mp4 plays", |s| {
            s.state == State::Playing && s.current == Some(1)
        })
        .await?;
        push(&mut peer, 1, "IDLE", Some("CANCELLED")).await?;
        let st = until(&mut s, "terminal", |s| s.state.is_terminal()).await;
        assert!(
            st.as_ref().is_ok_and(|st| st.state == State::Stopped),
            "{:?}",
            st.map(|st| st.state)
        );
        Ok(())
    }

    /// A receiver that keeps the media session ID: after the LOAD, the item before sends PLAYING and
    /// then IDLE CANCELLED by itself, before the LOAD answer. Neither ends the new item: only an answer lifts the
    /// floor.
    #[tokio::test]
    async fn stale_idle_with_the_same_id_does_not_end_the_new_item() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4", "b.mp4"])?);
        let mut peer = playing(&fake, &mut s).await?;
        s.commands.send(SessionCommand::Next).await.map_err(err)?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "b.mp4");
        push(&mut peer, 1, "PLAYING", None).await?;
        push(&mut peer, 1, "IDLE", Some("CANCELLED")).await?;
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        let st = until(&mut s, "b.mp4 plays or the end", |s| {
            s.state.is_terminal() || s.state == State::Playing && s.current == Some(1)
        })
        .await?;
        assert_eq!(st.state, State::Playing);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            s.state.borrow().state,
            State::Playing,
            "a late stale IDLE ended it"
        );
        Ok(())
    }

    /// The Default Media Receiver puts `requestId` 0 on a broadcast. A stale broadcast PLAYING
    /// of the item before must not lift the LOAD floor, so its stale IDLE does not end the new item.
    #[tokio::test]
    async fn stale_broadcast_with_request_id_0_does_not_end_the_new_item() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4", "b.mp4"])?);
        let mut peer = playing(&fake, &mut s).await?;
        s.commands.send(SessionCommand::Next).await.map_err(err)?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "b.mp4");
        for (state, reason) in [("PLAYING", None), ("IDLE", Some("CANCELLED"))] {
            let mut v = media_status(1, state, reason);
            v["requestId"] = 0.into();
            peer.send(NS_MEDIA, TRANSPORT_ID, "*", v).await?;
        }
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        let st = until(&mut s, "b.mp4 plays or the end", |s| {
            s.state.is_terminal() || s.state == State::Playing && s.current == Some(1)
        })
        .await?;
        assert_eq!(st.state, State::Playing);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            s.state.borrow().state,
            State::Playing,
            "a late stale IDLE ended it"
        );
        Ok(())
    }

    /// A LOAD answered with IDLE (the load in progress), then PLAYING as a broadcast, then a stop
    /// on the device. The answer lifted the floor, so the stop ends the session.
    #[tokio::test]
    async fn stop_on_the_device_after_a_load_answered_with_idle() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4", "b.mp4"])?);
        let mut peer = playing(&fake, &mut s).await?;
        s.commands.send(SessionCommand::Next).await.map_err(err)?;
        let (m, _, _, _) = load(&mut peer).await?;
        peer.reply(&m, media_status(1, "IDLE", None)).await?;
        push(&mut peer, 1, "PLAYING", None).await?;
        until(&mut s, "b.mp4 plays", |s| {
            s.state == State::Playing && s.current == Some(1)
        })
        .await?;
        push(&mut peer, 1, "IDLE", Some("CANCELLED")).await?;
        let st = until(&mut s, "terminal", |s| s.state.is_terminal()).await;
        assert!(
            st.as_ref().is_ok_and(|st| st.state == State::Stopped),
            "{:?}",
            st.map(|st| st.state)
        );
        Ok(())
    }

    /// The messages of a Google TV for images before and after a video: IDLE without a reason answers the LOAD, the TV gets
    /// the file, and PAUSED with the same `requestId` follows. At the next LOAD, the item before ends with IDLE
    /// INTERRUPTED.
    #[tokio::test]
    async fn it_cst_022_images_on_a_google_tv() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut files = vec![image_file(dir.path(), "land.jpg")?];
        files.extend(media(dir.path(), &["a.mp4"])?);
        files.push(image_file(dir.path(), "rot6.jpg")?);
        let mut s = start_with(fake.addr()?, files, Http::new(0), |c| {
            c.image_advance = ImageAdvance::AfterSeconds(1);
        });
        let interrupted = |id| {
            let mut v = media_status(id, "IDLE", Some("INTERRUPTED"));
            v["requestId"] = 0.into();
            v
        };
        let mut peer = accept(&fake).await?;
        let (m, _, url, _) = load(&mut peer).await?;
        peer.reply(&m, media_status(1, "IDLE", None)).await?;
        assert_eq!(get(LOCAL, &url, "").await?.0, 200);
        peer.reply(&m, media_status(1, "PAUSED", None)).await?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "a.mp4");
        peer.send(NS_MEDIA, TRANSPORT_ID, "*", interrupted(1))
            .await?;
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        until(&mut s, "the video plays", |s| {
            s.state == State::Playing && s.current == Some(1)
        })
        .await?;
        s.commands.send(SessionCommand::Next).await.map_err(err)?;
        let (m, title, url, _) = load(&mut peer).await?;
        assert_eq!(title, "rot6.jpg");
        peer.send(NS_MEDIA, TRANSPORT_ID, "*", interrupted(2))
            .await?;
        assert_eq!(get(LOCAL, &url, "").await?.0, 200);
        peer.reply(&m, media_status(3, "PAUSED", None)).await?;
        // The image time of the last image ends the cast.
        let stop = expect(&mut peer, "STOP").await?;
        assert_eq!(stop.payload["mediaSessionId"], 3);
        peer.reply(&stop, media_status(3, "IDLE", Some("CANCELLED")))
            .await?;
        peer.expect_app_stop().await?;
        let st = until(&mut s, "the end", |s| s.state.is_terminal()).await?;
        assert_eq!((st.current, st.end), (Some(2), Some("finished")));
        Ok(())
    }

    /// The first answer of a Google TV, and the same status as a broadcast before or after it: the device still loads. None of them ends the cast, and a Stop from sjurygg names
    /// the media session.
    #[tokio::test]
    async fn it_cst_022_image_load_answered_with_idle() -> io::Result<()> {
        let idle = || media_status(1, "IDLE", None);
        let mut broadcast = idle();
        broadcast["requestId"] = 0.into();
        for (before, after) in [(false, false), (false, true), (true, false)] {
            let case = format!("broadcast before {before}, after {after}");
            let dir = tempfile::tempdir()?;
            let fake = FakeCast::start().await?;
            let files = vec![image_file(dir.path(), "land.jpg")?];
            let mut s = start_with(fake.addr()?, files, Http::new(0), |c| {
                c.image_advance = ImageAdvance::Manual;
            });
            let mut peer = accept(&fake).await?;
            let (m, _, url, _) = load(&mut peer).await?;
            if before {
                peer.send(NS_MEDIA, TRANSPORT_ID, "*", broadcast.clone())
                    .await?;
            }
            peer.reply(&m, idle()).await?;
            if after {
                peer.send(NS_MEDIA, TRANSPORT_ID, "*", broadcast.clone())
                    .await?;
            }
            until(&mut s, "the image shows", |s| s.state != State::Loading).await?;
            sleep(Duration::from_millis(300)).await;
            assert_eq!(s.state.borrow().state, State::Playing, "{case}");
            assert_eq!(get(LOCAL, &url, "").await?.0, 200, "{case}");
            s.commands.send(SessionCommand::Stop).await.map_err(err)?;
            let stop = expect(&mut peer, "STOP").await?;
            assert_eq!(stop.payload["mediaSessionId"], 1, "{case}");
            peer.reply(&stop, media_status(1, "IDLE", Some("CANCELLED")))
                .await?;
            peer.expect_app_stop().await?;
        }
        Ok(())
    }

    /// REQ-CST-003: a stop on the device ends an image cast, also when the device answered the LOAD with IDLE.
    #[tokio::test]
    async fn stop_on_the_device_ends_an_image_cast() -> io::Result<()> {
        let variants = [
            vec![media_status(1, "IDLE", Some("CANCELLED"))],
            vec![serde_json::json!({"type": "MEDIA_STATUS", "status": []})],
            vec![
                media_status(1, "PLAYING", None),
                media_status(1, "IDLE", None),
            ],
        ];
        for msgs in variants {
            let dir = tempfile::tempdir()?;
            let fake = FakeCast::start().await?;
            let files = vec![image_file(dir.path(), "land.jpg")?];
            let mut s = start_with(fake.addr()?, files, Http::new(0), |c| {
                c.image_advance = ImageAdvance::Manual;
            });
            let mut peer = accept(&fake).await?;
            let (m, _, _, _) = load(&mut peer).await?;
            peer.reply(&m, media_status(1, "IDLE", None)).await?;
            until(&mut s, "Playing", |s| s.state == State::Playing).await?;
            for v in &msgs {
                peer.send(NS_MEDIA, TRANSPORT_ID, "*", v.clone()).await?;
            }
            let what = format!("the end after {msgs:?}");
            let st = until(&mut s, &what, |s| s.state.is_terminal()).await?;
            assert_eq!(st.state, State::Stopped);
        }
        Ok(())
    }

    /// When every command handle is gone, the session stops the media on the device.
    #[tokio::test]
    async fn dropped_handles_stop_the_media() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4"])?);
        let mut peer = playing(&fake, &mut s).await?;
        let (tx, _) = mpsc::channel(1);
        drop(std::mem::replace(&mut s.commands, tx));
        let m = expect(&mut peer, "STOP").await?;
        peer.reply(&m, media_status(1, "IDLE", Some("CANCELLED")))
            .await?;
        // A Stop from sjurygg closes the app after the media.
        peer.expect_app_stop().await?;
        until(&mut s, "Stopped", |s| s.state == State::Stopped).await?;
        Ok(())
    }

    /// The HTTP server cannot start: the session fails once, before it connects.
    #[tokio::test]
    async fn busy_http_port_fails_the_session() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let busy = std::net::TcpListener::bind((LOCAL, 0))?;
        let port = busy.local_addr()?.port();
        let fake = FakeCast::start().await?;
        let files = media(dir.path(), &["a.mp4", "b.mp4"])?;
        let mut s = start_with(fake.addr()?, files, Http::new(port), |_| {});
        let st = until(&mut s, "terminal", |s| s.state.is_terminal()).await?;
        assert_eq!(st.state, State::Failed);
        let e = st.error.ok_or_else(|| err("no error"))?;
        assert!(e.reason.contains("HTTP server"), "{}", e.reason);
        drop(busy);
        Ok(())
    }

    /// A web cast of `url` on a new fake receiver, with the start 12.5 s, the headers `headers` and the page URL
    /// `page`. It returns the session, the receiver connection, the LOAD and its token URL.
    async fn web_cast(
        fake: &FakeCast,
        url: &str,
        kind: &str,
        headers: &[(&str, &str)],
        page: Option<&str>,
        fetcher: crate::webfetch::Fetcher,
    ) -> io::Result<(Session, Peer, fake_cast::Msg, String)> {
        use zbus::OwnedVariant;
        let mut o = HashMap::from([("start".to_owned(), OwnedVariant::from(12.5f64))]);
        if let Some(p) = page {
            let v = OwnedVariant::try_from(zbus::Variant::from(p)).map_err(io::Error::other)?;
            o.insert("page_url".to_owned(), v);
        }
        let h = headers
            .iter()
            .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
            .collect();
        let item = crate::weburl::check(url, kind, h, o).map_err(|e| err(format!("{e:?}")))?;
        let item = QueueItem {
            path: PathBuf::new(),
            title: "Ep 1".into(),
            web: Some(Arc::new(item)),
        };
        let target = Target {
            name: "fake".into(),
            protocol: Protocol::Cast,
            addr: fake.addr()?,
            txt: HashMap::new(),
        };
        let mut cfg = SessionConfig::new(DeviceModel::ChromecastGen3.capabilities());
        cfg.retry_delay = Duration::from_millis(100);
        cfg.web = Some(Arc::new(fetcher));
        let s = spawn(target, vec![item], Http::new(0), cfg);
        let mut peer = accept(fake).await?;
        let (m, _, token_url, _) = load(&mut peer).await?;
        Ok((s, peer, m, token_url))
    }

    fn web_fetcher(
        names: &[(&str, Vec<Vec<SocketAddr>>)],
        fixed: &[(SocketAddr, crate::webfetch::Class)],
    ) -> crate::webfetch::Fetcher {
        crate::webfetch::tests::fetcher(tokio_rustls::rustls::RootCertStore::empty(), names, fixed)
    }

    /// A web server for the IT-WEB tests: `answer(path, head)` gives the status, the header lines and the body.
    async fn web_server(
        answer: impl Fn(&str, &str) -> (u16, String, Vec<u8>) + Send + Sync + 'static,
    ) -> io::Result<crate::webfetch::tests::Server> {
        crate::webfetch::tests::Server::start_full(None, Box::new(answer)).await
    }

    /// REQ-WEB-030: no file under `dir` (all depths, files up to 1 MiB) holds `needle`. Returns the number of files
    /// read, for the control of the caller.
    pub(crate) fn no_file_has(dir: &std::path::Path, needle: &str) -> io::Result<usize> {
        let mut n = 0;
        let mut todo = vec![dir.to_owned()];
        while let Some(d) = todo.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else {
                continue;
            };
            for e in rd.flatten() {
                let Ok(t) = e.file_type() else { continue };
                if t.is_dir() {
                    todo.push(e.path());
                } else if t.is_file()
                    && e.metadata().is_ok_and(|m| m.len() <= 1 << 20)
                    && let Ok(b) = std::fs::read(e.path())
                {
                    {
                        n += 1;
                        assert!(
                            !String::from_utf8_lossy(&b).contains(needle),
                            "{} holds the cookie",
                            e.path().display()
                        );
                    }
                }
            }
        }
        Ok(n)
    }

    fn no_answer(_: &str, _: &str) -> (u16, String, Vec<u8>) {
        (200, String::new(), b"target".to_vec())
    }

    /// The token URL of `name` next to the playlist URL `p` (`…/t/<token>/p`).
    fn sibling(p: &str, name: &str) -> String {
        format!("{}/{name}", p.trim_end_matches("/p"))
    }

    /// sjurygg2go: the web server answers the relay 403, and the receiver says only "Internal". The item error names
    /// the web server and its status, not the receiver and not the host.
    #[tokio::test]
    async fn it_web_010_web_server_error_names_the_web_server() -> io::Result<()> {
        use crate::webfetch::Class;
        let web = web_server(|_, _| (403, String::new(), Vec::new())).await?;
        let fake = FakeCast::start().await?;
        let (mut s, mut peer, m, url) = web_cast(
            &fake,
            &format!("http://{}/v.mp4", web.addr),
            "file",
            &[],
            None,
            web_fetcher(&[], &[(web.addr, Class::Public)]),
        )
        .await?;
        // The receiver fetches the token URL, gets 403 from the relay, and refuses the item.
        assert_eq!(get(LOCAL, &url, "").await?.0, 403);
        let refused = serde_json::json!({"type": "LOAD_FAILED", "reason": "Internal"});
        peer.reply(&m, refused).await?;
        let e = next_error(&mut s).await?;
        assert_eq!(e.kind, SessionError::ItemFailed, "{e:?}");
        assert_eq!(e.reason, "the web server refused the video, code 403");
        assert!(
            !e.reason.contains("receiver") && !e.reason.contains(&web.addr.ip().to_string()),
            "{e:?}"
        );
        Ok(())
    }

    /// The receiver text stays when the relay had no failure (the web server answers 200),
    /// and when the receiver names a real cause (MEDIA_DECODE) after a relay failure.
    #[tokio::test]
    async fn it_web_010_receiver_text_stays_when_it_names_the_cause() -> io::Result<()> {
        use crate::webfetch::Class;
        for (code, refused, want) in [
            (
                200,
                "Internal",
                "the device could not load the media: Internal",
            ),
            (
                502,
                "MEDIA_DECODE",
                "the device could not load the media: MEDIA_DECODE",
            ),
        ] {
            let web = web_server(move |_, _| {
                (
                    code,
                    "Content-Type: video/mp4\r\n".into(),
                    b"video".to_vec(),
                )
            })
            .await?;
            let fake = FakeCast::start().await?;
            let (mut s, mut peer, m, url) = web_cast(
                &fake,
                &format!("http://{}/v.mp4", web.addr),
                "file",
                &[],
                None,
                web_fetcher(&[], &[(web.addr, Class::Public)]),
            )
            .await?;
            let relay = get(LOCAL, &url, "").await?.0;
            assert_eq!(relay, if code == 200 { 200 } else { 502 }, "{code}");
            let refused = serde_json::json!({"type": "LOAD_FAILED", "reason": refused});
            peer.reply(&m, refused).await?;
            let e = next_error(&mut s).await?;
            assert_eq!(
                (e.kind, e.reason.as_str()),
                (SessionError::ItemFailed, want)
            );
        }
        Ok(())
    }

    /// IT-WEB-010: a web item plays through the relay. The receiver gets a token URL of the daemon, never the web
    /// URL; the bytes come from the web server through the daemon, with the start of the call (REQ-WEB-001). When
    /// the item ends, the session ends as `finished` (REQ-WEB-002).
    #[tokio::test]
    async fn it_web_010_web_item_plays_through_the_relay() -> io::Result<()> {
        use crate::webfetch::Class;
        // REQ-WEB-010 acceptance: the server refuses a request without the cookie of the call.
        let web = web_server(|p, head| match p {
            "/v.mp4" if head.to_ascii_lowercase().contains("cookie: id=1\r\n") => {
                (200, "Content-Type: video/mp4\r\n".into(), b"video".to_vec())
            }
            _ => (403, String::new(), Vec::new()),
        })
        .await?;
        let fake = FakeCast::start().await?;
        let (mut s, mut peer, m, url) = web_cast(
            &fake,
            &format!("http://{}/v.mp4", web.addr),
            "file",
            &[("Cookie", "id=1")],
            None,
            web_fetcher(&[], &[(web.addr, Class::Public)]),
        )
        .await?;
        assert_eq!(m.payload["media"]["metadata"]["title"], "Ep 1");
        assert_eq!(m.payload["currentTime"], 12.5);
        assert_eq!(m.payload["media"]["contentType"], "video/mp4");
        assert!(
            url.contains("/t/") && !url.contains(&web.addr.to_string()),
            "{url}"
        );
        let (code, _, body) = get(LOCAL, &url, "").await?;
        assert_eq!((code, body.as_slice()), (200, &b"video"[..]));
        assert_eq!(web.heads().len(), 1);
        // The receiver does not get the cookie or the web URL in a header: the relay passes only its list.
        let (code, head, _) = get(LOCAL, &url, "").await?;
        assert!(code == 200 && !head.contains("id=1"), "{head}");
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        push(&mut peer, 1, "IDLE", Some("FINISHED")).await?;
        let st = until(&mut s, "terminal", |s| s.state.is_terminal()).await?;
        assert_eq!(st.end, Some("finished"));
        Ok(())
    }

    /// IT-WEB-001: an HLS URL plays from the start position. The receiver gets the rewritten playlist and the
    /// segment through the relay. A variant playlist with the type of a segment and no `.m3u8` name is still
    /// rewritten.
    #[tokio::test]
    async fn it_web_001_hls_plays_from_the_start() -> io::Result<()> {
        use crate::webfetch::Class;
        let web = web_server(|p, _| match p {
            "/m.m3u8" => (
                200,
                "Content-Type: application/vnd.apple.mpegurl\r\n".into(),
                b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\n/x\n".to_vec(),
            ),
            "/x" => (
                200,
                "Content-Type: video/mp2t\r\n".into(),
                b"#EXTM3U\n#EXTINF:4,\nhttp://192.168.0.1/s0.ts\n#EXTINF:4,\n/s1.ts\n#EXT-X-ENDLIST\n".to_vec(),
            ),
            "/s1.ts" => (200, "Content-Type: application/vnd.apple.mpegurl\r\n".into(), b"\x47segment".to_vec()),
            _ => (404, String::new(), Vec::new()),
        })
        .await?;
        let fake = FakeCast::start().await?;
        let (_s, _peer, m, url) = web_cast(
            &fake,
            &format!("http://{}/m.m3u8", web.addr),
            "hls",
            &[],
            None,
            web_fetcher(&[], &[(web.addr, Class::Public)]),
        )
        .await?;
        assert_eq!(m.payload["currentTime"], 12.5);
        assert_eq!(m.payload["media"]["contentType"], "application/x-mpegURL");
        let (code, _, top) = get(LOCAL, &url, "").await?;
        assert_eq!(
            (code, String::from_utf8_lossy(&top).as_ref()),
            (200, "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nu0.m3u8\n")
        );
        let (code, _, media) = get(LOCAL, &sibling(&url, "u0.m3u8"), "").await?;
        let media = String::from_utf8_lossy(&media).into_owned();
        assert_eq!(code, 200);
        assert!(
            !media.contains("192.168") && !media.contains("http"),
            "{media}"
        );
        assert_eq!(
            media,
            "#EXTM3U\n#EXTINF:4,\nu1.ts\n#EXTINF:4,\nu2.ts\n#EXT-X-ENDLIST\n"
        );
        // A segment never has a playlist type, also when the web server says so: its type is from its bytes.
        let (code, head, seg) = get(LOCAL, &sibling(&url, "u2.ts"), "").await?;
        assert_eq!((code, seg.as_slice()), (200, &b"\x47segment"[..]));
        assert!(!head.contains("mpegurl"), "{head}");
        assert!(
            head.to_ascii_lowercase()
                .contains("content-type: video/mp2t"),
            "{head}"
        );
        // The name with another ending is not known.
        assert_eq!(get(LOCAL, &sibling(&url, "u2"), "").await?.0, 404);
        // u1 is on a home network address, and the page is not: refused before a connect.
        assert_eq!(get(LOCAL, &sibling(&url, "u1.ts"), "").await?.0, 502);
        Ok(())
    }

    /// IT-WEB-001: a site with no endings in its paths and `image/jpeg` on each answer (the sjurygg2go case). The
    /// receiver gets names with endings (`.m3u8`, `.mp4` for EXT-X-MAP, `.m4s` for an fMP4 segment, `.ts`, none
    /// for a key) and the type from the first bytes of each part. A name with another ending gives 404.
    #[tokio::test]
    async fn it_web_001_site_without_endings() -> io::Result<()> {
        use crate::webfetch::Class;
        const JPEG: &str = "Content-Type: image/jpeg\r\n";
        let web = web_server(|p, _| {
            let body: &[u8] = match p {
                "/m" => b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\n/f\n#EXT-X-STREAM-INF:BANDWIDTH=2\n/t\n",
                "/f" => b"#EXTM3U\n#EXT-X-MAP:URI=\"/i\"\n#EXT-X-KEY:METHOD=AES-128,URI=\"/k\"\n#EXTINF:4,\n/s\n#EXT-X-ENDLIST\n",
                "/t" => b"#EXTM3U\n#EXTINF:4,\n/g\n#EXTINF:4,\n/a\n#EXT-X-ENDLIST\n",
                "/i" => b"\0\0\0\x18ftypisom\0\0\0\0",
                "/s" => b"\0\0\0\x10moof\0\0\0\0",
                "/g" => b"\x47\x40\x00\x10\0\0\0\0",
                "/a" => b"\xff\xf1\x50\x80\0\0\0\0",
                "/k" => b"0123456789abcdef",
                _ => return (404, String::new(), Vec::new()),
            };
            (200, JPEG.into(), body.to_vec())
        })
        .await?;
        let fake = FakeCast::start().await?;
        let (_s, _peer, _, url) = web_cast(
            &fake,
            &format!("http://{}/m", web.addr),
            "hls",
            &[],
            None,
            web_fetcher(&[], &[(web.addr, Class::Public)]),
        )
        .await?;
        let text = |b: Vec<u8>| String::from_utf8_lossy(&b).into_owned();
        let (code, _, top) = get(LOCAL, &url, "").await?;
        assert_eq!(
            (code, text(top)),
            (200, "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nu0.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2\nu1.m3u8\n".into())
        );
        let (_, _, f) = get(LOCAL, &sibling(&url, "u0.m3u8"), "").await?;
        assert_eq!(
            text(f),
            "#EXTM3U\n#EXT-X-MAP:URI=\"u2.mp4\"\n#EXT-X-KEY:METHOD=AES-128,URI=\"u3\"\n#EXTINF:4,\nu4.m4s\n#EXT-X-ENDLIST\n"
        );
        let (_, _, t) = get(LOCAL, &sibling(&url, "u1.m3u8"), "").await?;
        assert_eq!(
            text(t),
            "#EXTM3U\n#EXTINF:4,\nu5.ts\n#EXTINF:4,\nu6.ts\n#EXT-X-ENDLIST\n"
        );
        for (name, ty) in [
            ("u2.mp4", "video/mp4"),
            ("u4.m4s", "video/mp4"),
            ("u5.ts", "video/mp2t"),
            ("u6.ts", "audio/aac"),
            ("u3", "application/octet-stream"),
        ] {
            let (code, head, _) = get(LOCAL, &sibling(&url, name), "").await?;
            assert_eq!(code, 200, "{name}");
            assert!(
                head.contains(&format!("content-type: {ty}\r\n")),
                "{name}: {head}"
            );
            assert!(!head.contains("image/jpeg"), "{name}: {head}");
        }
        for wrong in ["u2", "u2.m4s", "u4.ts", "u5", "u3.ts", "u0", "u0.ts"] {
            assert_eq!(
                get(LOCAL, &sibling(&url, wrong), "").await?.0,
                404,
                "{wrong}"
            );
        }
        Ok(())
    }

    /// IT-WEB-001: a `file` item whose body is a playlist does not reach the receiver.
    #[tokio::test]
    async fn it_web_001_file_that_is_a_playlist_fails() -> io::Result<()> {
        use crate::webfetch::Class;
        let web = web_server(|_, _| {
            (
                200,
                "Content-Type: video/mp4\r\n".into(),
                b"\xef\xbb\xbf #EXTM3U\nhttp://192.168.0.1/a.ts\n".to_vec(),
            )
        })
        .await?;
        let fake = FakeCast::start().await?;
        let (_s, _peer, m, url) = web_cast(
            &fake,
            &format!("http://{}/v.m3u8", web.addr),
            "file",
            &[],
            None,
            web_fetcher(&[], &[(web.addr, Class::Public)]),
        )
        .await?;
        assert_eq!(m.payload["media"]["contentType"], "video/mp4");
        let (code, _, body) = get(LOCAL, &url, "").await?;
        assert_eq!((code, body.is_empty()), (502, true));
        Ok(())
    }

    /// IT-WEB-002: a position change reaches the client within 2 s, and the end gives the reason and the last
    /// position.
    #[tokio::test]
    async fn it_web_002_position_and_end() -> io::Result<()> {
        use crate::webfetch::Class;
        let web = web_server(|_, _| (200, String::new(), b"video".to_vec())).await?;
        let fake = FakeCast::start().await?;
        let (mut s, mut peer, m, _) = web_cast(
            &fake,
            &format!("http://{}/v.mp4", web.addr),
            "file",
            &[],
            None,
            web_fetcher(&[], &[(web.addr, Class::Public)]),
        )
        .await?;
        peer.reply(&m, media_status_at(1, "PLAYING", 30.0, 1.0))
            .await?;
        let t = std::time::Instant::now();
        until(&mut s, "position 30", |s| s.position == 30.0).await?;
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        let mut idle = media_status_at(1, "IDLE", 31.0, 1.0);
        idle["status"][0]["idleReason"] = json!("FINISHED");
        peer.send(NS_MEDIA, TRANSPORT_ID, "*", idle).await?;
        let st = until(&mut s, "terminal", |s| s.state.is_terminal()).await?;
        assert_eq!((st.end, st.position), (Some("finished"), 31.0));
        Ok(())
    }

    /// IT-WEB-011: redirects to the loopback, to the metadata address, to the router, and a name that resolves
    /// first to a public address and then to the loopback. Each cast fails, and the targets get no request.
    #[tokio::test]
    async fn it_web_011_redirects_and_rebinding_fail() -> io::Result<()> {
        use crate::webfetch::Class;
        let target = web_server(no_answer).await?;
        let t = target.addr;
        let web = web_server(move |p, _| match p {
            "/loop" => (302, format!("Location: http://{t}/\r\n"), Vec::new()),
            "/meta" => (
                302,
                "Location: http://169.254.169.254/latest\r\n".into(),
                Vec::new(),
            ),
            "/router" => (302, "Location: http://192.168.0.1/\r\n".into(), Vec::new()),
            _ => (200, String::new(), b"video".to_vec()),
        })
        .await?;
        let v = web.addr;
        let rebind = web_server_on(SocketAddr::new([127, 0, 0, 2].into(), v.port())).await?;
        let names = [("rebind.test", vec![vec![v], vec![rebind.addr]])];
        let fake = FakeCast::start().await?;
        for p in ["/loop", "/meta", "/router"] {
            let (_s, _peer, _, url) = web_cast(
                &fake,
                &format!("http://{v}{p}"),
                "file",
                &[],
                None,
                web_fetcher(&names, &[(v, Class::Public)]),
            )
            .await?;
            assert_eq!(get(LOCAL, &url, "").await?.0, 502, "{p}");
        }
        let (_s, _peer, _, url) = web_cast(
            &fake,
            &format!("http://rebind.test:{}/v", v.port()),
            "file",
            &[],
            None,
            web_fetcher(&names, &[(v, Class::Public)]),
        )
        .await?;
        assert_eq!(get(LOCAL, &url, "").await?.0, 200, "the first answer");
        assert_eq!(get(LOCAL, &url, "").await?.0, 502, "the second answer");
        assert!(target.heads().is_empty() && rebind.heads().is_empty());
        // The control: the target answers when the test list allows it.
        let (_s, _peer, _, url) = web_cast(
            &fake,
            &format!("http://{t}/"),
            "file",
            &[],
            None,
            web_fetcher(&[], &[(t, Class::Public)]),
        )
        .await?;
        assert_eq!(get(LOCAL, &url, "").await?.0, 200);
        assert_eq!(target.heads().len(), 1);
        Ok(())
    }

    async fn web_server_on(bind: SocketAddr) -> io::Result<crate::webfetch::tests::Server> {
        crate::webfetch::tests::Server::start_on(bind, None, Box::new(no_answer)).await
    }

    /// IT-WEB-012: a self-signed certificate and one for another name fail with a certificate error in the log;
    /// the certificate of the test CA for the name works.
    #[tokio::test]
    async fn it_web_012_certificates_are_checked() -> io::Result<()> {
        use crate::webfetch::{
            Class,
            tests::{Server, acceptor, fetcher},
        };
        let logs = logs();
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/testdata/webtls");
        let mut roots = tokio_rustls::rustls::RootCertStore::empty();
        roots
            .add(std::fs::read(dir.join("ca.der"))?.into())
            .map_err(io::Error::other)?;
        let fake = FakeCast::start().await?;
        for (cert, code) in [("good", 200), ("self", 502), ("wrong", 502)] {
            let web = Server::start_full(Some(acceptor(cert)?), Box::new(no_answer)).await?;
            let (_s, _peer, _, url) = web_cast(
                &fake,
                &format!("https://web.test:{}/v.mp4", web.addr.port()),
                "file",
                &[],
                None,
                fetcher(
                    roots.clone(),
                    &[("web.test", vec![vec![web.addr]])],
                    &[(web.addr, Class::Public)],
                ),
            )
            .await?;
            assert_eq!(get(LOCAL, &url, "").await?.0, code, "{cert}");
        }
        let l = logs.0.lock().map(|l| l.join("\n")).unwrap_or_default();
        assert!(
            l.contains("the fetch failed: the certificate is not for this name"),
            "{l}"
        );
        // The text of rustls holds the names of the certificate; the log does not.
        assert!(!l.contains("other.test") && !l.contains("web.test"), "{l}");
        Ok(())
    }

    /// IT-WEB-020: a page and a video on home network addresses play. A public page with a video on the home
    /// network fails, also through a redirect or as a URI of a playlist; the home network server gets no request. The
    /// redirect and the playlist of a public server fail from a home page too.
    #[tokio::test]
    async fn it_web_020_home_network_only_from_a_home_page() -> io::Result<()> {
        use crate::webfetch::Class;
        let lan = web_server(|_, _| (200, String::new(), b"lan".to_vec())).await?;
        let l = lan.addr;
        let web = web_server(move |p, _| match p {
            "/r" => (302, format!("Location: http://{l}/v\r\n"), Vec::new()),
            _ => (
                200,
                String::new(),
                format!("#EXTM3U\n#EXTINF:4,\nhttp://{l}/s.ts\n").into_bytes(),
            ),
        })
        .await?;
        let w = web.addr;
        let classes = [(l, Class::Private), (w, Class::Public)];
        let lan_page = format!("http://{l}/watch");
        let pub_page = format!("http://{w}/watch");
        let fake = FakeCast::start().await?;
        let (_s, _peer, _, url) = web_cast(
            &fake,
            &format!("http://{l}/v"),
            "file",
            &[],
            Some(&lan_page),
            web_fetcher(&[], &classes),
        )
        .await?;
        assert_eq!(get(LOCAL, &url, "").await?.0, 200, "home page, home video");
        let n = lan.heads().len();
        for (page, video, kind, name) in [
            (&pub_page, format!("http://{l}/v"), "file", None),
            (&pub_page, format!("http://{w}/r"), "file", None),
            (
                &pub_page,
                format!("http://{w}/m.m3u8"),
                "hls",
                Some("u0.ts"),
            ),
            (&lan_page, format!("http://{w}/r"), "file", None),
            (
                &lan_page,
                format!("http://{w}/m.m3u8"),
                "hls",
                Some("u0.ts"),
            ),
        ] {
            let (_s, _peer, _, url) = web_cast(
                &fake,
                &video,
                kind,
                &[],
                Some(page),
                web_fetcher(&[], &classes),
            )
            .await?;
            let url = match name {
                Some(n) => {
                    assert_eq!(get(LOCAL, &url, "").await?.0, 200, "the playlist");
                    sibling(&url, n)
                }
                None => url,
            };
            assert_eq!(get(LOCAL, &url, "").await?.0, 502, "{page} {video}");
        }
        assert_eq!(
            lan.heads().len(),
            n,
            "the home network server got a request"
        );
        Ok(())
    }

    /// IT-WEB-030: the headers of the call go to the video server only. A redirect to another port gets no
    /// cookie, a `Set-Cookie` of a redirect is not used, and the receiver gets no cookie. No cookie value is in the
    /// log, the command line or the environment of the daemon process.
    #[tokio::test]
    async fn it_web_030_cookies_stay_with_the_video_server() -> io::Result<()> {
        use crate::webfetch::Class;
        let logs = logs();
        let other = web_server(no_answer).await?;
        let o = other.addr;
        let web = web_server(move |p, _| match p {
            "/away" => (
                302,
                format!("Location: http://{o}/v\r\nSet-Cookie: hop=secret-hop\r\n"),
                Vec::new(),
            ),
            _ => (
                200,
                "Set-Cookie: s=secret-set\r\n".into(),
                b"video".to_vec(),
            ),
        })
        .await?;
        let w = web.addr;
        let classes = [(w, Class::Public), (o, Class::Public)];
        let fake = FakeCast::start().await?;
        let cookie = [
            ("Cookie", "id=secret-cookie"),
            ("Referer", "https://page.test/"),
        ];
        let (_s, _peer, _, url) = web_cast(
            &fake,
            &format!("http://{w}/v.mp4"),
            "file",
            &cookie,
            None,
            web_fetcher(&[], &classes),
        )
        .await?;
        let (code, head, _) = get(LOCAL, &url, "").await?;
        assert_eq!(code, 200);
        assert!(!head.contains("secret"), "the receiver got: {head}");
        assert!(web.heads().iter().all(|h| h.contains("secret-cookie")));
        let (_s2, _peer2, _, url) = web_cast(
            &fake,
            &format!("http://{w}/away"),
            "file",
            &cookie,
            None,
            web_fetcher(&[], &classes),
        )
        .await?;
        let (code, head, _) = get(LOCAL, &url, "").await?;
        assert!(code == 200 && !head.contains("secret"), "{head}");
        let heads = other.heads();
        assert_eq!(heads.len(), 1);
        assert!(!heads[0].contains("secret"), "{}", heads[0]);
        let l = logs.0.lock().map(|l| l.join("\n")).unwrap_or_default();
        assert!(!l.contains("secret"), "{l}");
        // The session writes no file with the cookie: not in the runtime folder (the HLS folders of transcodes).
        // The daemon has no state folder; the settings file is checked in `it_web_001_cast_url`.
        if let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR") {
            no_file_has(
                std::path::Path::new(&rt).join("sjurygg").as_path(),
                "secret-cookie",
            )?;
        }
        for f in ["/proc/self/cmdline", "/proc/self/environ"] {
            let b = std::fs::read(f)?;
            assert!(
                !String::from_utf8_lossy(&b).contains("secret-cookie"),
                "{f}"
            );
        }
        Ok(())
    }

    async fn playing(fake: &FakeCast, s: &mut Session) -> io::Result<Peer> {
        let mut peer = accept(fake).await?;
        let (m, _, _, _) = load(&mut peer).await?;
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        until(s, "Playing", |s| s.state == State::Playing).await?;
        Ok(peer)
    }

    async fn next_error(s: &mut Session) -> io::Result<ErrorInfo> {
        tokio::time::timeout(WAIT, s.errors.recv())
            .await
            .map_err(err)?
            .ok_or_else(|| err("no error"))
    }

    /// A MEDIA_STATUS IDLE with the reason ERROR at `current_time`.
    fn idle_error_at(id: i64, current_time: f64) -> serde_json::Value {
        let mut v = media_status_at(id, "IDLE", current_time, 1.0);
        v["status"][0]["idleReason"] = "ERROR".into();
        v
    }

    /// An IDLE ERROR before the last 10 s of the item shows `ItemStopped` with the title and
    /// the device's reason, and the next item plays. The fake item is 60 s.
    #[tokio::test]
    async fn it_cst_004_error_in_the_middle_shows_and_goes_on() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4", "b.mp4"])?);
        let mut peer = playing(&fake, &mut s).await?;
        peer.send(
            NS_MEDIA,
            TRANSPORT_ID,
            "*",
            media_status_at(1, "PLAYING", 30.0, 1.0),
        )
        .await?;
        peer.send(NS_MEDIA, TRANSPORT_ID, "*", idle_error_at(1, 0.0))
            .await?;
        let e = next_error(&mut s).await?;
        assert_eq!(
            (e.kind, e.item, e.reason.as_str()),
            (
                SessionError::ItemStopped,
                Some(0),
                "the TV reported an error"
            )
        );
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "b.mp4");
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        until(&mut s, "item 2 plays", |s| {
            s.state == State::Playing && s.current == Some(1)
        })
        .await?;
        Ok(())
    }

    /// An IDLE ERROR in the last 10 s is the normal end, also when the IDLE status says 0 s. No error.
    #[tokio::test]
    async fn it_cst_004_error_near_the_end_is_the_normal_end() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4", "b.mp4"])?);
        let mut peer = playing(&fake, &mut s).await?;
        peer.send(
            NS_MEDIA,
            TRANSPORT_ID,
            "*",
            media_status_at(1, "PLAYING", 55.0, 1.0),
        )
        .await?;
        peer.send(NS_MEDIA, TRANSPORT_ID, "*", idle_error_at(1, 0.0))
            .await?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "b.mp4");
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        let st = until(&mut s, "item 2 plays", |s| {
            s.state == State::Playing && s.current == Some(1)
        })
        .await?;
        assert_eq!(st.error, None);
        assert!(s.errors.try_recv().is_err(), "no error");
        Ok(())
    }

    /// A transcoded item of `secs` seconds: VOD with `HEVC_10BIT`, live with a copied H.264 video.
    fn transcoded(dir: &Path, vod: bool, secs: u32) -> io::Result<PathBuf> {
        use crate::transcode::it::{HEVC_10BIT, make};
        let p = dir.join(if vod { "vod.mkv" } else { "live.mkv" });
        let h264 = [
            "-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p", "-g", "25",
        ];
        make(&p, "320x240", secs, if vod { HEVC_10BIT } else { &h264 })?;
        Ok(p)
    }

    /// A VOD transcode has the probed duration, so an IDLE ERROR at 5 s of 30 s shows
    /// `ItemStopped`. It is the last item: the session ends as after the last item.
    #[tokio::test]
    async fn it_cst_004_error_in_a_vod_transcode_shows() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, vec![transcoded(dir.path(), true, 30)?]);
        let mut peer = accept(&fake).await?;
        let (m, _, url, _) = load(&mut peer).await?;
        assert!(!url.is_empty());
        peer.reply(&m, media_status_at(1, "PLAYING", 5.0, 1.0))
            .await?;
        let st = until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        assert!(st.transcode && st.duration.is_some(), "{st:?}");
        peer.send(NS_MEDIA, TRANSPORT_ID, "*", idle_error_at(1, 0.0))
            .await?;
        assert_eq!(next_error(&mut s).await?.kind, SessionError::ItemStopped);
        until(&mut s, "the end", |s| s.state.is_terminal()).await?;
        Ok(())
    }

    /// In a live transcode an IDLE ERROR is the normal end. No error.
    #[tokio::test]
    async fn it_cst_004_error_in_a_live_transcode_is_the_normal_end() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, vec![transcoded(dir.path(), false, 30)?]);
        let mut peer = accept(&fake).await?;
        let (m, _, url, _) = load(&mut peer).await?;
        assert_live(&url).await?;
        peer.reply(&m, media_status_at(1, "PLAYING", 5.0, 1.0))
            .await?;
        until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        peer.send(NS_MEDIA, TRANSPORT_ID, "*", idle_error_at(1, 0.0))
            .await?;
        let st = until(&mut s, "the end", |s| s.state.is_terminal()).await?;
        assert_eq!(st.error, None);
        assert!(s.errors.try_recv().is_err(), "no error");
        Ok(())
    }

    /// An item with no duration (a Matroska file written to a pipe, and a status with
    /// no duration) ends normally on an IDLE ERROR. No error.
    #[tokio::test]
    async fn it_cst_004_error_with_no_duration_is_the_normal_end() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let p = dir.path().join("nodur.mkv");
        let out = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc=duration=2:size=160x120:rate=25")
            .args([
                "-c:v", "libx264", "-pix_fmt", "yuv420p", "-f", "matroska", "pipe:1",
            ])
            .output()?;
        assert!(out.status.success());
        std::fs::write(&p, out.stdout)?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, vec![p]);
        let mut peer = accept(&fake).await?;
        let (m, _, _, _) = load(&mut peer).await?;
        let mut playing = media_status_at(1, "PLAYING", 0.5, 1.0);
        playing["status"][0]["media"] = serde_json::json!({});
        peer.reply(&m, playing).await?;
        let st = until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        assert_eq!(st.duration, None, "{st:?}");
        peer.send(NS_MEDIA, TRANSPORT_ID, "*", idle_error_at(1, 0.0))
            .await?;
        let st = until(&mut s, "the end", |s| s.state.is_terminal()).await?;
        assert_eq!(st.error, None);
        assert!(s.errors.try_recv().is_err(), "no error");
        Ok(())
    }

    /// An IDLE ERROR while the item loads stays `ItemFailed`, then the next item loads.
    #[tokio::test]
    async fn it_cst_004_error_while_loading_stays_item_failed() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4", "b.mp4"])?);
        let mut peer = accept(&fake).await?;
        let (m, _, _, _) = load(&mut peer).await?;
        peer.reply(&m, idle_error_at(1, 0.0)).await?;
        let e = next_error(&mut s).await?;
        assert_eq!(
            (e.kind, e.item, e.reason.as_str()),
            (
                SessionError::ItemFailed,
                Some(0),
                "the device stopped the item with an error"
            )
        );
        assert_eq!(load(&mut peer).await?.1, "b.mp4");
        Ok(())
    }

    /// An IDLE ERROR of a paused item at 30 s of 60 s ends the item as in Playing:
    /// `ItemStopped`, then the next item plays.
    #[tokio::test]
    async fn it_cst_004_error_in_a_paused_item_shows_and_goes_on() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4", "b.mp4"])?);
        let mut peer = playing(&fake, &mut s).await?;
        peer.send(
            NS_MEDIA,
            TRANSPORT_ID,
            "*",
            media_status_at(1, "PAUSED", 30.0, 1.0),
        )
        .await?;
        until(&mut s, "Paused", |s| {
            matches!(s.state, State::Paused { .. })
        })
        .await?;
        peer.send(NS_MEDIA, TRANSPORT_ID, "*", idle_error_at(1, 0.0))
            .await?;
        let e = next_error(&mut s).await?;
        assert_eq!((e.kind, e.item), (SessionError::ItemStopped, Some(0)));
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "b.mp4");
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        until(&mut s, "item 2 plays", |s| {
            s.state == State::Playing && s.current == Some(1)
        })
        .await?;
        Ok(())
    }

    /// fcastend: one connection of a fake FCast v3 receiver. It answers Version with 3 and Ping with Pong.
    struct FcastPeer(tokio::net::TcpStream);

    impl FcastPeer {
        async fn send(&mut self, op: u8, body: serde_json::Value) -> io::Result<()> {
            use tokio::io::AsyncWriteExt;
            let body = body.to_string();
            let mut p = u32::try_from(body.len() + 1)
                .map_err(err)?
                .to_le_bytes()
                .to_vec();
            p.push(op);
            p.extend_from_slice(body.as_bytes());
            self.0.write_all(&p).await
        }

        /// Reads until the next Play (opcode 1) and returns its body.
        async fn play(&mut self) -> io::Result<serde_json::Value> {
            self.expect(1).await
        }

        /// Reads until the next packet with `op` and returns its body (null when it has none).
        async fn expect(&mut self, op: u8) -> io::Result<serde_json::Value> {
            use tokio::io::AsyncReadExt;
            let read = async {
                loop {
                    let mut head = [0u8; 5];
                    self.0.read_exact(&mut head).await?;
                    let n = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize;
                    let mut body = vec![0u8; n.saturating_sub(1)];
                    self.0.read_exact(&mut body).await?;
                    match head[4] {
                        o if o == op && body.is_empty() => return Ok(serde_json::Value::Null),
                        o if o == op => return serde_json::from_slice(&body).map_err(err),
                        11 => self.send(11, serde_json::json!({ "version": 3 })).await?,
                        12 => self.send(13, serde_json::Value::Null).await?,
                        _ => {}
                    }
                }
            };
            tokio::time::timeout(WAIT, read)
                .await
                .map_err(|_| err(format!("no opcode {op}")))?
        }

        /// A PlaybackUpdate: `state` 0 is idle, 1 is playing. The item is 60 s.
        async fn update(&mut self, state: u8, time: f64) -> io::Result<()> {
            let body = serde_json::json!({
                "generationTime": 1, "state": state, "time": time, "duration": 60.0, "speed": 1.0
            });
            self.send(6, body).await
        }

        /// What Receiver Desktop 3.0.4 sends on v3 when the stream breaks: an idle update at 0 s, then the error.
        async fn fail(&mut self) -> io::Result<()> {
            self.update(0, 0.0).await?;
            self.send(
                9,
                serde_json::json!({ "message": "Could not read from resource." }),
            )
            .await
        }
    }

    /// A session of `names` on a fake FCast v3 receiver, and the receiver's connection.
    async fn fcast_session(dir: &Path, names: &[&str]) -> io::Result<(Session, FcastPeer)> {
        fcast_files(media(dir, names)?, |_| {}).await
    }

    /// The same with `files` and a change of the settings.
    async fn fcast_files(
        files: Vec<PathBuf>,
        f: impl FnOnce(&mut SessionConfig),
    ) -> io::Result<(Session, FcastPeer)> {
        let l = tokio::net::TcpListener::bind((LOCAL, 0)).await?;
        let target = Target {
            name: "fake".into(),
            protocol: Protocol::Fcast,
            addr: l.local_addr()?,
            txt: HashMap::new(),
        };
        let mut cfg = SessionConfig::new(DeviceModel::ChromecastGen3.capabilities());
        cfg.retry_delay = Duration::from_millis(100);
        f(&mut cfg);
        let s = spawn(target, items(files), Http::new(0), cfg);
        let (c, _) = tokio::time::timeout(WAIT, l.accept())
            .await
            .map_err(|_| err("no connect"))??;
        Ok((s, FcastPeer(c)))
    }

    /// fcastend: an FCast playback error at 30 s of 60 s ends the item as a Cast IDLE ERROR does: `ItemStopped` with
    /// the receiver's text, then the next item plays. Paused counts the same.
    #[tokio::test]
    async fn it_cst_004_fcast_error_in_the_middle_shows_and_goes_on() -> io::Result<()> {
        for paused in [false, true] {
            let dir = tempfile::tempdir()?;
            let (mut s, mut peer) = fcast_session(dir.path(), &["a.mp4", "b.mp4"]).await?;
            peer.play().await?;
            peer.update(1, 30.0).await?;
            until(&mut s, "Playing", |s| s.state == State::Playing).await?;
            if paused {
                peer.update(2, 30.0).await?;
                until(&mut s, "Paused", |s| {
                    matches!(s.state, State::Paused { .. })
                })
                .await?;
            }
            peer.fail().await?;
            let e = next_error(&mut s).await?;
            assert_eq!(
                (e.kind, e.item, e.reason.as_str()),
                (
                    SessionError::ItemStopped,
                    Some(0),
                    "Could not read from resource."
                ),
                "paused {paused}"
            );
            let m = peer.play().await?;
            assert_eq!(m["metadata"]["title"], "b.mp4");
            peer.update(1, 1.0).await?;
            until(&mut s, "item 2 plays", |s| {
                s.state == State::Playing && s.current == Some(1)
            })
            .await?;
            assert!(s.errors.try_recv().is_err(), "one error only");
        }
        Ok(())
    }

    /// fcastend B2: after a failed item, a user Stop of the next item reaches the receiver and stops the session.
    #[tokio::test]
    async fn it_cst_004_fcast_stop_after_a_failed_item() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut s, mut peer) = fcast_session(dir.path(), &["a.mp4", "b.mp4"]).await?;
        peer.play().await?;
        peer.update(1, 30.0).await?;
        until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        peer.fail().await?;
        assert_eq!(next_error(&mut s).await?.kind, SessionError::ItemStopped);
        peer.play().await?;
        peer.update(1, 1.0).await?;
        until(&mut s, "item 2 plays", |s| {
            s.state == State::Playing && s.current == Some(1)
        })
        .await?;
        s.commands.send(SessionCommand::Stop).await.map_err(err)?;
        peer.expect(4).await?;
        let st = until(&mut s, "Stopped", |s| s.state.is_terminal()).await?;
        assert_eq!(st.state, State::Stopped);
        Ok(())
    }

    /// fcastend: an FCast playback error in the middle of the last item shows `ItemStopped`, and the session ends as
    /// after the last item.
    #[tokio::test]
    async fn it_cst_004_fcast_error_in_the_last_item() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut s, mut peer) = fcast_session(dir.path(), &["a.mp4"]).await?;
        peer.play().await?;
        peer.update(1, 30.0).await?;
        until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        peer.fail().await?;
        assert_eq!(next_error(&mut s).await?.kind, SessionError::ItemStopped);
        until(&mut s, "the end", |s| s.state.is_terminal()).await?;
        assert!(s.errors.try_recv().is_err(), "one error only");
        Ok(())
    }

    /// fcastend: an FCast playback error in the last 10 s is the normal end. No error, and the next item plays.
    #[tokio::test]
    async fn it_cst_004_fcast_error_near_the_end_is_the_normal_end() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut s, mut peer) = fcast_session(dir.path(), &["a.mp4", "b.mp4"]).await?;
        peer.play().await?;
        peer.update(1, 55.0).await?;
        until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        peer.fail().await?;
        assert_eq!(peer.play().await?["metadata"]["title"], "b.mp4");
        peer.update(1, 1.0).await?;
        let st = until(&mut s, "item 2 plays", |s| {
            s.state == State::Playing && s.current == Some(1)
        })
        .await?;
        assert_eq!(st.error, None);
        assert!(s.errors.try_recv().is_err(), "no error");
        Ok(())
    }

    /// fcastend: an FCast playback error while the item loads stays `ItemFailed`, then the next item loads.
    #[tokio::test]
    async fn it_cst_004_fcast_error_while_loading_stays_item_failed() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut s, mut peer) = fcast_session(dir.path(), &["a.mp4", "b.mp4"]).await?;
        peer.play().await?;
        peer.fail().await?;
        let e = next_error(&mut s).await?;
        assert_eq!((e.kind, e.item), (SessionError::ItemFailed, Some(0)));
        assert_eq!(peer.play().await?["metadata"]["title"], "b.mp4");
        Ok(())
    }

    /// An IDLE FINISHED of a buffering item ends it normally: no error, and the next item plays.
    #[tokio::test]
    async fn it_cst_004_finished_in_a_buffering_item_goes_on() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4", "b.mp4"])?);
        let mut peer = playing(&fake, &mut s).await?;
        push(&mut peer, 1, "BUFFERING", None).await?;
        until(&mut s, "Buffering", |s| s.state == State::Buffering).await?;
        push(&mut peer, 1, "IDLE", Some("FINISHED")).await?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "b.mp4");
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        until(&mut s, "item 2 plays", |s| {
            s.state == State::Playing && s.current == Some(1)
        })
        .await?;
        assert!(s.errors.try_recv().is_err(), "no error");
        Ok(())
    }

    /// An IDLE CANCELLED of a paused item is a stop.
    #[tokio::test]
    async fn it_cst_004_cancelled_in_a_paused_item_stops() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4", "b.mp4"])?);
        let mut peer = playing(&fake, &mut s).await?;
        push(&mut peer, 1, "PAUSED", None).await?;
        until(&mut s, "Paused", |s| {
            matches!(s.state, State::Paused { .. })
        })
        .await?;
        push(&mut peer, 1, "IDLE", Some("CANCELLED")).await?;
        let st = until(&mut s, "Stopped", |s| s.state.is_terminal()).await?;
        assert_eq!((st.state, st.error), (State::Stopped, None));
        Ok(())
    }

    /// REQ-NET-011 on Google Cast: the receiver answers the LOAD only after its fetch. A LOAD_FAILED or no answer
    /// from a device that never connected is `FetchBlocked` (with the address, no item), not `ItemFailed`. The queue
    /// goes on as after an item error.
    #[tokio::test]
    async fn it_net_011_load_failed_or_no_answer_without_fetch() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start_with(
            fake.addr()?,
            media(dir.path(), &["a.mp4", "b.mp4"])?,
            Http::new(0),
            |c| c.cast.request_timeout = Duration::from_millis(500),
        );
        let mut peer = accept(&fake).await?;
        let (m, _, url, _) = load(&mut peer).await?;
        peer.reply(
            &m,
            json!({"type": "LOAD_FAILED", "reason": "MEDIA_SRC_NOT_SUPPORTED"}),
        )
        .await?;
        let e = next_error(&mut s).await?;
        assert_eq!((e.kind, e.item), (SessionError::FetchBlocked, None));
        assert_eq!(Some(e.reason.as_str()), url.split('/').nth(2), "{url}");

        // b.mp4: no answer at all. The request time limit ends the load.
        let (_, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "b.mp4");
        let e = next_error(&mut s).await?;
        assert_eq!((e.kind, e.item), (SessionError::FetchBlocked, None));
        assert_eq!(s.state.borrow().current, Some(1));
        Ok(())
    }

    /// REQ-NET-011: a lost connection, a Stop and the next item end the fetch timer of the load before. Without a
    /// fetch, the timer of the next item still runs out, one `fetch_wait` after that load.
    #[tokio::test]
    async fn it_net_011_timer_ends_with_reconnect_stop_and_next() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let wait = Duration::from_millis(400);
        let with_wait = |c: &mut SessionConfig| c.fetch_wait = wait;

        let fake = FakeCast::start().await?;
        let mut s = start_with(
            fake.addr()?,
            media(dir.path(), &["a.mp4"])?,
            Http::new(0),
            with_wait,
        );
        drop(playing(&fake, &mut s).await?);
        until(&mut s, "Reconnecting", |s| {
            matches!(s.state, State::Reconnecting { .. })
        })
        .await?;
        tokio::time::sleep(wait * 3).await;
        let st = s.state.borrow().clone();
        assert!(matches!(st.state, State::Reconnecting { .. }), "{st:?}");
        assert!(
            st.error.is_none(),
            "a lost connection is no blocked port: {:?}",
            st.error
        );

        let fake = FakeCast::start().await?;
        let mut s = start_with(
            fake.addr()?,
            media(dir.path(), &["b.mp4"])?,
            Http::new(0),
            with_wait,
        );
        let _peer = playing(&fake, &mut s).await?;
        s.commands.send(SessionCommand::Stop).await.map_err(err)?;
        until(&mut s, "Stopped", |s| s.state == State::Stopped).await?;
        tokio::time::sleep(wait * 2).await;
        assert!(s.state.borrow().error.is_none());

        let wait = Duration::from_millis(1000);
        let fake = FakeCast::start().await?;
        let mut s = start_with(
            fake.addr()?,
            media(dir.path(), &["c.mp4", "d.mp4"])?,
            Http::new(0),
            |c| c.fetch_wait = wait,
        );
        let mut peer = playing(&fake, &mut s).await?;
        push(&mut peer, 1, "IDLE", Some("FINISHED")).await?;
        let (m, title, _, _) = load(&mut peer).await?;
        let loaded = tokio::time::Instant::now();
        assert_eq!(title, "d.mp4");
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        let st = until(&mut s, "FetchBlocked", |s| s.error.is_some()).await?;
        let after = loaded.elapsed();
        assert_eq!(st.error.map(|e| e.kind), Some(SessionError::FetchBlocked));
        assert!(
            after >= wait - Duration::from_millis(50),
            "the timer of c.mp4 ended: {after:?}"
        );
        Ok(())
    }

    /// IT-CST-006: after a lost connection the session reconnects and loads the item at the last position.
    #[tokio::test]
    async fn it_cst_006_reconnect_reloads_at_position() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4", "b.mp4"])?);
        let peer = playing(&fake, &mut s).await?;
        drop(peer);
        until(&mut s, "Reconnecting", |s| {
            matches!(s.state, State::Reconnecting { .. })
        })
        .await?;
        let mut peer = accept(&fake).await?;
        let (m, title, _, at) = load(&mut peer).await?;
        // fake-cast reports currentTime 1.5 in every MEDIA_STATUS.
        assert_eq!((title.as_str(), at), ("a.mp4", 1.5));
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        Ok(())
    }

    /// REQ-CST-008: a lost connection ends the stall count. Reconnecting longer than the limit does not stop the
    /// session: the reconnect loads the item again.
    #[tokio::test]
    async fn it_cst_008_reconnect_ends_the_stall_count() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start_with(
            fake.addr()?,
            media(dir.path(), &["a.mp4"])?,
            Http::new(0),
            |c| {
                c.stall_limit = Duration::from_millis(300);
            },
        );
        let mut peer = playing(&fake, &mut s).await?;
        push(&mut peer, 1, "BUFFERING", None).await?;
        until(&mut s, "Buffering", |s| s.state == State::Buffering).await?;
        drop(peer);
        until(&mut s, "Reconnecting", |s| {
            matches!(s.state, State::Reconnecting { .. })
        })
        .await?;
        tokio::time::sleep(Duration::from_millis(800)).await;
        let mut peer = accept(&fake).await?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "a.mp4");
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        let st = until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        assert_eq!(st.error, None);
        Ok(())
    }

    /// A Next in Reconnecting is held: the load after the reconnect is the next item, at 0 s.
    #[tokio::test]
    async fn it_cst_006_next_while_reconnecting_is_held() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4", "b.mp4"])?);
        let peer = playing(&fake, &mut s).await?;
        drop(peer);
        until(&mut s, "Reconnecting", |s| {
            matches!(s.state, State::Reconnecting { .. })
        })
        .await?;
        s.commands.send(SessionCommand::Next).await.map_err(err)?;
        let st = until(&mut s, "queue moved", |s| s.current == Some(1)).await?;
        assert!(matches!(st.state, State::Reconnecting { .. }), "{st:?}");
        let mut peer = accept(&fake).await?;
        let (_, title, _, at) = load(&mut peer).await?;
        assert_eq!((title.as_str(), at), ("b.mp4", 0.0));
        Ok(())
    }

    /// REQ-CST-006: 3 reconnect attempts, then Failed with "Device lost". The queue stays.
    #[tokio::test]
    async fn it_cst_006_three_attempts_then_device_lost() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let files = media(dir.path(), &["a.mp4", "b.mp4"])?;
        // 500 ms per attempt, so that the latest-only watch channel shows each attempt.
        let mut s = start_with(fake.addr()?, files, Http::new(0), |c| {
            c.retry_delay = Duration::from_millis(500)
        });
        let peer = playing(&fake, &mut s).await?;
        // The fake keeps its port and ends each new connection after TLS: a dropped fake frees the port, and the
        // FakeCast of a parallel test could take it and get the reconnects.
        let refuse = tokio::spawn(async move {
            while let Ok(p) = fake.accept().await {
                drop(p);
            }
        });
        drop(peer);
        let mut attempts = Vec::new();
        let st = until(&mut s, "Failed", |s| {
            if let State::Reconnecting { attempt } = s.state
                && attempts.last() != Some(&attempt)
            {
                attempts.push(attempt);
            }
            s.state == State::Failed
        })
        .await?;
        assert_eq!(attempts, [1, 2, 3]);
        assert_eq!(st.error.map(|e| e.kind), Some(SessionError::DeviceLost));
        refuse.abort();
        assert_eq!(st.queue.len(), 2);
        Ok(())
    }

    /// B4: a receiver that takes each connection and the LOAD, plays, and closes at once does not get a new load for
    /// ever: the reconnects count together.
    #[tokio::test]
    async fn b4_receiver_that_closes_after_each_load_is_lost() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4"])?);
        let loads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = loads.clone();
        let closes = tokio::spawn(async move {
            while let Ok(mut peer) = accept(&fake).await {
                if let Ok((m, ..)) = load(&mut peer).await {
                    n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let _ = peer.reply(&m, media_status(1, "PLAYING", None)).await;
                }
            }
        });
        let st = until(&mut s, "Failed", |s| s.state.is_terminal()).await?;
        closes.abort();
        assert_eq!((st.state, st.end), (State::Failed, Some("device_lost")));
        assert_eq!(st.error.map(|e| e.kind), Some(SessionError::DeviceLost));
        assert_eq!(loads.load(std::sync::atomic::Ordering::SeqCst), 4);
        Ok(())
    }

    /// REQ-CST-006: after a steady connection the attempts start again, so a long cast goes on after more than 3 lost
    /// connections.
    #[tokio::test]
    async fn it_cst_006_steady_connection_starts_the_count_again() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let files = media(dir.path(), &["a.mp4"])?;
        let mut s = start_with(fake.addr()?, files, Http::new(0), |c| {
            c.steady = Duration::ZERO;
        });
        for _ in 0..5 {
            let peer = playing(&fake, &mut s).await?;
            drop(peer);
            let st = until(&mut s, "Reconnecting", |s| s.state != State::Playing).await?;
            assert_eq!(st.state, State::Reconnecting { attempt: 1 });
        }
        Ok(())
    }

    /// Three failed connects: Failed with "Could not connect".
    #[tokio::test]
    async fn no_device_fails_after_three_attempts() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        // Not a dropped listener: a parallel test can bind its port at once.
        let addr = SocketAddr::from((LOCAL, crate::manager::tests::CLOSED));
        let mut s = start(addr, media(dir.path(), &["a.mp4"])?);
        let st = until(&mut s, "Failed", |s| s.state == State::Failed).await?;
        assert_eq!(st.error.map(|e| e.kind), Some(SessionError::ConnectFailed));
        Ok(())
    }

    /// REQ-DSC-011: a pinned FCast receiver with another certificate refuses the TLS connect. When its announced
    /// fingerprint is not the pin, the error is `KeyChanged` with the device ID, else `ConnectFailed`. No media URL
    /// reaches the receiver.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_dsc_011_new_key_fails_with_key_changed() -> io::Result<()> {
        use crate::backend::tests::{Answer, fake_fcast};
        let dir = tempfile::tempdir()?;
        for (key_changed, want) in [
            (Some("fcast:TV".to_owned()), SessionError::KeyChanged),
            (None, SessionError::ConnectFailed),
        ] {
            let (addr, seen) = fake_fcast(Answer::Tls).await?;
            let target = Target {
                name: "fake".into(),
                protocol: Protocol::Fcast,
                addr,
                txt: HashMap::from([("fp".to_owned(), crate::devices::tests::FP.to_owned())]),
            };
            let mut cfg = SessionConfig::new(DeviceModel::ChromecastGen3.capabilities());
            cfg.retry_delay = Duration::from_millis(100);
            cfg.key_changed = key_changed.clone();
            let mut s = spawn(
                target,
                items(media(dir.path(), &["a.mp4"])?),
                Http::new(0),
                cfg,
            );
            let st = until(&mut s, "Failed", |s| s.state == State::Failed).await?;
            let e = st.error.ok_or_else(|| io::Error::other("no error"))?;
            assert_eq!(e.kind, want);
            match key_changed {
                Some(id) => assert_eq!(e.reason, id),
                None => assert!(e.reason.contains("refused"), "{}", e.reason),
            }
            let sent = seen
                .lock()
                .map(|v| String::from_utf8_lossy(&v).into_owned())
                .unwrap_or_default();
            assert!(!sent.contains("a.mp4"), "no media URL");
        }
        Ok(())
    }

    /// The Default Media Receiver sends MEDIA_STATUS only when the state changes. While it plays, the
    /// position counts on at the play rate, up to the duration. It stops in PAUSED.
    #[tokio::test]
    async fn cast_position_counts_on_while_playing() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4"])?);
        let mut peer = accept(&fake).await?;
        let (m, _, _, _) = load(&mut peer).await?;
        peer.reply(&m, media_status_at(1, "PLAYING", 10.0, 1.0))
            .await?;
        // One status, then silence: the position still moves.
        until(&mut s, "position past 11 s", |s| s.position >= 11.0).await?;

        s.commands.send(SessionCommand::Pause).await.map_err(err)?;
        let m = expect(&mut peer, "PAUSE").await?;
        peer.reply(&m, media_status_at(1, "PAUSED", 12.0, 1.0))
            .await?;
        until(&mut s, "Paused at 12 s", |s| {
            matches!(s.state, State::Paused { .. }) && s.position == 12.0
        })
        .await?;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(s.state.borrow().position, 12.0, "no count while paused");

        s.commands.send(SessionCommand::Resume).await.map_err(err)?;
        let m = expect(&mut peer, "PLAY").await?;
        peer.reply(&m, media_status_at(1, "PLAYING", 12.0, 2.0))
            .await?;
        // Rate 2: the first count is 1 s or more after the status, thus 14 s or more. At rate 1 it is near 13 s.
        let st = until(&mut s, "position past 12 s", |s| s.position > 12.0).await?;
        assert!(st.position >= 14.0, "{st:?}");

        peer.send(
            NS_MEDIA,
            TRANSPORT_ID,
            "*",
            media_status_at(1, "PLAYING", 59.5, 1.0),
        )
        .await?;
        until(&mut s, "position at the duration", |s| s.position == 60.0).await?;
        Ok(())
    }

    /// A `CastBackend` connected to `fake`, with the time limits of `start_with`.
    async fn cast_backend(fake: &FakeCast) -> io::Result<(CastBackend, Peer)> {
        let target = Target {
            name: "fake".into(),
            protocol: Protocol::Cast,
            addr: fake.addr()?,
            txt: HashMap::new(),
        };
        let cfg = castv2::Config {
            ping_interval: Duration::from_secs(1),
            lost_after: Duration::from_secs(3),
            request_timeout: Duration::from_secs(5),
        };
        let (b, peer) = tokio::join!(CastBackend::connect(&target, &cfg), accept(fake));
        Ok((b.map_err(err)?, peer?))
    }

    /// The next event of `b`, in the `WAIT` time.
    async fn next(b: &mut CastBackend) -> io::Result<BackendEvent> {
        match tokio::time::timeout(WAIT, b.next_event()).await {
            Ok(Some(e)) => Ok(e),
            _ => Err(err("no backend event")),
        }
    }

    /// Replies to the next `kind` with `status` after more than one count interval.
    async fn late_reply(peer: &mut Peer, kind: &str, status: serde_json::Value) -> io::Result<()> {
        let m = expect(peer, kind).await?;
        tokio::time::sleep(Duration::from_millis(1100)).await;
        peer.reply(&m, status).await
    }

    /// A command stops the position count until the device's next status: no count of the old status comes
    /// before the reply, also when the reply comes after more than one count interval.
    #[tokio::test]
    async fn cast_command_stops_the_count() -> io::Result<()> {
        let fake = FakeCast::start().await?;
        let (mut b, mut peer) = cast_backend(&fake).await?;
        let item = PlayItem {
            url: "http://127.0.0.1:1/b.mp4".into(),
            mime: "video/mp4".into(),
            title: None,
            start: 0.0,
            text_track: None,
        };
        for round in 0..4 {
            // Each LOAD makes a new media session, as on a device.
            let (old, new) = (2 * round + 1, 2 * round + 2);
            peer.send(
                NS_MEDIA,
                TRANSPORT_ID,
                "*",
                media_status_at(old, "PLAYING", 10.0, 1.0),
            )
            .await?;
            let e = next(&mut b).await?;
            assert!(
                matches!(
                    e,
                    BackendEvent::Status {
                        state: PlayerState::Playing,
                        ..
                    }
                ),
                "{round}: {e:?}"
            );

            let (r, w) = tokio::join!(
                b.pause(),
                late_reply(
                    &mut peer,
                    "PAUSE",
                    media_status_at(old, "PAUSED", 10.5, 1.0)
                )
            );
            r.map_err(err)?;
            w?;
            let e = next(&mut b).await?;
            assert!(
                matches!(e, BackendEvent::Status { state: PlayerState::Paused, position, .. } if position == 10.5),
                "{round}: {e:?}"
            );

            peer.send(
                NS_MEDIA,
                TRANSPORT_ID,
                "*",
                media_status_at(old, "PLAYING", 10.5, 1.0),
            )
            .await?;
            next(&mut b).await?;
            let (r, w) = tokio::join!(
                b.load(&item),
                late_reply(&mut peer, "LOAD", media_status_at(new, "PLAYING", 0.0, 1.0))
            );
            r.map_err(err)?;
            w?;
            let e = next(&mut b).await?;
            assert!(
                matches!(e, BackendEvent::Status { state: PlayerState::Playing, position, .. } if position == 0.0),
                "the old item is not playing; {round}: {e:?}"
            );
        }
        Ok(())
    }

    /// A status of an older media session is dropped, also a PLAYING one, and also after
    /// a newer session ended IDLE ERROR.
    #[tokio::test]
    async fn cast_drops_status_of_an_older_media_session() -> io::Result<()> {
        let fake = FakeCast::start().await?;
        let (mut b, mut peer) = cast_backend(&fake).await?;
        let send = |id: i64, state: &'static str, idle: Option<&'static str>| {
            (NS_MEDIA, TRANSPORT_ID, "*", media_status(id, state, idle))
        };
        for (id, state, idle) in [
            (2, "PLAYING", None),
            (1, "PLAYING", None),
            (3, "IDLE", Some("ERROR")),
            (2, "IDLE", Some("FINISHED")),
            (2, "PAUSED", None),
        ] {
            let (ns, to, from, v) = send(id, state, idle);
            peer.send(ns, to, from, v).await?;
        }
        peer.push_receiver_status(&[]).await?;
        let mut seen = vec![];
        loop {
            let e = next(&mut b).await?;
            if matches!(e, BackendEvent::SessionEnded) {
                break;
            }
            seen.push(format!("{e:?}"));
        }
        // An IDLE status gives a status and an end.
        assert_eq!(seen.len(), 3, "{seen:?}");
        assert!(
            seen[0].contains("Playing") && seen[1].contains("Idle") && seen[2] == "Ended(Error)",
            "{seen:?}"
        );
        Ok(())
    }

    /// The count stops on each event that is not a status: here the app closed on the TV (no IDLE status).
    #[tokio::test]
    async fn cast_count_stops_on_session_ended() -> io::Result<()> {
        let fake = FakeCast::start().await?;
        let (mut b, mut peer) = cast_backend(&fake).await?;
        peer.send(
            NS_MEDIA,
            TRANSPORT_ID,
            "*",
            media_status_at(1, "PLAYING", 10.0, 1.0),
        )
        .await?;
        next(&mut b).await?;
        peer.push_receiver_status(&[]).await?;
        let e = next(&mut b).await?;
        assert!(matches!(e, BackendEvent::SessionEnded), "{e:?}");
        // 1.5 s: more than one count interval, less than the 3 s without a pong.
        let more = tokio::time::timeout(Duration::from_millis(1500), b.next_event()).await;
        assert!(more.is_err(), "no count after SessionEnded: {more:?}");
        Ok(())
    }

    /// Pause, resume, seek and stop reach the device. Stop ends the session and closes the port.
    #[tokio::test]
    async fn pause_resume_seek_stop_reach_the_device() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = start(fake.addr()?, media(dir.path(), &["a.mp4"])?);
        let mut peer = playing(&fake, &mut s).await?;
        let c = s.commands.clone();
        for (cmd, kind, answer) in [
            (SessionCommand::Pause, "PAUSE", "PAUSED"),
            (SessionCommand::Resume, "PLAY", "PLAYING"),
            (SessionCommand::Seek(20.0), "SEEK", "PLAYING"),
        ] {
            c.send(cmd).await.map_err(err)?;
            let m = expect(&mut peer, kind).await?;
            peer.reply(&m, media_status(1, answer, None)).await?;
            if kind == "PAUSE" {
                until(&mut s, "Paused", |s| {
                    s.state == State::Paused { inhibit: true }
                })
                .await?;
            } else {
                until(&mut s, "Playing", |s| s.state == State::Playing).await?;
            }
        }
        c.send(SessionCommand::Stop).await.map_err(err)?;
        let m = expect(&mut peer, "STOP").await?;
        assert_eq!(
            (m.namespace.as_str(), m.payload["mediaSessionId"].as_i64()),
            (NS_MEDIA, Some(1))
        );
        peer.reply(&m, media_status(1, "IDLE", Some("CANCELLED")))
            .await?;
        // A Stop from sjurygg closes the app after the media.
        peer.expect_app_stop().await?;
        until(&mut s, "Stopped", |s| s.state == State::Stopped).await?;
        // The task ends: it drops the command receiver.
        tokio::time::timeout(WAIT, s.commands.closed())
            .await
            .map_err(err)?;
        Ok(())
    }

    /// IT-MED-010 on FCast Receiver Desktop: an HEVC 10-bit MKV plays as an HLS transcode, also after a seek. Start
    /// the receiver on Xvfb first, then run
    /// `SJURYGG_IT_FCAST_FP=<fp> cargo test -p sjuryggd --features it -- --ignored it_med_010_fcast`.
    #[tokio::test]
    #[ignore = "needs FCast Receiver Desktop on 127.0.0.1:46899"]
    async fn it_med_010_fcast_receiver_plays_a_transcode() -> io::Result<()> {
        use crate::transcode::it::{HEVC_10BIT, make};
        let dir = tempfile::tempdir()?;
        let mkv = dir.path().join("a.mkv");
        make(&mkv, "1280x720", 30, HEVC_10BIT)?;
        let target = Target {
            name: "receiver".into(),
            protocol: Protocol::Fcast,
            addr: (LOCAL, 46899).into(),
            txt: std::env::var("SJURYGG_IT_FCAST_FP")
                .map(|fp| HashMap::from([("fp".to_owned(), fp)]))
                .unwrap_or_default(),
        };
        let mut cfg = SessionConfig::new(DeviceModel::ChromecastGen3.capabilities());
        cfg.retry_delay = Duration::from_millis(100);
        let mut s = spawn(target, items(vec![mkv]), Http::new(0), cfg);
        let st = until(&mut s, "plays past 2 s", |s| {
            s.state == State::Playing && s.position > 2.0
        })
        .await?;
        assert!(st.transcode, "{st:?}");
        s.commands
            .send(SessionCommand::Seek(20.0))
            .await
            .map_err(err)?;
        let st = until(&mut s, "plays past 22 s", |s| {
            s.state == State::Playing && s.position > 22.0
        })
        .await?;
        assert!(st.position < 30.0, "{st:?}");
        s.commands.send(SessionCommand::Stop).await.map_err(err)?;
        until(&mut s, "Stopped", |s| s.state == State::Stopped).await?;
        Ok(())
    }

    /// A test image of `crates/sjuryggd/testdata` (made by `testdata/make.sh`), copied to
    /// `dir`:
    /// - `land.jpg`, `land.tiff`, `land.avif`: 300 × 200, red at the top to blue at the bottom, a white block at the
    ///   top left.
    /// - `rot6.jpg`: `land.jpg` with EXIF orientation 6 (turn 90° clockwise to show).
    /// - `portrait.heic`: 1500 × 1000 blue in 512 × 512 tiles, `irot` 90° clockwise; it shows 1000 × 1500 with the
    ///   white block at the top right.
    /// - `bomb.tiff`: 138 bytes, a TIFF header that says 16000 × 16000.
    /// - `grid.heic`: [`grid_heic`] with 4 tiles of `tile5008.hevc` (one 5008 × 5008 gray HEVC picture, 8 kB, from
    ///   ffmpeg and libx265).
    /// - `large.png`, `large.webp`: 2400 × 1600, the left half red. The right half is transparent with a hidden green.
    ///   Both have EXIF data with the text "exif-marker" and a GPS position.
    pub(crate) fn image_file(dir: &Path, name: &str) -> io::Result<PathBuf> {
        let bytes: Vec<u8> = match name {
            "land.jpg" => include_bytes!("../testdata/land.jpg").to_vec(),
            "land.tiff" => include_bytes!("../testdata/land.tiff").to_vec(),
            "land.avif" => include_bytes!("../testdata/land.avif").to_vec(),
            "rot6.jpg" => include_bytes!("../testdata/rot6.jpg").to_vec(),
            "portrait.heic" => include_bytes!("../testdata/portrait.heic").to_vec(),
            "bomb.tiff" => include_bytes!("../testdata/bomb.tiff").to_vec(),
            "grid.heic" => grid_heic(include_bytes!("../testdata/tile5008.hevc"), 4),
            "large.png" => include_bytes!("../testdata/large.png").to_vec(),
            "large.webp" => include_bytes!("../testdata/large.webp").to_vec(),
            _ => return Err(err(format!("no test image {name}"))),
        };
        let p = dir.canonicalize()?.join(name);
        std::fs::write(&p, bytes)?;
        Ok(p)
    }

    /// Fails for a JPEG with EXIF data, or one that is not 4:2:0 with the usual sampling factors of the planes: 2x2, 1x1,
    /// 1x1 (SOF0).
    fn check_jpeg(jpeg: &[u8]) -> io::Result<()> {
        let has = |t: &[u8]| jpeg.windows(t.len()).any(|w| w == t);
        if has(b"Exif\0\0") || has(b"exif-marker") {
            return Err(err("EXIF data"));
        }
        let sof = jpeg.windows(2).position(|w| w == [0xff, 0xc0]);
        let sof = sof.ok_or_else(|| err("no SOF0"))?;
        let factors = [11, 14, 17].map(|i| jpeg.get(sof + i).copied().unwrap_or(0));
        if factors == [0x22, 0x11, 0x11] {
            return Ok(());
        }
        Err(err(format!("sampling factors {factors:x?}")))
    }

    /// Width, height and 8-bit gray pixels of a JPEG, decoded by ffmpeg.
    fn gray(jpeg: &[u8]) -> io::Result<(usize, usize, Vec<u8>)> {
        use std::io::Write;
        let run = |args: &[&str]| -> io::Result<Vec<u8>> {
            let mut c = std::process::Command::new(args[0])
                .args(&args[1..])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()?;
            c.stdin
                .take()
                .ok_or_else(|| err("no stdin"))?
                .write_all(jpeg)?;
            Ok(c.wait_with_output()?.stdout)
        };
        let size = run(&[
            "ffprobe",
            "-v",
            "error",
            "-f",
            "jpeg_pipe",
            "-show_entries",
            "stream=width,height",
            "-of",
            "csv=p=0",
            "-",
        ])?;
        let size = String::from_utf8_lossy(&size);
        let (w, h) = size
            .trim()
            .split_once(',')
            .ok_or_else(|| err(format!("no size: {size}")))?;
        let (w, h) = (w.parse().map_err(err)?, h.parse().map_err(err)?);
        let px = run(&[
            "ffmpeg",
            "-v",
            "error",
            "-f",
            "jpeg_pipe",
            "-i",
            "-",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "gray",
            "-",
        ])?;
        Ok((w, h, px))
    }

    /// A HEIF tile grid of `k` tiles, each the Annex B HEVC picture `tile`. It declares 64 × 64 tiles in
    /// a 64·k × 64 canvas (`ispe`, `hvcC` with no parameter sets): the real size is only in the bitstream.
    fn grid_heic(tile: &[u8], k: u16) -> Vec<u8> {
        fn bx(t: &[u8], p: &[u8]) -> Vec<u8> {
            let len = u32::try_from(8 + p.len()).unwrap_or(u32::MAX);
            [&len.to_be_bytes()[..], t, p].concat()
        }
        fn full(t: &[u8], version: u8, flags: u8, p: &[u8]) -> Vec<u8> {
            bx(t, &[&[version, 0, 0, flags][..], p].concat())
        }
        let be16 = |n: u16| n.to_be_bytes().to_vec();
        let be32 = |n: usize| u32::try_from(n).unwrap_or(u32::MAX).to_be_bytes().to_vec();
        // Annex B start codes to 4-byte NAL lengths.
        let mut data = Vec::new();
        let mut starts: Vec<usize> = (0..tile.len().saturating_sub(2))
            .filter(|&i| tile[i..i + 3] == [0, 0, 1])
            .map(|i| i + 3)
            .collect();
        starts.push(tile.len() + 3);
        for w in starts.windows(2) {
            let mut nal = &tile[w[0]..w[1] - 3];
            while nal.last() == Some(&0) {
                nal = &nal[..nal.len() - 1];
            }
            if !nal.is_empty() {
                data.extend(be32(nal.len()));
                data.extend(nal);
            }
        }
        let grid = k + 1;
        let canvas = 64 * k;
        let grid_data = [
            &[0, 0, 0, u8::try_from(k - 1).unwrap_or(0)][..],
            &be16(canvas),
            &be16(64),
        ]
        .concat();
        let meta = |off: usize| {
            let hdlr = full(b"hdlr", 0, 0, &[&[0; 4][..], b"pict", &[0; 13]].concat());
            let pitm = full(b"pitm", 0, 0, &be16(grid));
            let infe = |id: u16, t: &[u8], flags: u8| {
                full(
                    b"infe",
                    2,
                    flags,
                    &[&be16(id)[..], &[0, 0], t, &[0]].concat(),
                )
            };
            let mut iinf = be16(k + 1);
            (1..=k).for_each(|i| iinf.extend(infe(i, b"hvc1", 1)));
            iinf.extend(infe(grid, b"grid", 0));
            let mut iloc = vec![0x44, 0x00];
            iloc.extend(be16(k + 1));
            for i in 1..=k {
                iloc.extend([be16(i), be16(0), be16(1), be32(off), be32(data.len())].concat());
            }
            iloc.extend(
                [
                    be16(grid),
                    be16(0),
                    be16(1),
                    be32(off + data.len()),
                    be32(grid_data.len()),
                ]
                .concat(),
            );
            let mut dimg = [be16(grid), be16(k)].concat();
            (1..=k).for_each(|i| dimg.extend(be16(i)));
            let hvcc = bx(
                b"hvcC",
                &[
                    1, 1, 0x60, 0, 0, 0, 0, 0, 0, 0, 0, 0, 90, 0xf0, 0, 0xfc, 0xfd, 0xf8, 0xf8, 0,
                    0, 0x0f, 0,
                ],
            );
            let ispe = |w: u16, h: u16| {
                full(
                    b"ispe",
                    0,
                    0,
                    &[vec![0, 0], be16(w), vec![0, 0], be16(h)].concat(),
                )
            };
            let ipco = bx(b"ipco", &[hvcc, ispe(64, 64), ispe(canvas, 64)].concat());
            let mut ipma = be32(usize::from(k) + 1);
            (1..=k).for_each(|i| ipma.extend([&be16(i)[..], &[2, 0x81, 2]].concat()));
            ipma.extend([&be16(grid)[..], &[1, 3]].concat());
            let iprp = bx(b"iprp", &[ipco, full(b"ipma", 0, 0, &ipma)].concat());
            let parts = [
                hdlr,
                pitm,
                full(b"iinf", 0, 0, &iinf),
                full(b"iloc", 0, 0, &iloc),
                full(b"iref", 0, 0, &bx(b"dimg", &dimg)),
                iprp,
            ];
            full(b"meta", 0, 0, &parts.concat())
        };
        let ftyp = bx(b"ftyp", b"heic\0\0\0\0mif1heic");
        let off = ftyp.len() + meta(0).len() + 8;
        [
            ftyp,
            meta(off),
            bx(b"mdat", &[&data[..], &grid_data].concat()),
        ]
        .concat()
    }

    /// REQ-MED-030 (IT-MED-030): JPEG goes as it is. HEIC, AVIF, TIFF and a JPEG with an EXIF orientation become an
    /// upright JPEG that fits the screen. A TIFF bomb is refused before the decode.
    #[tokio::test]
    async fn it_med_030_images() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let http = Http::new(0);
        let lease = http.open(LOCAL).await?;
        let cfg = SessionConfig::new(DeviceModel::ChromecastGen3.capabilities());
        let fetch = async |name: &str| -> io::Result<(&'static str, Vec<u8>)> {
            let path = image_file(dir.path(), name)?;
            let p = sources::prepare(&path, &lease, &cfg, 0.0, None)
                .await
                .map_err(err)?;
            assert!(p.image && p.hls.is_none(), "{name}");
            let (code, head, body) = get(LOCAL, &p.item.url, "").await?;
            assert_eq!(code, 200, "{name}");
            assert!(
                head.contains(&format!("content-type: {}", p.mime)),
                "{name}: {head}"
            );
            Ok((p.mime, body))
        };
        // In gray, white is near 255, red near 76 and blue near 30.
        let white = |px: &[u8], w: usize, x: usize, y: usize| px[y * w + x] > 200;

        let (mime, body) = fetch("land.jpg").await?;
        assert_eq!(mime, "image/jpeg");
        assert_eq!(body, include_bytes!("../testdata/land.jpg"), "as it is");

        for name in ["land.tiff", "land.avif"] {
            let (mime, body) = fetch(name).await?;
            assert_eq!(mime, "image/jpeg");
            check_jpeg(&body)?;
            let (w, h, px) = gray(&body)?;
            assert_eq!((w, h), (300, 200), "{name}");
            assert!(white(&px, w, 5, 5) && !white(&px, w, 295, 5), "{name}");
        }

        let (_, body) = fetch("rot6.jpg").await?;
        assert_ne!(body, include_bytes!("../testdata/rot6.jpg"), "converted");
        check_jpeg(&body)?;
        let (w, h, px) = gray(&body)?;
        assert_eq!((w, h), (200, 300));
        assert!(white(&px, w, 195, 5) && !white(&px, w, 5, 5), "upright");

        // The acceptance: a portrait HEIC shows upright. 1000 × 1500 fits 1920 × 1080 as 720 × 1080.
        let (_, body) = fetch("portrait.heic").await?;
        check_jpeg(&body)?;
        let (w, h, px) = gray(&body)?;
        assert_eq!((w, h), (720, 1080));
        assert!(white(&px, w, 700, 20) && !white(&px, w, 20, 20), "upright");

        // 4 tiles of 25.08 MP that declare 64 × 64. Each decoder may take only MAX_PIXELS / 4.
        let path = image_file(dir.path(), "grid.heic")?;
        let r = sources::prepare(&path, &lease, &cfg, 0.0, None).await;
        assert!(r.is_err(), "a grid over 100 MP in all");
        // A sparse 2 GiB file is refused before the probe.
        let big = dir.path().canonicalize()?.join("big.jpg");
        std::fs::write(&big, include_bytes!("../testdata/land.jpg"))?;
        std::fs::File::options()
            .write(true)
            .open(&big)?
            .set_len(2 << 30)?;
        let e = sources::prepare(&big, &lease, &cfg, 0.0, None)
            .await
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(e.contains("larger than 1 GiB"), "{e}");

        let path = image_file(dir.path(), "bomb.tiff")?;
        let e = sources::prepare(&path, &lease, &cfg, 0.0, None)
            .await
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(e.contains("larger than 100 megapixels"), "{e}");
        Ok(())
    }

    /// REQ-MED-030: a JPEG, PNG or WebP that is larger than the screen box becomes a smaller JPEG, and a transparent area
    /// is black in it. The JPEG is 4:2:0, because not each receiver shows the 4:4:4 of ffmpeg, and it has no EXIF data. A
    /// large GIF goes as it is. One dimension over the box is enough.
    #[tokio::test]
    async fn it_med_030_large_images_fit_the_screen() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let http = Http::new(0);
        let lease = http.open(LOCAL).await?;
        let cfg = SessionConfig::new(DeviceModel::ChromecastGen3.capabilities());
        let make = |name: &str, source: &str| -> io::Result<PathBuf> {
            let p = root.join(name);
            let st = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-f", "lavfi", "-i", source, "-frames:v", "1"])
                .arg(&p)
                .status()?;
            assert!(st.success(), "ffmpeg makes {name}");
            Ok(p)
        };
        let fetch = async |path: &Path| -> io::Result<(&'static str, Vec<u8>)> {
            let p = sources::prepare(path, &lease, &cfg, 0.0, None)
                .await
                .map_err(err)?;
            Ok((p.mime, get(LOCAL, &p.item.url, "").await?.2))
        };
        for (name, size, want) in [
            ("land.jpg", "6000x4000", (1620, 1080)),
            ("portrait.jpg", "1000x1600", (675, 1080)),
            ("photo.png", "2400x1200", (1920, 960)),
        ] {
            let path = make(name, &format!("testsrc2=s={size}"))?;
            let (mime, body) = fetch(&path).await?;
            assert_eq!(mime, "image/jpeg", "{name}");
            check_jpeg(&body)?;
            let (w, h, _) = gray(&body)?;
            assert_eq!((w, h), want, "{name}");
        }
        for name in ["large.png", "large.webp"] {
            let path = image_file(&root, name)?;
            let marker = b"exif-marker";
            let source = std::fs::read(&path)?;
            assert!(source.windows(marker.len()).any(|w| w == marker), "{name}");
            let (mime, body) = fetch(&path).await?;
            assert_eq!(mime, "image/jpeg", "{name}");
            check_jpeg(&body)?;
            let (w, h, px) = gray(&body)?;
            assert_eq!((w, h), (1620, 1080), "{name}");
            // In gray, red is near 76 and the hidden green near 150.
            let (red, clear) = (px[540 * w + 400], px[540 * w + 1200]);
            assert!((60..95).contains(&red), "{name}: red {red}");
            assert!(clear < 8, "{name}: the transparent area is {clear}");
        }
        for (name, size) in [("large.gif", "2400x1600"), ("fits.png", "1920x1080")] {
            let path = make(name, &format!("testsrc2=s={size}"))?;
            let (_, body) = fetch(&path).await?;
            assert!(body == std::fs::read(&path)?, "{name} as it is");
        }
        Ok(())
    }

    /// REQ-CST-022: the image time starts when the device has read the picture, not at the answer to the LOAD. The
    /// device here reads the picture 1.5 s after its answer.
    #[tokio::test]
    async fn it_cst_022_time_starts_when_the_device_has_the_picture() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut files = vec![image_file(dir.path(), "land.jpg")?];
        files.extend(media(dir.path(), &["a.mp4"])?);
        let _s = start_with(fake.addr()?, files, Http::new(0), |c| {
            c.image_advance = ImageAdvance::AfterSeconds(2);
        });
        let mut peer = accept(&fake).await?;
        let (m, _, url, _) = load(&mut peer).await?;
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        sleep(Duration::from_millis(1500)).await;
        let read = Instant::now();
        assert_eq!(get(LOCAL, &url, "").await?.0, 200);
        let (_, title, _, _) = load(&mut peer).await?;
        let after = read.elapsed();
        assert_eq!(title, "a.mp4");
        assert!(after >= Duration::from_secs(2), "{after:?}");
        Ok(())
    }

    /// REQ-CST-022: while an image shows, the session converts the next one. The LOAD after Next needs no ffmpeg: the
    /// test breaks ffmpeg before it. A picture that a replaced queue does not hold is dropped.
    #[tokio::test]
    async fn it_cst_022_next_image_is_ready_before_its_turn() -> io::Result<()> {
        use crate::transcode::it::script;
        let dir = tempfile::tempdir()?;
        let wrapper = dir.path().join("held-ffmpeg");
        let write = |then: &str| script(&wrapper, &format!("#!/bin/sh\n{then}\n"));
        // ffmpeg waits for a last line `#go` in the script, so the test sees that it runs. The sandbox shows the script
        // no other file of the test.
        write("until tail -n 1 \"$0\" | grep -q '^#go'; do sleep 0.02; done\nffmpeg \"$@\"; exit")?;
        // It runs when the shell has it. The sandbox has the path in its command line too, but before the exec: a write
        // then fails with ETXTBSY, or the exec does.
        let runs = async |want: bool| {
            let name = wrapper.as_os_str().as_encoded_bytes();
            let shell = [b"/bin/sh\0", name].concat();
            let wait = async {
                loop {
                    let found = std::fs::read_dir("/proc")?.flatten().any(|e| {
                        std::fs::read(e.path().join("cmdline")).is_ok_and(|c| match want {
                            true => c.starts_with(&shell),
                            false => c.windows(name.len()).any(|w| w == name),
                        })
                    });
                    if found == want {
                        return Ok(());
                    }
                    sleep(Duration::from_millis(20)).await;
                }
            };
            tokio::time::timeout(WAIT, wait)
                .await
                .map_err(|_| err(format!("ffmpeg runs: not {want}")))?
        };
        let fake = FakeCast::start().await?;
        let files = vec![
            image_file(dir.path(), "land.jpg")?,
            image_file(dir.path(), "rot6.jpg")?,
            image_file(dir.path(), "land.tiff")?,
        ];
        let s = start_with(fake.addr()?, files, Http::new(0), |c| {
            c.image_advance = ImageAdvance::Manual;
            c.tools.ffmpeg = wrapper.clone();
        });
        let mut peer = accept(&fake).await?;
        let (m, _, _, _) = load(&mut peer).await?;
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        runs(true).await?;
        let mut script = std::fs::File::options().append(true).open(&wrapper)?;
        std::io::Write::write_all(&mut script, b"#go\n")?;
        drop(script);
        runs(false).await?;
        write("exit 1")?;
        s.commands.send(SessionCommand::Next).await.map_err(err)?;
        let (m, title, url, _) = load(&mut peer).await?;
        assert_eq!(title, "rot6.jpg");
        let (w, h, _) = gray(&get(LOCAL, &url, "").await?.2)?;
        assert_eq!((w, h), (200, 300));
        // The work on land.tiff waits, and the replaced queue ends it.
        write("while :; do sleep 0.02; done")?;
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        runs(true).await?;
        write("ffmpeg \"$@\"")?;
        let files = items(vec![image_file(dir.path(), "land.avif")?]);
        s.commands
            .send(SessionCommand::Cast {
                files,
                mode: CastMode::Replace,
                ack: None,
            })
            .await
            .map_err(err)?;
        let (_, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "land.avif");
        runs(false).await
    }

    /// REQ-CST-022: the work for an item that is no longer the next one ends, and the new next item gets it.
    #[tokio::test]
    async fn it_cst_022_changed_next_image_is_prepared() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let files = |names: &[&str]| -> io::Result<Vec<QueueItem>> {
            let f: io::Result<_> = names.iter().map(|n| image_file(dir.path(), n)).collect();
            Ok(items(f?))
        };
        let target = Target {
            name: "fake".into(),
            protocol: Protocol::Cast,
            addr: (LOCAL, 9).into(),
            txt: HashMap::new(),
        };
        let cfg = SessionConfig::new(DeviceModel::ChromecastGen3.capabilities());
        let first = files(&["land.jpg", "rot6.jpg"])?;
        let (mut a, _s) = actor::<CastBackend>(target, first, Http::new(0), cfg);
        (a.image, a.state) = (true, State::Playing);
        let ahead = |a: &Actor<CastBackend>| {
            let p = a.ahead.as_ref().and_then(|(p, _)| p.file_name());
            p.map(|n| n.to_string_lossy().into_owned())
        };
        a.prepare_next();
        assert_eq!(ahead(&a).as_deref(), Some("rot6.jpg"));
        a.queue.replace(files(&["land.jpg", "land.tiff"])?);
        a.prepare_next();
        assert_eq!(ahead(&a).as_deref(), Some("land.tiff"));
        let (_, task) = a.ahead.as_mut().ok_or_else(|| err("no work"))?;
        let ready = task.join_next().await.and_then(Result::ok).flatten();
        assert!(ready.is_some(), "the new picture is ready");
        a.queue.replace(files(&["land.jpg"])?);
        a.prepare_next();
        assert_eq!(ahead(&a), None);
        Ok(())
    }

    /// A picture that the FCast receiver cannot show is in the log with the reason, and the next picture loads. The
    /// log has no file name.
    #[tokio::test]
    async fn it_cst_022_failed_picture_is_logged() -> io::Result<()> {
        let logs = logs();
        let dir = tempfile::tempdir()?;
        let files = vec![
            image_file(dir.path(), "land.jpg")?,
            image_file(dir.path(), "rot6.jpg")?,
        ];
        let (mut s, mut peer) = fcast_files(files, |c| {
            c.image_advance = ImageAdvance::Manual;
        })
        .await?;
        peer.play().await?;
        until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        let error = serde_json::json!({ "message": "Broken picture 4711 in /home/u/x" });
        peer.send(9, error).await?;
        peer.play().await?;
        let l = logs.0.lock().map(|l| l.join("\n")).unwrap_or_default();
        let line = l.lines().find(|t| t.contains("Broken picture 4711"));
        let line = line.ok_or_else(|| err("not in the log"))?;
        assert!(line.contains("could not show the picture"), "{line}");
        assert!(
            !line.contains("land.jpg") && !line.contains("/home"),
            "{line}"
        );
        Ok(())
    }

    /// REQ-CST-022 (IT-CST-022): with N = 8, the next item starts 8 s ± 1 s after the image shows. An IDLE FINISHED
    /// from the device does not end the image.
    #[tokio::test]
    async fn it_cst_022_image_shows_for_n_seconds() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut files = vec![image_file(dir.path(), "land.jpg")?];
        files.extend(media(dir.path(), &["a.mp4"])?);
        let mut s = start_with(fake.addr()?, files, Http::new(0), |c| {
            c.image_advance = ImageAdvance::AfterSeconds(8);
        });
        let mut peer = accept(&fake).await?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "land.jpg");
        assert_eq!(m.payload["media"]["contentType"], "image/jpeg");
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        until(&mut s, "the image shows", |s| {
            s.state == State::Playing && s.current == Some(0)
        })
        .await?;
        let shown = Instant::now();
        push(&mut peer, 1, "IDLE", Some("FINISHED")).await?;
        let (_, title, _, _) = load(&mut peer).await?;
        let after = shown.elapsed();
        assert_eq!(title, "a.mp4");
        // The LOAD comes after the probe of the next item, so the upper bound has 0.5 s more than the acceptance.
        assert!(
            after >= Duration::from_secs(7) && after <= Duration::from_millis(9500),
            "{after:?}"
        );
        Ok(())
    }

    /// REQ-SET-003 "Manually": the image stays until Next. A seek on an image does nothing.
    #[tokio::test]
    async fn it_cst_022_manual_image_waits_for_next() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let files = vec![
            image_file(dir.path(), "land.jpg")?,
            image_file(dir.path(), "rot6.jpg")?,
            image_file(dir.path(), "land.tiff")?,
        ];
        let mut s = start_with(fake.addr()?, files, Http::new(0), |c| {
            c.image_advance = ImageAdvance::Manual;
        });
        let mut peer = accept(&fake).await?;
        let (m, _, _, _) = load(&mut peer).await?;
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        until(&mut s, "image 1 shows", |s| s.state == State::Playing).await?;
        s.commands
            .send(SessionCommand::Seek(5.0))
            .await
            .map_err(err)?;
        // Any message in 2 s fails: no LOAD without Next, and no SEEK.
        let early = tokio::time::timeout(Duration::from_secs(2), peer.recv()).await;
        assert!(early.is_err(), "nothing without Next: {early:?}");
        assert_eq!(s.state.borrow().position, 0.0);
        s.commands.send(SessionCommand::Next).await.map_err(err)?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "rot6.jpg");
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;
        until(&mut s, "image 2 shows", |s| {
            s.state == State::Playing && s.current == Some(1)
        })
        .await?;
        Ok(())
    }

    /// After the time of the last image, the device stops (STOP) and the session ends. A device that never reads the
    /// picture does not hold the queue, and the log says it.
    #[tokio::test]
    async fn it_cst_022_last_image_stops_the_device() -> io::Result<()> {
        let logs = logs();
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let files = vec![image_file(dir.path(), "land.jpg")?];
        let mut s = start_with(fake.addr()?, files, Http::new(0), |c| {
            c.image_advance = ImageAdvance::AfterSeconds(1);
        });
        let mut peer = accept(&fake).await?;
        let (m, _, _, _) = load(&mut peer).await?;
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        let stop = expect(&mut peer, "STOP").await?;
        peer.reply(&stop, media_status(1, "IDLE", Some("CANCELLED")))
            .await?;
        // A Stop from sjurygg closes the app after the media.
        peer.expect_app_stop().await?;
        let st = until(&mut s, "Stopped", |s| s.state.is_terminal()).await?;
        assert_eq!((st.state, st.error), (State::Stopped, None));
        let l = logs.own();
        assert!(l.contains("the device did not read the picture"), "{l}");
        Ok(())
    }

    /// A slideshow of `names` with 8 s for each picture, then a.mp4. The video is small, so that the test is fast.
    fn show(addr: SocketAddr, dir: &Path, names: &[&str]) -> io::Result<Session> {
        let mut files = names
            .iter()
            .map(|n| image_file(dir, n))
            .collect::<io::Result<Vec<_>>>()?;
        files.extend(media(dir, &["a.mp4"])?);
        Ok(start_with(addr, files, Http::new(0), |c| {
            c.limit.max_height = Some(180);
            c.tools = Tools::new(Gpu::CpuOnly);
        }))
    }

    async fn at(peer: &mut Peer, id: i64, position: f64) -> io::Result<()> {
        let v = media_status_at(id, "PLAYING", position, 1.0);
        peer.send(NS_MEDIA, TRANSPORT_ID, "*", v).await
    }

    async fn item(s: &mut Session, i: usize) -> io::Result<SessionState> {
        let what = format!("item {i}");
        until(s, &what, |s| {
            s.state == State::Playing && s.current == Some(i)
        })
        .await
    }

    /// REQ-CST-023 (IT-CST-023): with N = 8 and 3 images, the device gets one LOAD of one stream of 24 s. The item
    /// follows the position, also when the device sends no status. The item after the stream loads at its end.
    #[tokio::test]
    async fn it_cst_023_one_load() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let names = ["land.jpg", "large.png", "rot6.jpg"];
        let mut s = show(fake.addr()?, dir.path(), &names)?;
        let mut peer = accept(&fake).await?;
        let (m, title, url, start) = load(&mut peer).await?;
        let kind = &m.payload["media"]["contentType"];
        assert_eq!(kind, "application/vnd.apple.mpegurl");
        assert_eq!((title.as_str(), start), ("", 0.0));
        let (code, _, list) = get(LOCAL, &url, "").await?;
        let list = String::from_utf8_lossy(&list).into_owned();
        assert_eq!(code, 200);
        assert!(list.contains("\ns5.ts\n#EXT-X-ENDLIST"), "{list}");
        for k in [0, 5] {
            let seg = url.replace("index.m3u8", &format!("s{k}.ts"));
            assert_eq!(get(LOCAL, &seg, "").await?.0, 200, "s{k}.ts");
        }
        peer.reply(&m, media_status_at(1, "PLAYING", 0.0, 1.0))
            .await?;
        item(&mut s, 0).await?;
        at(&mut peer, 1, 6.9).await?;
        assert_eq!(s.state.borrow().current, Some(0));
        // No status at 8 s: the session counts.
        let st = item(&mut s, 1).await?;
        assert_eq!((st.position, st.duration, st.transcode), (0.0, None, false));
        at(&mut peer, 1, 16.0).await?;
        item(&mut s, 2).await?;
        push(&mut peer, 1, "IDLE", Some("FINISHED")).await?;
        let (_, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "a.mp4");
        assert_eq!(s.state.borrow().error, None);
        Ok(())
    }

    /// REQ-CST-023: Next and Previous seek in the stream, also in a pause. A late status of the old position does not
    /// change the item. At an end of the stream, the adjacent item loads.
    #[tokio::test]
    async fn it_cst_023_next_and_previous() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let mut s = show(fake.addr()?, dir.path(), &["land.jpg", "rot6.jpg"])?;
        let mut peer = accept(&fake).await?;
        let (m, _, _, _) = load(&mut peer).await?;
        at(&mut peer, 1, 1.0).await?;
        peer.reply(&m, media_status_at(1, "PLAYING", 1.0, 1.0))
            .await?;
        item(&mut s, 0).await?;
        let c = s.commands.clone();
        // A seek of the user does nothing.
        c.send(SessionCommand::Seek(9.0)).await.map_err(err)?;
        c.send(SessionCommand::Next).await.map_err(err)?;
        let m = expect(&mut peer, "SEEK").await?;
        assert_eq!(m.payload["currentTime"], 8.0);
        peer.reply(&m, media_status_at(1, "BUFFERING", 1.5, 1.0))
            .await?;
        let st = until(&mut s, "Buffering", |s| s.state == State::Buffering).await?;
        assert_eq!(st.current, Some(1), "after a late status");
        // The device gives a little less than the position of the seek.
        at(&mut peer, 1, 7.99).await?;
        let st = until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        assert_eq!(st.current, Some(1), "after the seek");
        at(&mut peer, 1, 8.0).await?;
        item(&mut s, 1).await?;
        c.send(SessionCommand::Pause).await.map_err(err)?;
        let m = expect(&mut peer, "PAUSE").await?;
        peer.reply(&m, media_status_at(1, "PAUSED", 9.0, 1.0))
            .await?;
        until(&mut s, "Paused", |s| {
            matches!(s.state, State::Paused { .. })
        })
        .await?;
        c.send(SessionCommand::Previous).await.map_err(err)?;
        let m = expect(&mut peer, "SEEK").await?;
        assert_eq!(m.payload["currentTime"], 0.0);
        peer.reply(&m, media_status_at(1, "PLAYING", 0.0, 1.0))
            .await?;
        item(&mut s, 0).await?;
        c.send(SessionCommand::Next).await.map_err(err)?;
        let m = expect(&mut peer, "SEEK").await?;
        peer.reply(&m, media_status_at(1, "PLAYING", 8.0, 1.0))
            .await?;
        item(&mut s, 1).await?;
        c.send(SessionCommand::Next).await.map_err(err)?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "a.mp4");
        peer.reply(&m, media_status_at(2, "PLAYING", 0.0, 1.0))
            .await?;
        item(&mut s, 2).await?;
        // One picture before the video is no slideshow.
        c.send(SessionCommand::Previous).await.map_err(err)?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "rot6.jpg");
        assert_eq!(m.payload["media"]["contentType"], "image/jpeg");
        Ok(())
    }

    /// REQ-CST-023: a damaged picture and a deleted one are in the stream. Each one is an item error, and the stream goes
    /// on.
    #[tokio::test]
    async fn it_cst_023_failed_picture_shows_the_error() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let bad = dir.path().canonicalize()?.join("bad.jpg");
        std::fs::write(&bad, b"\xff\xd8\xff\xe0 not a picture")?;
        let files = vec![
            image_file(dir.path(), "land.jpg")?,
            bad,
            image_file(dir.path(), "rot6.jpg")?,
            dir.path().canonicalize()?.join("gone.png"),
        ];
        let mut s = start_with(fake.addr()?, files, Http::new(0), |c| {
            c.limit.max_height = Some(180);
            c.tools = Tools::new(Gpu::CpuOnly);
        });
        let mut peer = accept(&fake).await?;
        let (m, _, url, _) = load(&mut peer).await?;
        let list = get(LOCAL, &url, "").await?.2;
        assert!(String::from_utf8_lossy(&list).contains("\ns7.ts\n#EXT-X-ENDLIST"));
        peer.reply(&m, media_status_at(1, "PLAYING", 0.0, 1.0))
            .await?;
        for i in [1, 3] {
            let e = next_error(&mut s).await?;
            assert_eq!((e.kind, e.item), (SessionError::ItemFailed, Some(i)));
            assert!(!e.reason.is_empty());
        }
        item(&mut s, 0).await?;
        // Buffering at the failed picture: the one before it stays the current item.
        let held = media_status_at(1, "BUFFERING", 9.0, 1.0);
        peer.send(NS_MEDIA, TRANSPORT_ID, "*", held).await?;
        let st = until(&mut s, "Buffering", |s| s.state == State::Buffering).await?;
        assert_eq!(st.current, Some(0));
        at(&mut peer, 1, 9.0).await?;
        item(&mut s, 0).await?;
        // Next and Previous skip it.
        for (c, position, i) in [
            (SessionCommand::Next, 16.0, 2),
            (SessionCommand::Previous, 0.0, 0),
        ] {
            s.commands.send(c).await.map_err(err)?;
            let m = expect(&mut peer, "SEEK").await?;
            assert_eq!(m.payload["currentTime"], position);
            peer.reply(&m, media_status_at(1, "PLAYING", position, 1.0))
                .await?;
            item(&mut s, i).await?;
        }
        // The last picture failed too.
        let held = media_status_at(1, "BUFFERING", 25.0, 1.0);
        peer.send(NS_MEDIA, TRANSPORT_ID, "*", held).await?;
        let st = until(&mut s, "Buffering", |s| s.state == State::Buffering).await?;
        assert_eq!(st.current, Some(2));
        // After the last readable picture, Next does nothing without an item after the stream.
        s.commands.send(SessionCommand::Next).await.map_err(err)?;
        let more = SessionCommand::Cast {
            files: items(media(dir.path(), &["a.mp4"])?),
            mode: CastMode::Append,
            ack: None,
        };
        s.commands.send(more).await.map_err(err)?;
        let st = until(&mut s, "5 items", |s| s.queue.len() == 5).await?;
        assert_eq!(st.current, Some(2));
        // With one, Next goes to it, not to the failed picture.
        s.commands.send(SessionCommand::Next).await.map_err(err)?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "a.mp4");
        peer.reply(&m, media_status_at(2, "PLAYING", 0.0, 1.0))
            .await?;
        item(&mut s, 4).await?;
        let more = s.errors.try_recv();
        assert!(more.is_err(), "a third error: {more:?}");
        Ok(())
    }

    /// REQ-CST-023: the error of a picture comes after its place. The current item goes back to the picture on the screen.
    #[tokio::test]
    async fn it_cst_023_late_error_corrects_the_item() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let files = media(dir.path(), &["a.mp4", "b.mp4", "c.mp4"])?;
        let target = Target {
            name: "fake".into(),
            protocol: Protocol::Cast,
            addr: (LOCAL, 9).into(),
            txt: HashMap::new(),
        };
        let cfg = SessionConfig::new(DeviceModel::ChromecastGen3.capabilities());
        let (mut a, s) = actor::<CastBackend>(target, items(files), Http::new(0), cfg);
        a.show = Some(Slides {
            first: 0,
            count: 3,
            period: 8,
            failed: None,
            bad: BTreeSet::new(),
            target: None,
        });
        a.position = 9.0;
        a.queue.set_current(1);
        a.on_failed_picture(2, "later".into());
        assert_eq!(s.state.borrow().current, Some(1));
        a.on_failed_picture(1, "late".into());
        assert_eq!(s.state.borrow().current, Some(0));
        // The end of the stream: the next item is the one after the last picture.
        a.state = State::Playing;
        a.on_backend(Some(BackendEvent::Ended(IdleReason::Finished)));
        assert_eq!(a.queue.current_index(), Some(2));
        Ok(())
    }

    /// REQ-CST-023: a slideshow that fails before it shows. Its pictures go one by one: when ffmpeg cannot make the stream,
    /// and when the device refuses it.
    #[tokio::test]
    async fn it_cst_023_failed_stream_is_not_tried_again() -> io::Result<()> {
        for refused in [false, true] {
            let dir = tempfile::tempdir()?;
            let fake = FakeCast::start().await?;
            let names = ["land.jpg", "rot6.jpg", "land.jpg"];
            let files = names.map(|n| image_file(dir.path(), n));
            let files = files.into_iter().collect::<io::Result<Vec<_>>>()?;
            let mut s = start_with(fake.addr()?, files, Http::new(0), |c| {
                c.image_advance = ImageAdvance::AfterSeconds(1);
                c.limit.max_height = Some(180);
                c.tools = Tools::new(Gpu::CpuOnly);
                if !refused {
                    c.tools.ffmpeg =
                        Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/no-show.sh");
                }
            });
            let mut peer = accept(&fake).await?;
            let mut first = 0;
            if refused {
                let (m, _, url, _) = load(&mut peer).await?;
                assert_eq!(get(LOCAL, &url, "").await?.0, 200);
                let kind = &m.payload["media"]["contentType"];
                assert_eq!(kind, "application/vnd.apple.mpegurl");
                let no =
                    serde_json::json!({"type": "LOAD_FAILED", "reason": "MEDIA_SRC_NOT_SUPPORTED"});
                peer.reply(&m, no).await?;
                let e = next_error(&mut s).await?;
                assert_eq!((e.kind, e.item), (SessionError::ItemFailed, Some(0)));
                first = 1;
            }
            for (i, name) in names.iter().enumerate().skip(first) {
                let (m, title, url, _) = load(&mut peer).await?;
                assert_eq!(title, *name, "refused {refused}");
                assert_eq!(m.payload["media"]["contentType"], "image/jpeg");
                assert_eq!(get(LOCAL, &url, "").await?.0, 200);
                let id = i64::try_from(i + 2).map_err(err)?;
                peer.reply(&m, media_status(id, "PLAYING", None)).await?;
            }
        }
        Ok(())
    }

    /// REQ-CST-006, REQ-CST-023: after a lost connection, the same stream loads again at its position.
    #[tokio::test]
    async fn it_cst_023_reconnect() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fake = FakeCast::start().await?;
        let names = ["land.jpg", "large.png", "rot6.jpg"];
        let mut s = show(fake.addr()?, dir.path(), &names)?;
        let mut peer = accept(&fake).await?;
        let (m, _, _, _) = load(&mut peer).await?;
        peer.reply(&m, media_status_at(1, "PLAYING", 17.0, 1.0))
            .await?;
        item(&mut s, 2).await?;
        drop(peer);
        let mut peer = accept(&fake).await?;
        let (m, _, url, start) = load(&mut peer).await?;
        assert!((17.0..24.0).contains(&start), "{start}");
        let list = get(LOCAL, &url, "").await?.2;
        assert!(String::from_utf8_lossy(&list).contains("\ns5.ts\n#EXT-X-ENDLIST"));
        peer.reply(&m, media_status_at(2, "PLAYING", start, 1.0))
            .await?;
        item(&mut s, 2).await?;
        Ok(())
    }

    /// REQ-MED-014, REQ-CST-023: without ffmpeg, a picture that the device can show goes alone, as it is. The same for
    /// an image time of 0 s, which a settings file can have.
    #[tokio::test]
    async fn it_cst_023_no_stream_without_ffmpeg() -> io::Result<()> {
        for (ffmpeg, period) in [("/nonexistent/ffmpeg", 8), ("ffmpeg", 0)] {
            let dir = tempfile::tempdir()?;
            let fake = FakeCast::start().await?;
            let files = vec![
                image_file(dir.path(), "land.jpg")?,
                image_file(dir.path(), "rot6.jpg")?,
            ];
            let _s = start_with(fake.addr()?, files, Http::new(0), |c| {
                c.image_advance = ImageAdvance::AfterSeconds(period);
                c.tools = Tools::new(Gpu::CpuOnly);
                c.tools.ffmpeg = ffmpeg.into();
            });
            let mut peer = accept(&fake).await?;
            let (m, title, _, _) = load(&mut peer).await?;
            assert_eq!(title, "land.jpg");
            assert_eq!(m.payload["media"]["contentType"], "image/jpeg");
        }
        Ok(())
    }

    /// A video frame over 100 MP is refused at the probe. The Matroska is a 300 × 300 MJPEG from ffmpeg,
    /// with the sizes in the track header and in the JPEG SOF0 set to 16000 × 16000.
    #[tokio::test]
    async fn it_med_001_video_over_100_megapixels() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let out = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-nostdin",
                "-f",
                "lavfi",
                "-i",
                "color=gray:s=300x300:d=1:r=1",
            ])
            .args(["-frames:v", "1", "-c:v", "mjpeg", "-f", "matroska", "-"])
            .output()?;
        let mut mkv = out.stdout;
        let mut patched = 0;
        for i in 0..mkv.len().saturating_sub(8) {
            // PixelWidth (0xB0) and PixelHeight (0xBA) with 2 bytes, and the size fields of SOF0.
            if matches!(mkv[i..i + 4], [0xb0 | 0xba, 0x82, 0x01, 0x2c]) {
                mkv[i + 2..i + 4].copy_from_slice(&16000u16.to_be_bytes());
                patched += 1;
            }
            if mkv[i..i + 2] == [0xff, 0xc0] && mkv[i + 5..i + 9] == [0x01, 0x2c, 0x01, 0x2c] {
                mkv[i + 5..i + 9].copy_from_slice(&[0x3e, 0x80, 0x3e, 0x80]);
                patched += 1;
            }
        }
        assert_eq!(patched, 3, "the ffmpeg output changed");
        let path = dir.path().canonicalize()?.join("big.mkv");
        std::fs::write(&path, mkv)?;
        let lease = Http::new(0).open(LOCAL).await?;
        let cfg = SessionConfig::new(DeviceModel::ChromecastGen3.capabilities());
        let e = sources::prepare(&path, &lease, &cfg, 0.0, None)
            .await
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(e.contains("larger than 100 megapixels"), "{e}");
        Ok(())
    }

    /// IT-MED-021 on FCast Receiver Desktop (v4): the selected side-car goes to the receiver as a WebVTT URL with
    /// `add_subtitle_source`, after a new load at the position. Start the receiver first (for example on Xvfb), then
    /// run `SJURYGG_IT_FCAST_FP=<fp> cargo test -p sjuryggd --features it -- --ignored it_med_021_fcast`.
    #[tokio::test]
    #[ignore = "needs FCast Receiver Desktop on 127.0.0.1:46899"]
    async fn it_med_021_fcast_receiver_text_track() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let files = media_len(dir.path(), &["a.mp4"], 6)?;
        std::fs::write(
            dir.path().join("a.srt"),
            "1\n00:00:00,000 --> 00:00:06,000\nHello\n",
        )?;
        let target = Target {
            name: "receiver".into(),
            protocol: Protocol::Fcast,
            addr: (LOCAL, 46899).into(),
            txt: std::env::var("SJURYGG_IT_FCAST_FP")
                .map(|fp| HashMap::from([("fp".to_owned(), fp)]))
                .unwrap_or_default(),
        };
        let mut cfg = SessionConfig::new(DeviceModel::ChromecastGen3.capabilities());
        cfg.retry_delay = Duration::from_millis(100);
        let mut s = spawn(target, items(files), Http::new(0), cfg);
        let st = until(&mut s, "a.mp4 plays", |s| {
            s.state == State::Playing && !s.text_tracks.is_empty()
        })
        .await?;
        assert_eq!(st.text_tracks, [(1, "a.srt".to_owned())]);
        s.commands
            .send(SessionCommand::SetTextTrack(Some(1)))
            .await
            .map_err(err)?;
        until(&mut s, "the new load", |s| s.state == State::Loading).await?;
        let st = until(&mut s, "a.mp4 plays again", |s| s.state == State::Playing).await?;
        assert_eq!(st.error, None);
        tokio::time::sleep(Duration::from_secs(2)).await;
        s.commands.send(SessionCommand::Stop).await.map_err(err)?;
        until(&mut s, "Stopped", |s| s.state.is_terminal()).await?;
        Ok(())
    }

    /// IT-CST-023 on FCast Receiver Desktop: a slideshow of a JPEG and a HEIC with 3 s for each, then the clip plays. Start the receiver first (for example on Xvfb), then run
    /// `SJURYGG_IT_FCAST_FP=<fp> cargo test -p sjuryggd --features it -- --ignored it_cst_023_fcast`.
    #[tokio::test]
    #[ignore = "needs FCast Receiver Desktop on 127.0.0.1:46899"]
    async fn it_cst_023_fcast_receiver_shows_images() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let target = Target {
            name: "receiver".into(),
            protocol: Protocol::Fcast,
            addr: (LOCAL, 46899).into(),
            txt: std::env::var("SJURYGG_IT_FCAST_FP")
                .map(|fp| HashMap::from([("fp".to_owned(), fp)]))
                .unwrap_or_default(),
        };
        let mut cfg = SessionConfig::new(DeviceModel::ChromecastGen3.capabilities());
        cfg.retry_delay = Duration::from_millis(100);
        cfg.image_advance = ImageAdvance::AfterSeconds(3);
        let mut files = vec![
            image_file(dir.path(), "land.jpg")?,
            image_file(dir.path(), "portrait.heic")?,
        ];
        files.extend(media_len(dir.path(), &["a.mp4"], 2)?);
        let mut s = spawn(target, items(files), Http::new(0), cfg);
        let shown = until(&mut s, "image 1 shows", |s| {
            s.state == State::Playing && s.current == Some(0)
        })
        .await
        .map(|_| Instant::now())?;
        until(&mut s, "image 2 shows", |s| s.current == Some(1)).await?;
        let after = shown.elapsed();
        assert!(
            after >= Duration::from_secs(2) && after <= Duration::from_secs(4),
            "{after:?}"
        );
        until(&mut s, "the clip plays", |s| {
            s.state == State::Playing && s.current == Some(2)
        })
        .await?;
        let st = until(&mut s, "Stopped", |s| s.state.is_terminal()).await?;
        assert_eq!((st.state, st.error), (State::Stopped, None));
        Ok(())
    }

    /// IT-CST-010 (FCast v2/v3, no `fp`): a queue of two clips plays through on FCast Receiver Desktop. Start the
    /// receiver first (for example on Xvfb), then run
    /// `SJURYGG_IT_FCAST_FP=<fp> cargo test -p sjuryggd --features it -- --ignored it_cst_010`.
    #[tokio::test]
    #[ignore = "needs FCast Receiver Desktop on 127.0.0.1:46899"]
    async fn it_cst_010_fcast_receiver_plays_queue() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let target = Target {
            name: "receiver".into(),
            protocol: Protocol::Fcast,
            addr: (LOCAL, 46899).into(),
            // The v4 TLS upgrade needs the `fp` TXT value of the receiver: `avahi-browse -rpt _fcast._tcp`.
            txt: std::env::var("SJURYGG_IT_FCAST_FP")
                .map(|fp| HashMap::from([("fp".to_owned(), fp)]))
                .unwrap_or_default(),
        };
        let mut cfg = SessionConfig::new(DeviceModel::ChromecastGen3.capabilities());
        cfg.retry_delay = Duration::from_millis(100);
        let files = media_len(dir.path(), &["a.mp4", "b.mp4", "c.mp4"], 4)?;
        let mut s = spawn(target, items(files), Http::new(0), cfg);
        until(&mut s, "item 1 plays", |s| {
            s.state == State::Playing && s.current == Some(0)
        })
        .await?;
        // Next while item 1 plays: the receiver may report the old item stopped while item 2 loads.
        s.commands.send(SessionCommand::Next).await.map_err(err)?;
        until(&mut s, "item 2 plays", |s| {
            s.state == State::Playing && s.current == Some(1)
        })
        .await?;
        until(&mut s, "item 3 plays", |s| {
            s.state == State::Playing && s.current == Some(2)
        })
        .await?;
        let st = until(&mut s, "Stopped", |s| s.state.is_terminal()).await?;
        assert_eq!((st.state, st.error), (State::Stopped, None));
        Ok(())
    }

    /// IT-WEB-050 (session part): a YouTube item starts the YouTube app, gives the screen ID to the fake
    /// `youtube.com`, and reports the state and position of the app. Stop stops the media and closes the app. A
    /// refused lounge request is the item error [`crate::youtube::UNAVAILABLE`] and no `FetchBlocked`.
    #[tokio::test]
    async fn it_web_050_youtube_item() -> io::Result<()> {
        use fake_cast::{YT_SESSION_ID, YT_TRANSPORT_ID, receiver_status};
        for refuse in [false, true] {
            let (web, lounge) = crate::youtube::tests::fake_lounge(refuse).await?;
            let o = HashMap::from([("start".to_owned(), zbus::OwnedVariant::from(12.5f64))]);
            let item =
                crate::youtube::check("dQw4w9WgXcQ", o).map_err(|e| err(format!("{e:?}")))?;
            let fake = FakeCast::start().await?;
            let target = Target {
                name: "fake".into(),
                protocol: Protocol::Cast,
                addr: fake.addr()?,
                txt: HashMap::new(),
            };
            let mut cfg = SessionConfig::new(DeviceModel::ChromecastGen3.capabilities());
            cfg.lounge = Some(Arc::new(lounge));
            cfg.fetch_wait = Duration::from_millis(200);
            let item = QueueItem {
                path: PathBuf::new(),
                title: item.title.clone(),
                web: Some(Arc::new(item)),
            };
            let mut s = spawn(target, vec![item], Http::new(0), cfg);
            let mut peer = accept(&fake).await?;
            peer.youtube_launch("screen-1").await?;
            if refuse {
                let e = next_error(&mut s).await?;
                assert_eq!(
                    (e.kind, e.reason.as_str()),
                    (SessionError::ItemFailed, crate::youtube::UNAVAILABLE)
                );
                let st = until(&mut s, "the end", |s| s.state.is_terminal()).await?;
                assert_eq!(st.end, Some("item_failed"));
                assert_eq!(web.heads().len(), 2);
                continue;
            }
            peer.send(
                NS_MEDIA,
                YT_TRANSPORT_ID,
                "*",
                media_status_at(1, "PLAYING", 12.5, 1.0),
            )
            .await?;
            let st = until(&mut s, "Playing", |s| s.state == State::Playing).await?;
            assert!((12.5..14.0).contains(&st.position), "{}", st.position);
            let heads = web.heads();
            assert!(heads[0].ends_with("screen_ids=screen-1"), "{heads:?}");
            assert!(heads[2].contains("req0_videoId=dQw4w9WgXcQ&"), "{heads:?}");
            assert!(heads[2].contains("req0_currentTime=12.5&"), "{heads:?}");
            // The HTTP server of sjurygg is not used: no FetchBlocked after the fetch time.
            tokio::time::sleep(Duration::from_millis(400)).await;
            assert_eq!(s.state.borrow().error, None);

            s.commands.send(SessionCommand::Stop).await.map_err(err)?;
            let m = expect(&mut peer, "STOP").await?;
            assert_eq!(m.destination, YT_TRANSPORT_ID);
            peer.reply(&m, media_status(1, "IDLE", Some("CANCELLED")))
                .await?;
            let m = expect(&mut peer, "STOP").await?;
            assert_eq!(
                (m.destination.as_str(), &m.payload["sessionId"]),
                ("receiver-0", &json!(YT_SESSION_ID))
            );
            peer.reply(&m, receiver_status(&[])).await?;
            let st = until(&mut s, "Stopped", |s| s.state.is_terminal()).await?;
            assert_eq!((st.state, st.end), (State::Stopped, Some("stopped")));
        }
        Ok(())
    }

    /// IT-WEB-050: the device cannot start the YouTube app (LAUNCH_ERROR). The item fails, and the next item of the
    /// queue starts the Default Media Receiver again and plays.
    #[tokio::test]
    async fn it_web_050_failed_youtube_launch_then_a_file() -> io::Result<()> {
        use fake_cast::{SESSION_ID, launch_status, receiver_status};
        let dir = tempfile::tempdir()?;
        let files = media(dir.path(), &["after.mp4"])?;
        let (_web, lounge) = crate::youtube::tests::fake_lounge(false).await?;
        let yt = crate::youtube::check("dQw4w9WgXcQ", HashMap::new())
            .map_err(|e| err(format!("{e:?}")))?;
        let mut queue = vec![QueueItem {
            path: PathBuf::new(),
            title: yt.title.clone(),
            web: Some(Arc::new(yt)),
        }];
        queue.extend(items(files));
        let fake = FakeCast::start().await?;
        let target = Target {
            name: "fake".into(),
            protocol: Protocol::Cast,
            addr: fake.addr()?,
            txt: HashMap::new(),
        };
        let mut cfg = SessionConfig::new(DeviceModel::ChromecastGen3.capabilities());
        cfg.lounge = Some(Arc::new(lounge));
        let mut s = spawn(target, queue, Http::new(0), cfg);
        let mut peer = accept(&fake).await?;
        expect(&mut peer, "CLOSE").await?;
        let m = expect(&mut peer, "LAUNCH").await?;
        assert_eq!(m.payload["appId"], castv2::YOUTUBE_APP);
        peer.reply(&m, json!({"type": "LAUNCH_ERROR", "reason": "NOT_FOUND"}))
            .await?;
        let e = next_error(&mut s).await?;
        assert_eq!((e.kind, e.item), (SessionError::ItemFailed, Some(0)));
        let m = expect(&mut peer, "LAUNCH").await?;
        assert_eq!(m.payload["appId"], castv2::MEDIA_RECEIVER);
        peer.reply(&m, launch_status(&m)).await?;
        peer.reply(
            &m,
            receiver_status(&[(castv2::MEDIA_RECEIVER, SESSION_ID, TRANSPORT_ID)]),
        )
        .await?;
        expect(&mut peer, "CONNECT").await?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "after.mp4");
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        let st = until(&mut s, "Playing", |s| s.state == State::Playing).await?;
        assert_eq!(st.current, Some(1));
        Ok(())
    }
}
