//! A scripted Google Cast receiver on localhost, for tests.
//!
//! The test is the script: it accepts the client with [`FakeCast::accept`], then reads the client's messages with
//! [`Peer::expect`] and answers with [`Peer::reply`], [`Peer::send`] or raw bytes ([`Peer::write_raw`]). The server
//! uses a self-signed certificate (`cert.der`, valid until 2126). A test plays a device that is slow to answer, for
//! example a `LOAD` that the device still loads, when it sends the reply later or never.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use castv2::frame::{self, CastMessage};
use castv2::{NS_CONNECTION, NS_HEARTBEAT, NS_MDX, NS_RECEIVER, YOUTUBE_APP};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::ring;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::server::TlsStream;

pub const SESSION_ID: &str = "session-1";
pub const TRANSPORT_ID: &str = "transport-1";
/// The session and transport of the YouTube app (REQ-WEB-050).
pub const YT_SESSION_ID: &str = "session-yt";
pub const YT_TRANSPORT_ID: &str = "transport-yt";
const RECV_LIMIT: Duration = Duration::from_secs(5);

static CERT: &[u8] = include_bytes!("cert.der");
static KEY: &[u8] = include_bytes!("key.der");

/// The FCast `fp` of the certificate: SHA-256 of its public key, in base64. `openssl x509 -inform der -in cert.der
/// -noout -pubkey | openssl pkey -pubin -outform der | openssl dgst -sha256 -binary | base64`.
pub const CERT_FP: &str = "i/gyw3q0WpQyAqbEetLBw4VnxslBpfd+2tOC+cnvFKc=";

/// A TLS server with the certificate, also for a fake FCast v4 receiver.
pub fn tls_acceptor() -> io::Result<TlsAcceptor> {
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(KEY.to_vec()));
    // ponytail: rustls 0.23.48 deprecates the ring provider (no post-quantum key exchange).
    // The aws-lc-rs provider has it, but it needs cmake and a C toolchain. Before a move, make sure
    // that the Windows cross-build still works.
    #[allow(deprecated)]
    let config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .and_then(|b| {
            b.with_no_client_auth()
                .with_single_cert(vec![CertificateDer::from(CERT.to_vec())], key)
        })
        .map_err(io::Error::other)?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}

pub struct FakeCast {
    listener: TcpListener,
    acceptor: TlsAcceptor,
}

impl FakeCast {
    /// Binds to a free port on 127.0.0.1.
    pub async fn start() -> io::Result<Self> {
        Self::start_on("127.0.0.1:0").await
    }

    /// Binds to `addr`, for example a Cast group port in the 32xxx range.
    pub async fn start_on(addr: &str) -> io::Result<Self> {
        Ok(Self {
            listener: TcpListener::bind(addr).await?,
            acceptor: tls_acceptor()?,
        })
    }

    pub fn addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Accepts one client and completes the TLS handshake.
    pub async fn accept(&self) -> io::Result<Peer> {
        let (tcp, _) = self.listener.accept().await?;
        Ok(Peer {
            stream: self.acceptor.accept(tcp).await?,
            auto_pong: true,
            pings: 0,
        })
    }
}

/// One message from the client.
#[derive(Debug, Clone)]
pub struct Msg {
    pub namespace: String,
    pub source: String,
    pub destination: String,
    pub payload: Value,
}

impl Msg {
    pub fn kind(&self) -> &str {
        self.payload["type"].as_str().unwrap_or_default()
    }

    pub fn request_id(&self) -> Option<u64> {
        self.payload["requestId"].as_u64()
    }
}

pub struct Peer {
    stream: TlsStream<TcpStream>,
    /// Answer PING with PONG. Set to `false` to play a dead device.
    pub auto_pong: bool,
    /// PINGs received so far.
    pub pings: usize,
}

