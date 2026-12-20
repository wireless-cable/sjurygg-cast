//! Google Cast (CASTV2) client. See ARCHITECTURE.md, "Google Cast client".
//!
//! [`connect`] opens TLS to the device and returns a [`Client`] handle and a receiver of [`Event`]s. One task owns
//! the socket: it answers PING, sends PING, matches replies to requests and turns device messages into events.

pub mod frame;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::io::{ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep_until, timeout};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::{
    CryptoProvider, ring, verify_tls12_signature, verify_tls13_signature,
};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};

use crate::frame::{CastMessage, MAX_FRAME};

/// App ID of the Default Media Receiver.
pub const MEDIA_RECEIVER: &str = "CC1AD845";
/// App ID of the YouTube receiver app (REQ-WEB-050).
pub const YOUTUBE_APP: &str = "233637DE";

pub const NS_CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
pub const NS_HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
pub const NS_RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
pub const NS_MEDIA: &str = "urn:x-cast:com.google.cast.media";
/// The namespace of the YouTube app that gives its screen ID (REQ-WEB-050).
pub const NS_MDX: &str = "urn:x-cast:com.google.youtube.mdx";

const SENDER: &str = "sender-0";
const RECEIVER: &str = "receiver-0";

/// Timers. The defaults are the values of REQ-CST-005. Tests use short values.
#[derive(Clone, Debug)]
pub struct Config {
    pub ping_interval: Duration,
    /// No frame for this long means the connection is lost.
    pub lost_after: Duration,
    /// Time limit for the TCP and TLS setup and for each request.
    pub request_timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ping_interval: Duration::from_secs(5),
            lost_after: Duration::from_secs(15),
            request_timeout: Duration::from_secs(10),
        }
    }
}

fn why(r: &Option<String>) -> &str {
    r.as_deref().unwrap_or("no reason given")
}

#[derive(Debug, thiserror::Error)]
pub enum CastError {
    #[error("connection error: {0}")]
    Io(#[from] std::io::Error),
    #[error("the device could not load the media: {}", why(.0))]
    LoadFailed(Option<String>),
    #[error("the device cancelled the load: {}", why(.0))]
    LoadCancelled(Option<String>),
    #[error("the device rejected the request as invalid: {}", why(.0))]
    InvalidRequest(Option<String>),
    #[error("the device could not start the media receiver: {}", why(.0))]
    LaunchError(Option<String>),
    #[error("the device answered {kind}: {}", why(.reason))]
    Rejected {
        kind: String,
        reason: Option<String>,
    },
    #[error("the connection is closed")]
    Closed,
    #[error("the device did not answer in time")]
    Timeout,
    #[error("no media receiver session is open")]
    NoSession,
    #[error("no media is loaded")]
    NoMedia,
    #[error("unexpected answer from the device: {0}")]
    Protocol(String),
}

/// What the connection task tells the session.
#[derive(Debug)]
pub enum Event {
    /// The first media status entry from the joined transport. Dropped when the event channel is full.
    Status(MediaStatus),
    /// The media ended: IDLE on the joined transport (sent after the matching `Status`), or an empty status list. IDLE
    /// without a reason counts only after the media started: before that, the device still loads it.
    Ended {
        media_session_id: i64,
        reason: IdleReason,
    },
    /// A device error with no waiting request: none was sent, or it timed out.
    Error(CastError),
    /// No frame for `lost_after`, a read error, or a frame over 64 KiB. The task has stopped.
    Lost,
    /// The device stopped the app or started a new session. The client does not launch again.
    SessionEnded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayerState {
    Idle,
    Loading,
    Buffering,
    Playing,
    Paused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleReason {
    Finished,
    Cancelled,
    Interrupted,
    Error,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MediaStatus {
    pub media_session_id: i64,
    pub state: PlayerState,
    pub idle_reason: Option<IdleReason>,
    pub current_time: f64,
    /// 1.0 is normal speed. 1.0 when the device does not send it.
    pub playback_rate: f64,
    pub duration: Option<f64>,
    pub active_track_ids: Vec<u32>,
    /// The status answers the last LOAD of this client (its `requestId`). The receiver handles a LOAD before it
    /// answers, so each status after this one is about the new item. A broadcast (`requestId` 0 or none) is never
    /// an answer: the request IDs of this client start at 1.
    pub load_answer: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct App {
    pub app_id: String,
    pub session_id: String,
    pub transport_id: String,
    pub display_name: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ReceiverStatus {
    pub apps: Vec<App>,
    pub volume_level: Option<f64>,
    pub muted: Option<bool>,
}

/// A WebVTT text track that the device fetches over HTTP (REQ-MED-021).
#[derive(Clone, Debug)]
pub struct TextTrack {
    pub id: u32,
    pub url: String,
    pub language: Option<String>,
    pub name: Option<String>,
}

/// One item for `LOAD`.
#[derive(Clone, Debug, Default)]
pub struct Media {
    pub url: String,
    pub content_type: String,
    pub title: Option<String>,
    /// Start position in seconds.
    pub start: f64,
    pub text_tracks: Vec<TextTrack>,
    pub active_track: Option<u32>,
}

impl Media {
    /// The `LOAD` payload without `requestId`. It never contains a volume (REQ-CST-007).
    fn load_payload(&self) -> Map<String, Value> {
        let mut media = json!({
            "contentId": self.url,
            "contentType": self.content_type,
            "streamType": "BUFFERED",
            "metadata": { "metadataType": 0, "title": self.title },
        });
        if !self.text_tracks.is_empty() {
            let tracks: Vec<Value> = self
                .text_tracks
                .iter()
                .map(|t| {
                    // A SUBTITLES track needs a language: "und" when it is not known. No null keys.
                    let mut v = json!({
                        "trackId": t.id,
                        "type": "TEXT",
                        "subtype": "SUBTITLES",
                        "trackContentId": t.url,
                        "trackContentType": "text/vtt",
                        "language": t.language.as_deref().unwrap_or("und"),
                    });
                    if let Some(n) = &t.name {
                        v["name"] = json!(n);
                    }
                    v
                })
                .collect();
            media["tracks"] = Value::Array(tracks);
        }
        let mut p = obj(json!({
            "type": "LOAD",
            "media": media,
            "autoplay": true,
            "currentTime": self.start,
        }));
        if let Some(id) = self.active_track {
            p.insert("activeTrackIds".into(), json!([id]));
        }
        p
    }
}

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

#[derive(Clone, Copy)]
enum Target {
    Receiver,
    /// Media namespace on the app's transport. `true`: insert the current `mediaSessionId`.
    Media(bool),
    /// Media `STOP` when the device has a media session and no `LOAD` waits for an answer. Otherwise nothing is
    /// sent and the answer is `Null`: a media `STOP` needs a `mediaSessionId`, and a device that loads has none.
    MediaStop,
    /// Receiver `STOP` with the app's `sessionId`: the device closes the app.
    AppStop,
    /// The YouTube namespace on the app's transport, without a session ID.
    Mdx,
}

enum Cmd {
    Request {
        target: Target,
        payload: Map<String, Value>,
        reply: oneshot::Sender<Result<Value, CastError>>,
    },
    Join {
        session_id: String,
        transport_id: String,
    },
    /// CLOSE to the joined transport, and forget the app, without an event. `done` answers when it is done.
    Leave(oneshot::Sender<()>),
    Close,
}

/// Handle to one device connection. Cheap to clone.
#[derive(Clone)]
pub struct Client {
    cmd: mpsc::Sender<Cmd>,
    request_timeout: Duration,
}

/// Opens TLS to the device, sends CONNECT to `receiver-0` and starts the connection task.
pub async fn connect(
    addr: SocketAddr,
    cfg: Config,
) -> Result<(Client, mpsc::Receiver<Event>), CastError> {
    // ponytail: rustls 0.23.48 deprecates the ring provider (no post-quantum key exchange).
    // The aws-lc-rs provider has it, but it needs cmake and a C toolchain. Before a move, make sure
    // that the Windows cross-build still works.
    #[allow(deprecated)]
    let provider = Arc::new(ring::default_provider());
    let tls = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| CastError::Protocol(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCert(provider)))
        .with_no_client_auth();
    let setup = async {
        let tcp = TcpStream::connect(addr).await?;
        let stream = TlsConnector::from(Arc::new(tls))
            .connect(ServerName::IpAddress(addr.ip().into()), tcp)
            .await?;
        let (rd, mut wr) = tokio::io::split(stream);
        frame::write_frame(&mut wr, &connect_msg(RECEIVER)).await?;
        Ok::<_, std::io::Error>((rd, wr))
    };
    let (rd, wr) = timeout(cfg.request_timeout, setup)
        .await
        .map_err(|_| CastError::Timeout)??;

    let (cmd_tx, cmd_rx) = mpsc::channel(16);
    let (ev_tx, ev_rx) = mpsc::channel(64);
    let (frame_tx, frame_rx) = mpsc::channel(16);
    let reader = tokio::spawn(read_loop(rd, frame_tx));
    let task = Task {
        wr,
        write_timeout: cfg.request_timeout,
        events: ev_tx,
        pending: HashMap::new(),
        next_id: 1,
        session: None,
        media_session_id: None,
        started: None,
        load_request: None,
        mdx_request: None,
        skipped: 0,
    };
    tokio::spawn(task.run(cfg.clone(), cmd_rx, frame_rx, reader));
    Ok((
        Client {
            cmd: cmd_tx,
            request_timeout: cfg.request_timeout,
        },
        ev_rx,
    ))
}

impl Client {
    async fn request(&self, target: Target, payload: Value) -> Result<Value, CastError> {
        let (reply, rx) = oneshot::channel();
        let payload = obj(payload);
        let exchange = async {
            self.cmd
                .send(Cmd::Request {
                    target,
                    payload,
                    reply,
                })
                .await
                .map_err(|_| CastError::Closed)?;
            rx.await.map_err(|_| CastError::Closed)?
        };
        timeout(self.request_timeout, exchange)
            .await
            .map_err(|_| CastError::Timeout)?
    }

    /// Receiver `GET_STATUS`.
    pub async fn receiver_status(&self) -> Result<ReceiverStatus, CastError> {
        let v = self
            .request(Target::Receiver, json!({"type": "GET_STATUS"}))
            .await?;
        Ok(parse_receiver_status(&v))
    }

    /// `LAUNCH` of the Default Media Receiver, then CONNECT to its transport. It replaces a running app
    /// (REQ-CST-002).
    pub async fn launch(&self) -> Result<(), CastError> {
        self.launch_app(MEDIA_RECEIVER).await
    }

    /// `LAUNCH` of `app_id`, then CONNECT to its transport. First the client leaves the app that it joined, without
    /// a `SessionEnded` event: the new app replaces it on the device. Events of the old app that the caller did not
    /// read yet stay in the channel.
    pub async fn launch_app(&self, app_id: &str) -> Result<(), CastError> {
        let (done, left) = oneshot::channel();
        self.cmd
            .send(Cmd::Leave(done))
            .await
            .map_err(|_| CastError::Closed)?;
        left.await.map_err(|_| CastError::Closed)?;
        let v = self
            .request(Target::Receiver, json!({"type": "LAUNCH", "appId": app_id}))
            .await?;
        let app = parse_receiver_status(&v)
            .apps
            .into_iter()
            .find(|a| a.app_id == app_id)
            .ok_or_else(|| {
                CastError::LaunchError(Some("the app is not in the receiver status".into()))
            })?;
        if app.session_id.is_empty() || app.transport_id.is_empty() {
            return Err(CastError::LaunchError(Some(
                "the app has no session ID or transport ID".into(),
            )));
        }
        self.cmd
            .send(Cmd::Join {
                session_id: app.session_id,
                transport_id: app.transport_id,
            })
            .await
            .map_err(|_| CastError::Closed)
    }

    pub async fn load(&self, media: &Media) -> Result<(), CastError> {
        self.request(Target::Media(false), Value::Object(media.load_payload()))
            .await
            .map(drop)
    }

    pub async fn play(&self) -> Result<(), CastError> {
        self.request(Target::Media(true), json!({"type": "PLAY"}))
            .await
            .map(drop)
    }

    pub async fn pause(&self) -> Result<(), CastError> {
        self.request(Target::Media(true), json!({"type": "PAUSE"}))
            .await
            .map(drop)
    }

    pub async fn seek(&self, seconds: f64) -> Result<(), CastError> {
        self.request(
            Target::Media(true),
            json!({"type": "SEEK", "currentTime": seconds}),
        )
        .await
        .map(drop)
    }

    /// Stops the media, also while the device still loads it, then closes the app on the device: a media
    /// `STOP` when there is a media session, then always a receiver `STOP`. A failed media `STOP` does not stop
    /// the receiver `STOP`. An app that closed after the media `STOP` is a success.
    pub async fn stop(&self) -> Result<(), CastError> {
        let media = self
            .request(Target::MediaStop, json!({"type": "STOP"}))
            .await;
        if let Err(CastError::NoSession) = media {
            return Err(CastError::NoSession);
        }
        let app = match self.request(Target::AppStop, json!({"type": "STOP"})).await {
            Err(CastError::NoSession) => Ok(Value::Null),
            r => r,
        };
        media.and(app).map(drop)
    }

    /// Changes the device volume. Call it only on a user action (REQ-CST-007).
    pub async fn set_volume(&self, level: f64) -> Result<(), CastError> {
        let level = level.clamp(0.0, 1.0);
        self.request(
            Target::Receiver,
            json!({"type": "SET_VOLUME", "volume": {"level": level}}),
        )
        .await
        .map(drop)
    }

    /// `EDIT_TRACKS_INFO`: show text track `id`, or no text track with `None`.
    pub async fn set_text_track(&self, id: Option<u32>) -> Result<(), CastError> {
        let ids: Vec<u32> = id.into_iter().collect();
        self.request(
            Target::Media(true),
            json!({"type": "EDIT_TRACKS_INFO", "activeTrackIds": ids}),
        )
        .await
        .map(drop)
    }

    /// The screen ID of the YouTube app (`getMdxSessionStatus`, REQ-WEB-050): printable ASCII, 1 to 256 bytes.
    /// Call it after `launch_app(YOUTUBE_APP)`.
    pub async fn mdx_screen_id(&self) -> Result<String, CastError> {
        let v = self
            .request(Target::Mdx, json!({"type": "getMdxSessionStatus"}))
            .await?;
        match v["data"]["screenId"].as_str() {
            Some(s) if (1..=256).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic()) => {
                Ok(s.to_owned())
            }
            _ => Err(CastError::Protocol(
                "the YouTube app sent no valid screen ID".into(),
            )),
        }
    }

    /// Media `GET_STATUS`. `None` when the device reports no media.
    pub async fn media_status(&self) -> Result<Option<MediaStatus>, CastError> {
        let v = self
            .request(Target::Media(false), json!({"type": "GET_STATUS"}))
            .await?;
        Ok(media_status(&v))
    }

    /// Sends CLOSE and stops the connection task. No `Lost` event follows. Waits at most `request_timeout`.
    pub async fn close(&self) {
        let _ = timeout(self.request_timeout, self.cmd.send(Cmd::Close)).await;
    }
}

fn connect_msg(dest: &str) -> CastMessage {
    let p = json!({"type": "CONNECT", "origin": {}, "userAgent": "sjurygg"});
    frame::text(SENDER, dest, NS_CONNECTION, p.to_string())
}

fn close_msg(dest: &str) -> CastMessage {
    frame::text(
        SENDER,
        dest,
        NS_CONNECTION,
        json!({"type": "CLOSE"}).to_string(),
    )
}

async fn read_loop(
    mut rd: ReadHalf<TlsStream<TcpStream>>,
    tx: mpsc::Sender<std::io::Result<Vec<u8>>>,
) {
    loop {
        let r = frame::read_frame(&mut rd).await;
        let stop = r.is_err();
        if tx.send(r).await.is_err() || stop {
            return;
        }
    }
}

struct Task {
    wr: WriteHalf<TlsStream<TcpStream>>,
    /// A write that takes longer is a write error: a device that does not read is lost (REQ-CST-005).
    write_timeout: Duration,
    events: mpsc::Sender<Event>,
    pending: HashMap<u64, oneshot::Sender<Result<Value, CastError>>>,
    next_id: u64,
    /// `(sessionId, transportId)` of the app that this client launched.
    session: Option<(String, String)>,
    media_session_id: Option<i64>,
    /// The media session that had a state other than IDLE since its LOAD.
    started: Option<i64>,
    /// The request ID of the last `LOAD`, until the device answers it. Also after the caller stopped waiting.
    load_request: Option<u64>,
    /// The request ID of the last `getMdxSessionStatus`. The YouTube app answers without a `requestId`.
    mdx_request: Option<u64>,
    /// Frames and messages skipped so far, for the log level.
    skipped: u64,
}

impl Task {
    async fn run(
        mut self,
        cfg: Config,
        mut cmds: mpsc::Receiver<Cmd>,
        mut frames: mpsc::Receiver<std::io::Result<Vec<u8>>>,
        reader: tokio::task::JoinHandle<()>,
    ) {
        let mut ping = tokio::time::interval(cfg.ping_interval);
        let mut deadline = Instant::now() + cfg.lost_after;
        let lost = loop {
            tokio::select! {
                f = frames.recv() => match f {
                    Some(Ok(body)) => {
                        deadline = Instant::now() + cfg.lost_after;
                        if let Err(e) = self.on_frame(&body).await {
                            tracing::warn!("cast write failed: {e}");
                            break true;
                        }
                    }
                    Some(Err(e)) => {
                        tracing::warn!("cast connection read failed: {e}");
                        break true;
                    }
                    None => break true,
                },
                c = cmds.recv() => match c {
                    Some(Cmd::Request { target, payload, reply }) => {
                        if let Err(e) = self.on_request(target, payload, reply).await {
                            tracing::warn!("cast write failed: {e}");
                            break true;
                        }
                    }
                    Some(Cmd::Join { session_id, transport_id }) => {
                        let r = self.write(&connect_msg(&transport_id)).await;
                        self.session = Some((session_id, transport_id));
                        self.media_session_id = None;
                        self.started = None;
                        self.load_request = None;
                        if r.is_err() {
                            break true;
                        }
                    }
                    Some(Cmd::Leave(done)) => {
                        if let Some((_, t)) = self.session.take() {
                            let _ = self.write(&close_msg(&t)).await;
                        }
                        self.media_session_id = None;
                        self.started = None;
                        self.load_request = None;
                        self.mdx_request = None;
                        let _ = done.send(());
                    }
                    Some(Cmd::Close) | None => {
                        if let Some((_, t)) = &self.session {
                            let _ = self.write(&close_msg(t)).await;
                        }
                        let _ = self.write(&close_msg(RECEIVER)).await;
                        break false;
                    }
                },
                _ = ping.tick() => {
                    self.pending.retain(|_, tx| !tx.is_closed());
                    let msg = frame::text(SENDER, RECEIVER, NS_HEARTBEAT, json!({"type": "PING"}).to_string());
                    if self.write(&msg).await.is_err() {
                        break true;
                    }
                }
                _ = sleep_until(deadline) => {
                    tracing::warn!("no frame from the cast device for {:?}", cfg.lost_after);
                    break true;
                }
            }
        };
        reader.abort();
        if lost {
            let _ = self.events.send(Event::Lost).await;
        }
        // Dropping `pending` gives `Closed` to every waiting request.
    }

    async fn write(&mut self, msg: &CastMessage) -> std::io::Result<()> {
        timeout(self.write_timeout, frame::write_frame(&mut self.wr, msg))
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "write timed out"))?
    }

    async fn on_request(
        &mut self,
        target: Target,
        mut payload: Map<String, Value>,
        reply: oneshot::Sender<Result<Value, CastError>>,
    ) -> std::io::Result<()> {
        let (ns, dest) = match target {
            Target::Receiver => (NS_RECEIVER, RECEIVER.to_owned()),
            Target::MediaStop => {
                let Some((session_id, transport)) = &self.session else {
                    let _ = reply.send(Err(CastError::NoSession));
                    return Ok(());
                };
                let Some(id) = self
                    .media_session_id
                    .filter(|_| self.load_request.is_none())
                else {
                    let _ = reply.send(Ok(Value::Null));
                    return Ok(());
                };
                payload.insert("sessionId".into(), session_id.clone().into());
                payload.insert("mediaSessionId".into(), id.into());
                (NS_MEDIA, transport.clone())
            }
            Target::AppStop => {
                let Some((session_id, _)) = &self.session else {
                    let _ = reply.send(Err(CastError::NoSession));
                    return Ok(());
                };
                payload.insert("sessionId".into(), session_id.clone().into());
                (NS_RECEIVER, RECEIVER.to_owned())
            }
            Target::Mdx => {
                let Some((_, transport)) = &self.session else {
                    let _ = reply.send(Err(CastError::NoSession));
                    return Ok(());
                };
                self.mdx_request = Some(self.next_id);
                (NS_MDX, transport.clone())
            }
            Target::Media(with_media) => {
                let Some((session_id, transport)) = &self.session else {
                    let _ = reply.send(Err(CastError::NoSession));
                    return Ok(());
                };
                if with_media {
                    let Some(id) = self.media_session_id else {
                        let _ = reply.send(Err(CastError::NoMedia));
                        return Ok(());
                    };
                    payload.insert("mediaSessionId".into(), id.into());
                }
                payload.insert("sessionId".into(), session_id.clone().into());
                (NS_MEDIA, transport.clone())
            }
        };
        let id = self.next_id;
        self.next_id += 1;
        payload.insert("requestId".into(), id.into());
        let is_load = payload.get("type").and_then(Value::as_str) == Some("LOAD");
        let msg = frame::text(SENDER, &dest, ns, Value::Object(payload).to_string());
        if prost::Message::encoded_len(&msg) > MAX_FRAME {
            let _ = reply.send(Err(CastError::Protocol(
                "the request is over 64 KiB".into(),
            )));
            return Ok(());
        }
        if is_load {
            self.load_request = Some(id);
        }
        self.pending.insert(id, reply);
        self.write(&msg).await
    }

    /// Handles one frame. Only a write error is returned; a bad message is logged and skipped.
    async fn on_frame(&mut self, body: &[u8]) -> std::io::Result<()> {
        let msg = match <CastMessage as prost::Message>::decode(body) {
            Ok(m) => m,
            Err(e) => {
                self.skip(&format!("a malformed frame ({e})"), "");
                return Ok(());
            }
        };
        let Some(Value::Object(p)) = msg
            .payload_utf8
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
        else {
            self.skip("a message without a JSON object", &msg.namespace);
            return Ok(());
        };
        let kind = p
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let request_id = p.get("requestId").and_then(Value::as_u64);
        let load_answer = request_id.is_some() && request_id == self.load_request;
        if load_answer {
            self.load_request = None;
        }
        let p = Value::Object(p);
        if trace_on() {
            let session = self.session.as_ref();
            if let Some(line) = trace_line(
                &kind,
                &p,
                session.is_some_and(|(_, t)| *t == msg.source_id),
                session.map(|(sid, _)| sid.as_str()),
            ) {
                tracing::info!("cast trace: {line}");
            }
        }
        match (msg.namespace.as_str(), kind.as_str()) {
            (NS_HEARTBEAT, "PING") => {
                let pong = frame::text(
                    SENDER,
                    RECEIVER,
                    NS_HEARTBEAT,
                    json!({"type": "PONG"}).to_string(),
                );
                return self.write(&pong).await;
            }
            (NS_HEARTBEAT, "PONG") => {}
            (NS_CONNECTION, "CLOSE") => {
                if self
                    .session
                    .as_ref()
                    .is_some_and(|(_, t)| *t == msg.source_id)
                {
                    self.end_session().await;
                }
            }
            // A real receiver sends it before the RECEIVER_STATUS that answers LAUNCH. Only that status resolves
            // LAUNCH.
            (NS_RECEIVER, "LAUNCH_STATUS") => tracing::debug!(
                "cast launch status {:?}",
                cut(p["status"].as_str().unwrap_or_default())
            ),
            (NS_RECEIVER, "RECEIVER_STATUS") => {
                let status = parse_receiver_status(&p);
                if let Some((sid, _)) = &self.session
                    && !status.apps.iter().any(|a| a.session_id == *sid)
                {
                    self.end_session().await;
                }
                self.resolve(request_id, Ok(p));
            }
            (NS_MEDIA, "MEDIA_STATUS") => {
                // Only the joined transport speaks for this session. A status from another app is ignored.
                let ours = self
                    .session
                    .as_ref()
                    .is_some_and(|(_, t)| *t == msg.source_id);
                let status = media_status(&p);
                if status.is_none() && p["status"].get(0).is_some() {
                    self.skip("a media status entry that cannot be read", NS_MEDIA);
                }
                // An empty list means that the media session is gone (a stop on the device). The last media
                // session ends.
                let empty = p["status"].as_array().is_some_and(Vec::is_empty);
                if ours
                    && empty
                    && let Some(id) = self.media_session_id.take()
                {
                    let _ = self
                        .events
                        .send(Event::Ended {
                            media_session_id: id,
                            reason: IdleReason::Cancelled,
                        })
                        .await;
                }
                if let Some(mut s) = status.filter(|_| ours) {
                    s.load_answer = load_answer;
                    let idle = s.state == PlayerState::Idle;
                    if !idle {
                        self.started = Some(s.media_session_id);
                    } else if load_answer {
                        // A receiver can keep the ID of the item before.
                        self.started = None;
                    }
                    // A Chromecast answers the LOAD of an image with IDLE without a reason, before it gets the file.
                    let loads =
                        idle && s.idle_reason.is_none() && self.started != Some(s.media_session_id);
                    self.media_session_id = (!idle || loads).then_some(s.media_session_id);
                    // After the start, IDLE without a reason also ends the media. It counts as a stop, not as the end
                    // of the file, so the queue does not go on.
                    let ended = (idle && !loads).then(|| Event::Ended {
                        media_session_id: s.media_session_id,
                        reason: s.idle_reason.unwrap_or(IdleReason::Cancelled),
                    });
                    // A status is dropped when the session does not read its events; the next one replaces it.
                    let _ = self.events.try_send(Event::Status(s));
                    if let Some(e) = ended {
                        let _ = self.events.send(e).await;
                    }
                }
                self.resolve(request_id, Ok(p));
            }
            (NS_MDX, "mdxSessionStatus") => {
                let ours = self
                    .session
                    .as_ref()
                    .is_some_and(|(_, t)| *t == msg.source_id);
                if ours {
                    let id = request_id.or(self.mdx_request.take());
                    self.resolve(id, Ok(p));
                }
            }
            (ns @ (NS_RECEIVER | NS_MEDIA), kind) => match device_error(kind, &p) {
                Some(err) => {
                    // No waiting request (none, or it timed out): the session gets the error as an event.
                    let unsent = match request_id.and_then(|id| self.pending.remove(&id)) {
                        Some(tx) => tx.send(Err(err)).err().and_then(Result::err),
                        None => Some(err),
                    };
                    if let Some(err) = unsent {
                        let _ = self.events.send(Event::Error(err)).await;
                    }
                }
                None => self.skip(&format!("message {:?}", cut(kind)), ns),
            },
            (ns, kind) => self.skip(&format!("message {:?}", cut(kind)), ns),
        }
        Ok(())
    }

    /// Logs a skipped frame or message: the first one at `warn`, later ones at `debug`. The namespace comes from
    /// the device, so it is cut and quoted.
    fn skip(&mut self, what: &str, namespace: &str) {
        let ns = cut(namespace);
        if self.skipped == 0 {
            tracing::warn!("skipped cast {what} on {ns:?}; later skips are logged at debug");
        } else {
            tracing::debug!("skipped cast {what} on {ns:?}");
        }
        self.skipped += 1;
    }

    fn resolve(&mut self, request_id: Option<u64>, r: Result<Value, CastError>) {
        if let Some(tx) = request_id.and_then(|id| self.pending.remove(&id)) {
            let _ = tx.send(r);
        }
    }

    async fn end_session(&mut self) {
        self.session = None;
        self.media_session_id = None;
        self.started = None;
        self.load_request = None;
        let _ = self.events.send(Event::SessionEnded).await;
    }
}

/// Maps the error messages of the receiver and media namespaces (REQ-CST-004).
fn device_error(kind: &str, p: &Value) -> Option<CastError> {
    let reason = p
        .get("reason")
        .and_then(Value::as_str)
        .map(clean)
        .or_else(|| {
            p.get("detailedErrorCode")
                .and_then(Value::as_i64)
                .map(|c| format!("detailed error code {c}"))
        });
    Some(match kind {
        "LOAD_FAILED" => CastError::LoadFailed(reason),
        "LOAD_CANCELLED" => CastError::LoadCancelled(reason),
        "INVALID_REQUEST" => CastError::InvalidRequest(reason),
        "LAUNCH_ERROR" => CastError::LaunchError(reason),
        "INVALID_PLAYER_STATE" | "ERROR" => CastError::Rejected {
            kind: kind.to_owned(),
            reason,
        },
        _ => return None,
    })
}

/// Largest device text, in characters, that can reach the user (trust boundary B4).
const MAX_DEVICE_TEXT: usize = 256;

/// Removes control and format characters from device text and cuts it to [`MAX_DEVICE_TEXT`] characters.
fn clean(s: &str) -> String {
    s.chars()
        .filter(|&c| !c.is_control() && !is_format(c))
        .take(MAX_DEVICE_TEXT)
        .collect()
}

/// The Unicode format characters (Cf) that change how text shows: soft hyphen, zero-width, bidi controls,
/// BOM, interlinear annotation, tags.
/// ponytail: a subset of Cf. The full table is `sjurygg-core::device::is_format` (private); use it when castv2
/// may depend on `sjurygg-core`.
fn is_format(c: char) -> bool {
    matches!(c,
        '\u{AD}' | '\u{61C}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206F}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}'
        | '\u{E0001}' | '\u{E0020}'..='\u{E007F}')
}

/// The first 64 characters of a device string, for a log line.
fn cut(s: &str) -> String {
    s.chars().take(64).collect()
}

fn str_field(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn parse_receiver_status(p: &Value) -> ReceiverStatus {
    let status = &p["status"];
    let apps = status["applications"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|a| App {
                    app_id: str_field(a, "appId"),
                    session_id: str_field(a, "sessionId"),
                    transport_id: str_field(a, "transportId"),
                    display_name: clean(&str_field(a, "displayName")),
                })
                .collect()
        })
        .unwrap_or_default();
    ReceiverStatus {
        apps,
        volume_level: status["volume"]["level"].as_f64(),
        muted: status["volume"]["muted"].as_bool(),
    }
}

/// The first entry of a `MEDIA_STATUS`. The Default Media Receiver has one media session; other entries are
/// ignored. `None` for an entry with a missing or unknown field.
fn media_status(p: &Value) -> Option<MediaStatus> {
    parse_media_status(p["status"].get(0)?)
}

fn parse_media_status(s: &Value) -> Option<MediaStatus> {
    let state = match s["playerState"].as_str()? {
        "IDLE" => PlayerState::Idle,
        "LOADING" => PlayerState::Loading,
        "BUFFERING" => PlayerState::Buffering,
        "PLAYING" => PlayerState::Playing,
        "PAUSED" => PlayerState::Paused,
        _ => return None,
    };
    let idle_reason = match s["idleReason"].as_str() {
        Some("FINISHED") => Some(IdleReason::Finished),
        Some("CANCELLED") => Some(IdleReason::Cancelled),
        Some("INTERRUPTED") => Some(IdleReason::Interrupted),
        Some("ERROR") => Some(IdleReason::Error),
        _ => None,
    };
    Some(MediaStatus {
        load_answer: false,
        media_session_id: s["mediaSessionId"].as_i64()?,
        state,
        idle_reason,
        current_time: s["currentTime"].as_f64().unwrap_or(0.0),
        playback_rate: s["playbackRate"]
            .as_f64()
            .filter(|r| r.is_finite() && *r >= 0.0)
            .unwrap_or(1.0),
        duration: s["media"]["duration"].as_f64(),
        active_track_ids: s["activeTrackIds"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|i| i.as_u64()?.try_into().ok())
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// Accepts any certificate: Cast devices use self-signed certificates, and sjurygg does no device authentication
/// (ARCHITECTURE.md, "Trust boundaries", B4). The handshake signature is still checked against the given key.
#[derive(Debug)]
struct AnyCert(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, tokio_rustls::rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, tokio_rustls::rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, tokio_rustls::rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// `SJURYGG_CAST_TRACE=1`: log each received `MEDIA_STATUS`, `RECEIVER_STATUS` and `CLOSE` at INFO.
// ponytail: the library reads a sjurygg variable, once for each process. Move it to `Config` if another program
// uses castv2.
fn trace_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SJURYGG_CAST_TRACE").is_some_and(|v| v == "1"))
}

/// The trace text of one received message, or `None` for other types. Only states, reasons, numbers and app IDs:
/// no title, no URL, no `contentId`, no session or transport ID. `ours`: the message comes from the joined
/// transport. `session`: the `sessionId` of the joined app, to tell if an app in a `RECEIVER_STATUS` is ours.
fn trace_line(kind: &str, p: &Value, ours: bool, session: Option<&str>) -> Option<String> {
    let rid = p["requestId"]
        .as_u64()
        .map_or("-".into(), |r| r.to_string());
    let text = |v: &Value| cut(v.as_str().unwrap_or("-"));
    match kind {
        "MEDIA_STATUS" => {
            let list = p["status"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            let entries: Vec<String> = list
                .iter()
                .map(|e| {
                    format!(
                        "{}/{} id={} t={:.1}",
                        text(&e["playerState"]),
                        text(&e["idleReason"]),
                        e["mediaSessionId"]
                            .as_i64()
                            .map_or("-".into(), |i| i.to_string()),
                        e["currentTime"].as_f64().unwrap_or(-1.0),
                    )
                })
                .collect();
            Some(format!(
                "MEDIA_STATUS ours={ours} requestId={rid} entries={} [{}]",
                list.len(),
                entries.join(", ")
            ))
        }
        "RECEIVER_STATUS" => {
            let apps: Vec<String> = p["status"]["applications"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .map(|a| {
                    let mine = session.is_some_and(|s| a["sessionId"].as_str() == Some(s));
                    format!("{} ours={mine}", text(&a["appId"]))
                })
                .collect();
            Some(format!(
                "RECEIVER_STATUS requestId={rid} apps=[{}]",
                apps.join(", ")
            ))
        }
        "CLOSE" => Some(format!("CLOSE ours={ours}")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    /// The trace has the states, reasons and numbers, and never a title, a URL or an ID of the session.
    #[test]
    fn trace_line_has_no_private_text() {
        let m = serde_json::json!({"type": "MEDIA_STATUS", "requestId": 7, "status": [{
            "mediaSessionId": 3, "playerState": "IDLE", "idleReason": "CANCELLED", "currentTime": 12.25,
            "media": {"contentId": "http://172.20.0.2:8080/t/secret", "metadata": {"title": "Holiday.mkv"}}}]});
        let line = trace_line("MEDIA_STATUS", &m, true, Some("sess-9")).unwrap_or_default();
        assert_eq!(
            line,
            "MEDIA_STATUS ours=true requestId=7 entries=1 [IDLE/CANCELLED id=3 t=12.2]"
        );
        let empty = serde_json::json!({"type": "MEDIA_STATUS", "status": []});
        assert_eq!(
            trace_line("MEDIA_STATUS", &empty, false, None).as_deref(),
            Some("MEDIA_STATUS ours=false requestId=- entries=0 []")
        );
        let r = serde_json::json!({"type": "RECEIVER_STATUS", "status": {"applications": [
            {"appId": "CC1AD845", "sessionId": "sess-9", "transportId": "tr-9", "displayName": "Default"},
            {"appId": "E8C28D3C", "sessionId": "other", "transportId": "tr-1"}]}});
        let line = trace_line("RECEIVER_STATUS", &r, false, Some("sess-9")).unwrap_or_default();
        assert_eq!(
            line,
            "RECEIVER_STATUS requestId=- apps=[CC1AD845 ours=true, E8C28D3C ours=false]"
        );
        for secret in ["secret", "Holiday", "sess-9", "tr-9", "Default"] {
            assert!(!line.contains(secret), "{secret}");
        }
        assert_eq!(trace_line("PONG", &r, true, None), None);
    }

    use super::*;

    #[test]
    fn load_carries_no_volume_and_carries_tracks() {
        let m = Media {
            url: "http://h/v".into(),
            content_type: "video/mp4".into(),
            title: Some("T".into()),
            text_tracks: vec![TextTrack {
                id: 1,
                url: "http://h/s.vtt".into(),
                language: Some("en".into()),
                name: None,
            }],
            active_track: Some(1),
            ..Default::default()
        };
        let p = Value::Object(m.load_payload());
        assert!(!p.to_string().contains("volume"));
        assert_eq!(p["media"]["tracks"][0]["trackContentType"], "text/vtt");
        assert_eq!(p["activeTrackIds"], json!([1]));
        assert_eq!(p["media"]["tracks"][0]["language"], "en");
        // No null keys; a SUBTITLES track needs a language.
        assert!(p["media"]["tracks"][0].get("name").is_none(), "{p}");
        let mut m = m;
        m.text_tracks[0].language = None;
        let p = Value::Object(m.load_payload());
        assert_eq!(p["media"]["tracks"][0]["language"], "und");
    }

    #[test]
    fn device_errors_keep_the_reason() {
        let e = device_error("LOAD_FAILED", &json!({"reason": "X"}));
        assert!(matches!(e, Some(CastError::LoadFailed(Some(r))) if r == "X"));
        assert!(device_error("MEDIA_STATUS", &json!({})).is_none());
    }
}