fn bad(e: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

impl Peer {
    /// The next message that is not a heartbeat. Waits at most 5 s for each message.
    pub async fn recv(&mut self) -> io::Result<Msg> {
        loop {
            let msg = self.recv_any().await?;
            if msg.namespace != NS_HEARTBEAT {
                return Ok(msg);
            }
        }
    }

    /// The next message, heartbeats included. Counts PING and answers it when `auto_pong` is set.
    pub async fn recv_any(&mut self) -> io::Result<Msg> {
        let body = tokio::time::timeout(RECV_LIMIT, frame::read_frame(&mut self.stream))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no message from the client"))??;
        let m: CastMessage = prost::Message::decode(body.as_slice()).map_err(bad)?;
        let payload: Value =
            serde_json::from_str(m.payload_utf8.as_deref().unwrap_or_default()).map_err(bad)?;
        let msg = Msg {
            namespace: m.namespace,
            source: m.source_id,
            destination: m.destination_id,
            payload,
        };
        if msg.namespace == NS_HEARTBEAT && msg.kind() == "PING" {
            self.pings += 1;
            if self.auto_pong {
                self.send(
                    NS_HEARTBEAT,
                    &msg.destination,
                    &msg.source,
                    json!({"type": "PONG"}),
                )
                .await?;
            }
        }
        Ok(msg)
    }

    /// The next message, which must have type `kind`.
    pub async fn expect(&mut self, kind: &str) -> io::Result<Msg> {
        let m = self.recv().await?;
        if m.kind() == kind {
            Ok(m)
        } else {
            Err(bad(format!("expected {kind}, got {m:?}")))
        }
    }

    pub async fn send(
        &mut self,
        namespace: &str,
        source: &str,
        destination: &str,
        payload: Value,
    ) -> io::Result<()> {
        let msg = frame::text(source, destination, namespace, payload.to_string());
        frame::write_frame(&mut self.stream, &msg).await
    }

    /// Answers `to` on its namespace, with its `requestId`.
    pub async fn reply(&mut self, to: &Msg, mut payload: Value) -> io::Result<()> {
        payload["requestId"] = to.request_id().unwrap_or(0).into();
        let (ns, src, dst) = (
            to.namespace.clone(),
            to.destination.clone(),
            to.source.clone(),
        );
        self.send(&ns, &src, &dst, payload).await
    }

    /// Writes bytes as they are, for short reads, bad lengths and malformed frames.
    pub async fn write_raw(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.stream.write_all(bytes).await?;
        self.stream.flush().await
    }

    /// The normal start: CONNECT to `receiver-0`, LAUNCH (answered with [`launch_status`], then a
    /// `RECEIVER_STATUS` with [`SESSION_ID`] and [`TRANSPORT_ID`], as a real device does), CONNECT to the transport.
    pub async fn handshake(&mut self) -> io::Result<()> {
        self.expect("CONNECT").await?;
        let launch = self.expect("LAUNCH").await?;
        self.reply(&launch, launch_status(&launch)).await?;
        self.reply(
            &launch,
            receiver_status(&[("CC1AD845", SESSION_ID, TRANSPORT_ID)]),
        )
        .await?;
        let c = self.expect("CONNECT").await?;
        if c.destination != TRANSPORT_ID || c.namespace != NS_CONNECTION {
            return Err(bad(format!("CONNECT to the wrong place: {c:?}")));
        }
        Ok(())
    }

    /// Answers the receiver `STOP` that follows a media `STOP` (a Stop from sjurygg closes the app). It must go to
    /// `receiver-0` with [`SESSION_ID`]. The answer has no app, as a real device that closed the app. Returns it.
    pub async fn expect_app_stop(&mut self) -> io::Result<Msg> {
        let m = self.expect("STOP").await?;
        if m.namespace != NS_RECEIVER
            || m.destination != "receiver-0"
            || m.payload["sessionId"] != SESSION_ID
            || m.payload.get("mediaSessionId").is_some()
        {
            return Err(bad(format!("not a receiver STOP of the app: {m:?}")));
        }
        self.reply(&m, receiver_status(&[])).await?;
        Ok(m)
    }

    /// The switch to the YouTube app after [`Self::handshake`] (REQ-WEB-050): CLOSE to [`TRANSPORT_ID`], LAUNCH of
    /// `233637DE` (answered with [`YT_SESSION_ID`] and [`YT_TRANSPORT_ID`]), CONNECT to its transport, and
    /// `getMdxSessionStatus`, answered with `screen` and without a request ID.
    pub async fn youtube_launch(&mut self, screen: &str) -> io::Result<()> {
        let c = self.expect("CLOSE").await?;
        if c.destination != TRANSPORT_ID {
            return Err(bad(format!("CLOSE to the wrong place: {c:?}")));
        }
        let launch = self.expect("LAUNCH").await?;
        if launch.payload["appId"] != YOUTUBE_APP {
            return Err(bad(format!("not the YouTube app: {launch:?}")));
        }
        self.reply(&launch, launch_status(&launch)).await?;
        self.reply(
            &launch,
            receiver_status(&[(YOUTUBE_APP, YT_SESSION_ID, YT_TRANSPORT_ID)]),
        )
        .await?;
        let c = self.expect("CONNECT").await?;
        if c.destination != YT_TRANSPORT_ID {
            return Err(bad(format!("CONNECT to the wrong place: {c:?}")));
        }
        let m = self.expect("getMdxSessionStatus").await?;
        if m.namespace != NS_MDX || m.destination != YT_TRANSPORT_ID {
            return Err(bad(format!("not an mdx request to the app: {m:?}")));
        }
        let answer = json!({"type": "mdxSessionStatus", "data": {"screenId": screen}});
        self.send(NS_MDX, YT_TRANSPORT_ID, &m.source, answer).await
    }

    /// Sends a `RECEIVER_STATUS` without a request ID, as the device does after a change.
    pub async fn push_receiver_status(&mut self, apps: &[(&str, &str, &str)]) -> io::Result<()> {
        self.send(NS_RECEIVER, "receiver-0", "*", receiver_status(apps))
            .await
    }
}

/// A `RECEIVER_STATUS` payload with `(appId, sessionId, transportId)` entries and volume 0.3.
pub fn receiver_status(apps: &[(&str, &str, &str)]) -> Value {
    let apps: Vec<Value> = apps
        .iter()
        .map(|(a, s, t)| json!({"appId": a, "sessionId": s, "transportId": t, "displayName": a}))
        .collect();
    json!({"type": "RECEIVER_STATUS", "status": {"applications": apps, "volume": {"level": 0.3, "muted": false}}})
}

/// The `LAUNCH_STATUS` that a real receiver sends before the `RECEIVER_STATUS` (Default Media Receiver).
/// The fields are from `google-cast-protocol` 0.1.0, `namespaces::Receiver::LaunchStatus`.
/// [`Peer::reply`] also adds the `requestId` of LAUNCH: a client that resolves LAUNCH with this message fails.
pub fn launch_status(launch: &Msg) -> Value {
    json!({"type": "LAUNCH_STATUS", "launchRequestId": launch.request_id(), "status": "USER_ALLOWED"})
}

/// A `MEDIA_STATUS` payload with one entry, at 1.5 s of 60 s.
pub fn media_status(media_session_id: i64, state: &str, idle_reason: Option<&str>) -> Value {
    let mut v = media_status_at(media_session_id, state, 1.5, 1.0);
    v["status"][0]["idleReason"] = json!(idle_reason);
    v
}

/// A `MEDIA_STATUS` payload with one entry at `current_time` of 60 s and `playback_rate`. Like the Default Media
/// Receiver, the fake sends a status only when the test sends one: a test that sends one `PLAYING` and then
/// nothing plays a device that reports only state changes.
pub fn media_status_at(
    media_session_id: i64,
    state: &str,
    current_time: f64,
    playback_rate: f64,
) -> Value {
    json!({"type": "MEDIA_STATUS", "status": [{
        "mediaSessionId": media_session_id,
        "playerState": state,
        "currentTime": current_time,
        "playbackRate": playback_rate,
        "media": {"duration": 60.0},
    }]})
}
