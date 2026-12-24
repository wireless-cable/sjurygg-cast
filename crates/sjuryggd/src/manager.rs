//! The session manager: one session per device, the session numbers, and the bridge from a `sessions` task to its
//! `Session1` object (ARCHITECTURE.md §3.1, §3.2, §4.2).

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use sjurygg_core::device::{preferred_address, sanitize_device_text};
use sjurygg_core::plan::DeviceModel;
use sjurygg_core::session::{SessionError, State};
use sjurygg_core::settings::Protocol;
use sjurygg_dbus::{Error, SessionStatus};
use tokio::sync::{mpsc, watch};

use crate::backend::Target;
use crate::dbus_api::{ManagerCommand, SessionHandle, Shared, lock};
use crate::devices::{CAST_PORT, Device, FCAST_PORT, valid_fingerprint};
use crate::http::Http;
use crate::sessions::{self, ErrorInfo, QueueItem, SessionCommand, SessionConfig, SessionState};

/// Time limit of one connect probe for a manual device without a protocol.
const PROBE_TIMEOUT: Duration = Duration::from_millis(700);

struct Live {
    id: u32,
    commands: mpsc::Sender<SessionCommand>,
    state: watch::Receiver<SessionState>,
    status: watch::Receiver<SessionStatus>,
    /// The fingerprint of the device when the session started. The session connects with it (REQ-DSC-012).
    fp: Option<String>,
    zone: crate::dbus_api::FirewallZone,
    protocol: Protocol,
}

/// REQ-WEB-090: FCast has no YouTube app yet.
pub(crate) fn no_youtube() -> Error {
    Error::Unsupported("an FCast device cannot play a YouTube video (REQ-WEB-090)".into())
}

/// The wait for the session to take a `Cast`, and for an ending session to reach `Stopped` or `Failed`.
const SESSION_WAIT: Duration = Duration::from_secs(5);
/// Time limit of the DNS lookup of a manual host name.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(3);

/// A session that connected without the new pin must not get more media URLs. A discovered device has
/// no pin: a session that went through TLS (`live_fp`) keeps its proved key, so a new `fp` in mDNS does
/// not stop the append. A session without TLS does not take a new `fp`.
fn takes_append(device: &Device, live_fp: Option<&str>) -> bool {
    live_fp == device.fingerprint.as_deref() || (!device.manual && live_fp.is_some())
}

/// A session that still takes commands.
fn running(l: &Live) -> bool {
    !l.commands.is_closed() && !l.state.borrow().state.is_terminal()
}

/// Gives `files` to the running session of the device. Returns false when the session ended before it took them.
async fn add_to(l: &Live, files: &[QueueItem], mode: sessions::CastMode) -> bool {
    let (ack, taken) = tokio::sync::oneshot::channel();
    let cmd = SessionCommand::Cast {
        files: files.to_vec(),
        mode,
        ack: Some(ack),
    };
    if l.commands.send(cmd).await.is_err() {
        return false;
    }
    // ponytail: a session that is busy for longer than SESSION_WAIT counts as one that has the files.
    !matches!(tokio::time::timeout(SESSION_WAIT, taken).await, Ok(Err(_)))
}

/// The desktop parts that follow each session. `None` leaves a part out (tests).
#[derive(Default)]
pub struct Desktop {
    /// The bus of the MPRIS players (REQ-UI-020).
    #[cfg(unix)]
    pub mpris: Option<crate::bus::Bus>,
    /// The suspend inhibit (REQ-CST-030).
    #[cfg(unix)]
    pub inhibit: Option<crate::inhibit::Inhibitor>,
    /// The cast notification (REQ-UI-001).
    #[cfg(unix)]
    pub notify: Option<crate::notify::Notifier>,
}

/// The settings of a new session to `device_id`: the limit of REQ-MED-013, burn-in, the image time and the image
/// transition.
fn session_config(s: &sjurygg_core::settings::Settings, device_id: &str) -> SessionConfig {
    // ponytail: one capability table for every device until the planner reads the device model or the FCast v4
    // capabilities (REQ-MED-002).
    let mut cfg = SessionConfig::new(DeviceModel::ChromecastGen3.capabilities());
    cfg.limit = s.limits.get(device_id).copied().unwrap_or_default();
    cfg.burn_in = s.burn_in;
    cfg.image_advance = s.image_advance;
    cfg.image_transition = s.image_transition;
    cfg
}

/// Runs until every sender of `rx` is gone. Commands run one at a time, so two casts to one new device give one
/// session.
pub async fn run(
    mut rx: mpsc::Receiver<ManagerCommand>,
    shared: Arc<Shared>,
    http: Http,
    desktop: Desktop,
) {
    // Windows has no desktop parts.
    #[cfg(windows)]
    let _ = &desktop;
    let mut live: HashMap<String, Live> = HashMap::new();
    let mut next_id: u32 = 0;
    let mut tools = crate::transcode::Tools::new(sjurygg_core::settings::Gpu::Auto);
    while let Some(ManagerCommand::Cast {
        device,
        files,
        skipped,
        mode,
        reply,
    }) = rx.recv().await
    {
        live.retain(|_, l| running(l));
        let youtube = files
            .iter()
            .any(|f| f.web.as_ref().is_some_and(|w| w.youtube.is_some()));
        if let Some(l) = live.get(&device.id) {
            if youtube && l.protocol == Protocol::Fcast {
                let _ = reply.send(Err(no_youtube()));
                continue;
            }
            if !takes_append(&device, l.fp.as_deref()) {
                let _ = reply.send(Err(Error::InvalidArgument(format!(
                    "the fingerprint of {} changed; stop the session first",
                    device.name
                ))));
                continue;
            }
            if add_to(l, &files, mode).await {
                let _ = reply.send(Ok(SessionHandle {
                    id: l.id,
                    skipped,
                    control: l.commands.clone(),
                    status: l.status.clone(),
                    errors: None,
                    zone: l.zone.clone(),
                    state: Some(l.state.clone()),
                }));
                continue;
            }
            // The session ended before it took the files: they go to a new session after the old one is down.
            let mut state = l.state.clone();
            let _ =
                tokio::time::timeout(SESSION_WAIT, state.wait_for(|s| s.state.is_terminal())).await;
            live.remove(&device.id);
        }
        let target = match target(&device).await {
            Ok(t) if youtube && t.protocol == Protocol::Fcast => {
                let _ = reply.send(Err(no_youtube()));
                continue;
            }
            Ok(t) => t,
            Err(e) => {
                let _ = reply.send(Err(e));
                continue;
            }
        };
        // Not under the settings lock: one lock at a time.
        let key_changed = lock(&shared.registry)
            .key_changed(&device.id)
            .then(|| device.id.clone());
        #[cfg(unix)]
        let open_window;
        let cfg = {
            let settings = lock(&shared.settings);
            let s = settings.get();
            #[cfg(unix)]
            {
                open_window = s.open_window;
            }
            let mut cfg = session_config(s, &device.id);
            cfg.key_changed = key_changed;
            // One encoder test per daemon, again only when the setting changes (REQ-MED-012).
            tools = tools.for_gpu(s.gpu);
            cfg.tools = tools.clone();
            #[cfg(test)]
            {
                cfg.lounge = lock(&shared.lounge).clone();
            }
            cfg
        };
        next_id += 1;
        let protocol = target.protocol;
        let s = sessions::spawn(target, files, http.clone(), cfg);
        #[cfg(unix)]
        if let Some(bus) = &desktop.mpris {
            tokio::spawn(crate::mpris::serve(
                bus.clone(),
                device.id.clone(),
                device.name.clone(),
                s.state.clone(),
                s.commands.clone(),
            ));
        }
        #[cfg(unix)]
        if let Some(n) = &desktop.notify {
            tokio::spawn(n.clone().serve(
                device.id.clone(),
                device.name.clone(),
                open_window,
                s.state.clone(),
                s.commands.clone(),
            ));
        }
        #[cfg(unix)]
        if let Some(i) = &desktop.inhibit {
            i.track(s.state.clone());
        }
        let first = status_of(&s.state.borrow());
        let (status_tx, status) = watch::channel(first);
        let (err_tx, errors) = mpsc::channel(16);
        let zone = crate::dbus_api::FirewallZone::default();
        tokio::spawn(bridge(
            s.state.clone(),
            s.errors,
            status_tx,
            err_tx,
            shared.firewall.get().cloned(),
            zone.clone(),
        ));
        let l = Live {
            id: next_id,
            commands: s.commands,
            state: s.state,
            status,
            fp: device.fingerprint.clone(),
            zone: zone.clone(),
            protocol,
        };
        let _ = reply.send(Ok(SessionHandle {
            id: l.id,
            skipped,
            control: l.commands.clone(),
            status: l.status.clone(),
            errors: Some(errors),
            zone,
            state: Some(l.state.clone()),
        }));
        live.insert(device.id, l);
    }
}

/// The address, port and protocol of a device. A manual device without a protocol: port 8009 means Cast and port
/// 46899 means FCast. Without a port, TCP connects to 8009 and 46899 at the same time decide; Cast wins when both
/// answer. Another port is refused.
pub async fn target(d: &Device) -> Result<Target, Error> {
    let ip = match (d.address(&crate::devices::lan()), &d.host) {
        (Some(ip), _) => ip,
        (None, Some(host)) => resolve(host).await?,
        (None, None) => return Err(Error::InvalidArgument(format!("{} has no address", d.id))),
    };
    let (protocol, port) = match (d.protocol, d.port) {
        (Some(p), port) => (p, port.unwrap_or(default_port(p))),
        (None, Some(CAST_PORT)) => (Protocol::Cast, CAST_PORT),
        (None, Some(FCAST_PORT)) => (Protocol::Fcast, FCAST_PORT),
        (None, Some(port)) => {
            return Err(Error::InvalidArgument(format!(
                "the protocol on port {port} is not known: add the device with cast:// or fcast://"
            )));
        }
        (None, None) => probe(ip, [CAST_PORT, FCAST_PORT]).await.ok_or_else(|| {
            Error::InvalidArgument(format!(
                "{} does not answer on port {CAST_PORT} or {FCAST_PORT}",
                d.id
            ))
        })?,
    };
    // A pin from the settings file is used only when it is valid, and only for FCast.
    if let Some(fp) = &d.fingerprint
        && (protocol != Protocol::Fcast || !valid_fingerprint(fp))
    {
        return Err(Error::InvalidArgument(format!(
            "the stored fingerprint of {} is not valid. Remove the device and add it again.",
            d.name
        )));
    }
    let txt: HashMap<String, String> = d
        .fingerprint
        .iter()
        .map(|fp| ("fp".to_owned(), fp.clone()))
        .collect();
    Ok(Target {
        name: d.name.clone(),
        protocol,
        addr: SocketAddr::new(ip, port),
        txt,
    })
}

/// An address that a host name gives must be on the LAN: private IPv4, link-local, or IPv6 ULA. A typed
/// address stays the user's choice.
pub(crate) fn lan_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

fn default_port(p: Protocol) -> u16 {
    match p {
        Protocol::Cast => CAST_PORT,
        Protocol::Fcast => FCAST_PORT,
    }
}

async fn resolve(host: &str) -> Result<IpAddr, Error> {
    let bad =
        |why: &str| Error::InvalidArgument(format!("cannot resolve the host name {host}: {why}"));
    let found = tokio::time::timeout(RESOLVE_TIMEOUT, tokio::net::lookup_host((host, 0)))
        .await
        .map_err(|_| bad("no answer in 3 s"))?
        .map_err(|_| bad("no such host"))?;
    let addrs: Vec<IpAddr> = found
        .map(|a| a.ip())
        .filter(|&ip| lan_address(ip))
        .collect();
    preferred_address(&addrs, &crate::devices::lan()).ok_or_else(|| bad("no LAN address"))
}

/// `ports`: the Cast port and the FCast port.
async fn probe(ip: IpAddr, [cast, fcast]: [u16; 2]) -> Option<(Protocol, u16)> {
    let open = |port: u16| async move {
        let c = tokio::net::TcpStream::connect((ip, port));
        matches!(tokio::time::timeout(PROBE_TIMEOUT, c).await, Ok(Ok(_)))
    };
    match tokio::join!(open(cast), open(fcast)) {
        (true, _) => Some((Protocol::Cast, cast)),
        (false, true) => Some((Protocol::Fcast, fcast)),
        (false, false) => None,
    }
}

/// Copies the session state to the `Session1` status and the errors to the `Error` signal. It drops `status` after
/// `Stopped` or `Failed`: then `dbus_api` removes the object.
async fn bridge(
    mut state: watch::Receiver<SessionState>,
    mut errors: mpsc::Receiver<ErrorInfo>,
    status: watch::Sender<SessionStatus>,
    err_tx: mpsc::Sender<(String, Vec<String>)>,
    firewall: Option<Arc<crate::system::Firewall>>,
    zone: crate::dbus_api::FirewallZone,
) {
    let mut errors_open = true;
    loop {
        tokio::select! {
            // An error comes before the state that it caused.
            biased;
            e = errors.recv(), if errors_open => match e {
                Some(e) => {
                    let mut signal = error_of(&e, &state.borrow());
                    // REQ-NET-010: "firewalld" and the zone when "Open Port" can open the port. The check takes up to 5 s: it
                    // runs on its own, so the status goes on. `FetchBlocked` changes no state, so its order does
                    // not matter.
                    if let (SessionError::FetchBlocked, Some(f), Ok(local)) =
                        (e.kind, firewall.clone(), e.reason.parse::<SocketAddr>())
                    {
                        let (err_tx, zone) = (err_tx.clone(), zone.clone());
                        tokio::spawn(async move {
                            let z = f.zone(local.ip()).await;
                            if let Some(z) = &z {
                                signal.1.extend(["firewalld".to_owned(), z.clone()]);
                            }
                            // The zone that the client shows is the zone that "Open Port" opens.
                            *crate::dbus_api::lock(&zone) = z;
                            let _ = err_tx.try_send(signal);
                        });
                    } else {
                        let _ = err_tx.try_send(signal);
                    }
                }
                None => errors_open = false,
            },
            changed = state.changed() => {
                let now = state.borrow_and_update().clone();
                status.send_replace(status_of(&now));
                if changed.is_err() || now.state.is_terminal() {
                    return;
                }
            }
        }
    }
}

/// The `State` names of `SessionStatus::state`.
pub fn state_name(s: State) -> &'static str {
    match s {
        State::Connecting { .. } => "connecting",
        State::Loading => "loading",
        State::Playing => "playing",
        State::Paused { .. } => "paused",
        State::Buffering => "buffering",
        State::ItemError => "item_error",
        State::Reconnecting { .. } => "reconnecting",
        State::Stopped => "stopped",
        State::Failed => "failed",
    }
}

/// Titles, not paths: a client never gets a full path (ARCHITECTURE.md §8.2). A title is a file name: it can have
/// control and bidi characters (U+202E shows "evil.mkv" as "vkm.live"), so it is cleaned as device text (B3).
fn status_of(s: &SessionState) -> SessionStatus {
    SessionStatus {
        state: state_name(s.state).to_owned(),
        position: s.position,
        duration: s.duration.unwrap_or(0.0),
        item: s
            .current
            .and_then(|i| s.queue.get(i))
            .map(|i| sanitize_device_text(&i.title))
            .unwrap_or_default(),
        queue: s
            .queue
            .iter()
            .map(|i| sanitize_device_text(&i.title))
            .collect(),
        text_tracks: s
            .text_tracks
            .iter()
            .map(|(id, label)| (id.to_string(), label.clone()))
            .collect(),
        transcode: s.transcode,
        end: s.end.unwrap_or_default().to_owned(),
    }
}

/// `Error(code, args)`: the code is the `SessionError` name. `ItemFailed` has the args (title, reason),
/// `FfmpegMissing` (title), `FetchBlocked` (port), the others (reason).
pub(crate) fn error_of(e: &ErrorInfo, s: &SessionState) -> (String, Vec<String>) {
    let mut args: Vec<String> = e
        .item
        .and_then(|i| s.queue.get(i))
        .map(|i| sanitize_device_text(&i.title))
        .into_iter()
        .collect();
    match e.kind {
        SessionError::FfmpegMissing => {}
        // REQ-NET-011: the client gets the port, not the local address.
        SessionError::FetchBlocked => args.push(
            e.reason
                .parse::<SocketAddr>()
                .map_or_else(|_| e.reason.clone(), |a| a.port().to_string()),
        ),
        _ => args.push(e.reason.clone()),
    }
    (format!("{:?}", e.kind), args)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use sjurygg_core::session::SessionError;
    use std::path::PathBuf;

    /// REQ-SET-004: a new session gets the transition of the settings.
    #[test]
    fn ut_set_004_session_gets_the_transition() {
        use sjurygg_core::settings::{ImageTransition, Settings};
        let s = Settings {
            image_transition: ImageTransition::Wipe,
            ..Settings::default()
        };
        let cfg = session_config(&s, "cast:a");
        assert_eq!(cfg.image_transition, ImageTransition::Wipe);
    }

    /// REQ-MED-013: the limit of the device goes into the session config, which the planner reads.
    #[test]
    fn ut_med_013_session_gets_the_device_limit() -> Result<(), Error> {
        let mut s = sjurygg_core::settings::Settings::default();
        crate::settings::set_limit(&mut s, "cast:a", 720, 2_000_000)?;
        let l = session_config(&s, "cast:a").limit;
        assert_eq!((l.max_height, l.max_bitrate), (Some(720), Some(2_000_000)));
        let l = session_config(&s, "cast:b").limit;
        assert_eq!((l.max_height, l.max_bitrate), (None, None));
        Ok(())
    }

    fn manual(port: Option<u16>, protocol: Option<Protocol>) -> Device {
        Device {
            id: "manual:127.0.0.1".into(),
            name: "TV".into(),
            protocol,
            addresses: vec![IpAddr::from([127, 0, 0, 1])],
            host: None,
            port,
            fingerprint: None,
            manual: true,
            instance: None,
        }
    }

    #[test]
    fn status_has_titles_and_snake_case_state() {
        let s = SessionState {
            state: State::ItemError,
            end: None,
            queue: [
                ("/m/x/link.mkv", "a b.mkv"),
                ("/m/c.mp4", "c\u{202e}4pm.\n.mp4"),
            ]
            .map(|(p, t)| QueueItem {
                path: PathBuf::from(p),
                web: None,
                title: t.into(),
            })
            .to_vec(),
            current: Some(1),
            position: 2.5,
            duration: None,
            error: None,
            inhibit: false,
            transcode: true,
            text_tracks: vec![(2, "film.srt".into())],
        };
        let st = status_of(&s);
        assert_eq!(st.text_tracks, [("2".to_owned(), "film.srt".to_owned())]);
        assert_eq!(st.state, "item_error");
        // B3: the bidi override and the line break are gone, in the item and in the queue.
        assert_eq!(st.item, "c4pm..mp4");
        assert_eq!(st.queue, ["a b.mkv", "c4pm..mp4"]);
        assert_eq!((st.position, st.duration, st.transcode), (2.5, 0.0, true));
        let e = ErrorInfo {
            kind: SessionError::ItemFailed,
            item: Some(0),
            reason: "bad".into(),
        };
        assert_eq!(
            error_of(&e, &s),
            (
                "ItemFailed".to_owned(),
                vec!["a b.mkv".to_owned(), "bad".to_owned()]
            )
        );
        let e = ErrorInfo {
            kind: SessionError::FfmpegMissing,
            item: Some(1),
            reason: "ffmpeg is not installed".into(),
        };
        assert_eq!(
            error_of(&e, &s),
            ("FfmpegMissing".to_owned(), vec!["c4pm..mp4".to_owned()])
        );
        let e = ErrorInfo {
            kind: SessionError::FetchBlocked,
            item: None,
            reason: "172.20.0.5:47800".into(),
        };
        assert_eq!(
            error_of(&e, &s),
            ("FetchBlocked".to_owned(), vec!["47800".to_owned()])
        );
        assert_eq!(
            state_name(State::Reconnecting { attempt: 2 }),
            "reconnecting"
        );
    }

    /// A stored pin that is not valid, or a pin on a Cast device, refuses the cast.
    #[tokio::test]
    async fn stored_fingerprint_is_checked() -> Result<(), Box<dyn std::error::Error>> {
        let fcast = |fp: &str, p| Device {
            fingerprint: Some(fp.into()),
            ..manual(Some(FCAST_PORT), Some(p))
        };
        let good = crate::devices::tests::FP;
        for bad in [
            fcast("ab:cd:ef", Protocol::Fcast),
            fcast(good, Protocol::Cast),
        ] {
            let r = target(&bad).await;
            assert!(
                matches!(&r, Err(Error::InvalidArgument(t)) if t.contains("stored fingerprint")),
                "{r:?}"
            );
        }
        let t = target(&fcast(good, Protocol::Fcast)).await?;
        assert_eq!(t.txt.get("fp").map(String::as_str), Some(good));
        Ok(())
    }

    /// A host name that resolves only to loopback is refused. A typed 127.0.0.1 stays allowed.
    #[tokio::test]
    async fn host_name_needs_a_lan_address() {
        let by_name = Device {
            addresses: vec![],
            host: Some("localhost".into()),
            ..manual(Some(CAST_PORT), Some(Protocol::Cast))
        };
        let r = target(&by_name).await;
        assert!(
            matches!(&r, Err(Error::InvalidArgument(t)) if t.contains("no LAN address")),
            "{r:?}"
        );
        assert!(
            target(&manual(Some(CAST_PORT), Some(Protocol::Cast)))
                .await
                .is_ok()
        );
        assert!(
            lan_address(IpAddr::from([192, 168, 1, 2]))
                && lan_address(IpAddr::from([169, 254, 0, 1]))
        );
        assert!(lan_address(
            "fd00::1".parse().unwrap_or(IpAddr::from([0u8; 4]))
        ));
        assert!(
            !lan_address(IpAddr::from([8, 8, 8, 8])) && !lan_address(IpAddr::from([127, 0, 0, 1]))
        );
    }

    /// A closed port: nothing listens on port 1 of 127.0.0.1, so a connect to it is refused, also for root. No test
    /// binds it.
    pub(crate) const CLOSED: u16 = 1;

    #[tokio::test]
    async fn manual_device_without_protocol() -> Result<(), Box<dyn std::error::Error>> {
        let t = target(&manual(Some(CAST_PORT), None)).await?;
        assert_eq!((t.protocol, t.addr.port()), (Protocol::Cast, CAST_PORT));
        let t = target(&manual(Some(FCAST_PORT), None)).await?;
        assert_eq!(t.protocol, Protocol::Fcast);
        let t = target(&manual(None, Some(Protocol::Fcast))).await?;
        assert_eq!(t.addr.port(), FCAST_PORT);
        assert!(matches!(
            target(&manual(Some(9000), None)).await,
            Err(Error::InvalidArgument(_))
        ));
        // The probe on free ports of localhost: fixed ports collide with other test runs on the host.
        let ip = IpAddr::from([127, 0, 0, 1]);
        let cast = std::net::TcpListener::bind((ip, 0))?;
        let fcast = std::net::TcpListener::bind((ip, 0))?;
        let ports = [cast.local_addr()?.port(), fcast.local_addr()?.port()];
        assert_eq!(
            probe(ip, ports).await,
            Some((Protocol::Cast, ports[0])),
            "Cast wins when both answer"
        );
        // A closed port is CLOSED, not a dropped listener: a parallel test can bind a freed port at once.
        assert_eq!(
            probe(ip, [CLOSED, ports[1]]).await,
            Some((Protocol::Fcast, ports[1]))
        );
        assert_eq!(probe(ip, [CLOSED, CLOSED]).await, None);
        Ok(())
    }
}

/// The daemon end to end on a private bus, with the fake Cast receiver as a manual device on localhost.
#[cfg(all(test, feature = "it"))]
mod it {
    use super::*;
    use crate::dbus_api::it::{futures_next, private_bus};
    use crate::sessions::it::{accept, expect, load, media};
    use fake_cast::{FakeCast, media_status};
    use sjurygg_dbus::zbus;
    use sjurygg_dbus::{Daemon1Proxy, Session1Proxy};

    type R = Result<(), Box<dyn std::error::Error>>;
    const WAIT: Duration = Duration::from_secs(10);

    /// The real `serve` and `run` on a private bus.
    struct Daemon {
        _bus: crate::dbus_api::it::Bus,
        _conn: zbus::Connection,
        dir: tempfile::TempDir,
        client: zbus::Connection,
        p: Daemon1Proxy<'static>,
        shared: Arc<Shared>,
    }

    async fn daemon() -> Result<Daemon, Box<dyn std::error::Error>> {
        let bus = private_bus()?;
        let dir = tempfile::tempdir()?;
        let shared = Shared::new(crate::settings::Store::load(
            dir.path().join("settings.toml"),
        ));
        let (tx, rx) = mpsc::channel(16);
        let desktop = Desktop {
            mpris: Some(crate::bus::Bus::Address(bus.address.clone())),
            inhibit: None,
            notify: None,
        };
        tokio::spawn(run(rx, shared.clone(), Http::new(0), desktop));
        let conn = crate::dbus_api::serve(
            zbus::connection::Builder::address(bus.address.as_str()),
            shared.clone(),
            tx,
        )
        .await?;
        let client = zbus::connection::Builder::address(bus.address.as_str())
            .build()
            .await?;
        let p = Daemon1Proxy::new(&client).await?;
        Ok(Daemon {
            _bus: bus,
            _conn: conn,
            dir,
            client,
            p,
            shared,
        })
    }

    /// IT-NET-010: a `FetchBlocked` gets "firewalld" and the zone from the fake firewalld, and the session stores
    /// the zone for its `OpenFirewallPort`.
    #[tokio::test]
    async fn it_net_010_fetch_blocked_gets_the_zone() -> R {
        use crate::system::it::{fake, session_conf_bus};
        let bus = session_conf_bus()?;
        let dir = tempfile::tempdir()?;
        let fw = Arc::new(crate::system::Firewall::new(
            crate::bus::Bus::Address(bus.address.clone()),
            &dir.path().join("no-flatpak-info"),
            47800,
        ));
        let state = std::sync::Arc::<std::sync::Mutex<crate::system::it::State>>::default();
        let _fake = fake(&bus.address, state.clone()).await?;

        // The sender stays: a closed watch ends the bridge.
        let (_keep, st) = watch::channel(SessionState {
            state: State::Playing,
            end: None,
            queue: vec![],
            current: None,
            position: 0.0,
            duration: None,
            error: None,
            inhibit: false,
            transcode: false,
            text_tracks: vec![],
        });
        let (e_tx, e_rx) = mpsc::channel(1);
        let (status_tx, _status) = watch::channel(SessionStatus::default());
        let (out_tx, mut out) = mpsc::channel(1);
        let zone = crate::dbus_api::FirewallZone::default();
        tokio::spawn(bridge(st, e_rx, status_tx, out_tx, Some(fw), zone.clone()));
        // An address of no interface here: the default zone of the fake.
        e_tx.send(ErrorInfo {
            kind: SessionError::FetchBlocked,
            item: None,
            reason: "192.0.2.1:47800".into(),
        })
        .await?;
        let signal = tokio::time::timeout(WAIT, out.recv())
            .await?
            .ok_or("no signal")?;
        assert_eq!(
            signal,
            (
                "FetchBlocked".to_owned(),
                vec![
                    "47800".to_owned(),
                    "firewalld".to_owned(),
                    "public".to_owned()
                ]
            )
        );
        assert_eq!(crate::dbus_api::lock(&zone).as_deref(), Some("public"));
        Ok(())
    }

    async fn session(
        client: &zbus::Connection,
        path: &str,
    ) -> zbus::Result<Session1Proxy<'static>> {
        Session1Proxy::builder(client)
            .path(path.to_owned())
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
    }

    async fn wait_state(s: &Session1Proxy<'_>, want: &str) -> R {
        let r = tokio::time::timeout(WAIT, async {
            while s.state().await.ok().as_deref() != Some(want) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        r.await.map_err(|_| format!("no state {want}"))?;
        Ok(())
    }

    /// A Cast that waits behind a Stop is not lost in the teardown of the old session. It starts a new
    /// session, and its LOAD reaches the device. REQ-UI-020: the new session has the MPRIS player of the device.
    /// `mpris::it::it_ui_020_new_player_takes_the_name` makes the overlap of the two players certain.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_cst_021_cast_right_after_stop_starts_a_new_session() -> R {
        let d = daemon().await?;
        let fake = FakeCast::start().await?;
        let id =
            d.p.add_device(&format!("cast://127.0.0.1:{}", fake.addr()?.port()))
                .await?;
        let files = media(d.dir.path(), &["a.mp4"])?;
        let uri = format!("file://{}", files[0].display());
        let path = d.p.cast(&[&uri], &id, "ask").await?;
        let s = session(&d.client, path.as_str()).await?;
        let mut peer = accept(&fake).await?;
        let (m, _, _, _) = load(&mut peer).await?;
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        wait_state(&s, "playing").await?;

        // The session waits for the PAUSE answer, so Stop and the Cast both wait in its command queue.
        s.pause().await?;
        let pause = expect(&mut peer, "PAUSE").await?;
        s.stop().await?;
        let again = tokio::spawn({
            let p = d.p.clone();
            let id = id.clone();
            async move { p.cast(&[&uri], &id, "append").await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        peer.reply(&pause, media_status(1, "PAUSED", None)).await?;
        let m = expect(&mut peer, "STOP").await?;
        peer.reply(&m, media_status(1, "IDLE", Some("CANCELLED")))
            .await?;
        peer.expect_app_stop().await?;
        let path2 = tokio::time::timeout(WAIT, again).await???;
        assert_ne!(path2, path, "a new session");
        let mut peer = accept(&fake).await?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "a.mp4");
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        wait_state(&session(&d.client, path2.as_str()).await?, "playing").await?;
        let start = std::time::Instant::now();
        while playerctl(&d._bus.address, &["status"])? != "Playing" {
            assert!(
                start.elapsed() < WAIT,
                "no MPRIS player for the new session"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(playerctl(&d._bus.address, &["-l"])?.lines().count(), 1);
        Ok(())
    }

    /// REQ-DSC-012: a running session does not take a Cast after the fingerprint of its device changed. The same
    /// device with the same pin can append.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_dsc_012_changed_pin_does_not_append() -> R {
        let dir = tempfile::tempdir()?;
        let shared = Shared::new(crate::settings::Store::load(
            dir.path().join("settings.toml"),
        ));
        let (tx, rx) = mpsc::channel(4);
        tokio::spawn(run(rx, shared, Http::new(0), Desktop::default()));
        let fake = FakeCast::start().await?;
        let addr = fake.addr()?;
        let files = media(dir.path(), &["a.mp4"])?;
        let device = Device {
            id: "manual:tv".into(),
            name: "TV".into(),
            protocol: Some(Protocol::Cast),
            addresses: vec![addr.ip()],
            host: None,
            port: Some(addr.port()),
            fingerprint: None,
            manual: true,
            instance: None,
        };
        let cast = async |device: Device| {
            let (reply, answer) = tokio::sync::oneshot::channel();
            let cmd = ManagerCommand::Cast {
                device,
                files: vec![QueueItem {
                    path: files[0].clone(),
                    web: None,
                    title: "a.mp4".into(),
                }],
                skipped: 0,
                mode: sessions::CastMode::Append,
                reply,
            };
            tx.send(cmd).await.map_err(|_| "manager gone")?;
            Ok::<_, Box<dyn std::error::Error>>(tokio::time::timeout(WAIT, answer).await??)
        };
        let first = cast(device.clone()).await?.map_err(|e| e.to_string())?;
        let _peer = accept(&fake).await?;
        let same = cast(device.clone()).await?.map_err(|e| e.to_string())?;
        assert_eq!(same.id, first.id, "the control: the same pin appends");
        let pinned = Device {
            fingerprint: Some(crate::devices::tests::FP.into()),
            ..device.clone()
        };
        let r = cast(pinned).await?;
        assert!(
            matches!(&r, Err(Error::InvalidArgument(m)) if m.contains("fingerprint of TV changed")),
            "{r:?}"
        );
        // A discovered device: a session without TLS does not take a new `fp` either.
        let discovered = Device {
            id: "fcast:Other".into(),
            manual: false,
            ..device
        };
        let first = cast(discovered.clone()).await?.map_err(|e| e.to_string())?;
        let _peer = accept(&fake).await?;
        let r = cast(Device {
            fingerprint: Some(crate::devices::tests::FP.into()),
            ..discovered
        })
        .await?;
        assert!(
            matches!(&r, Err(Error::InvalidArgument(m)) if m.contains("fingerprint of TV changed")),
            "{r:?} {}",
            first.id
        );
        Ok(())
    }

    /// A session of a discovered device that went through TLS takes an append after a new `fp` in mDNS.
    /// A manual device with a link pin, and a session without TLS, do not.
    #[test]
    fn dsc_012_tls_session_of_a_discovered_device_takes_a_new_fp() {
        const FP2: &str = "BAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAE=";
        let fp = crate::devices::tests::FP;
        let d = |manual: bool, fp: Option<&str>| Device {
            id: "x".into(),
            name: "TV".into(),
            protocol: Some(Protocol::Fcast),
            addresses: vec![],
            host: None,
            port: None,
            fingerprint: fp.map(Into::into),
            manual,
            instance: None,
        };
        assert!(
            takes_append(&d(false, Some(FP2)), Some(fp)),
            "discovered, TLS"
        );
        assert!(
            takes_append(&d(false, None), Some(fp)),
            "discovered, TLS, no fp now"
        );
        assert!(
            !takes_append(&d(false, Some(FP2)), None),
            "discovered, no TLS"
        );
        assert!(!takes_append(&d(true, Some(FP2)), Some(fp)), "link pin");
        assert!(!takes_append(&d(true, Some(fp)), None), "new link pin");
        assert!(takes_append(&d(true, Some(fp)), Some(fp)), "the same pin");
        assert!(takes_append(&d(false, None), None), "no fp");
    }

    /// REQ-CST-001, REQ-CST-020, REQ-CST-021, REQ-FMI-004: cast a folder, Next, Stop, through D-Bus.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_cst_001_cast_next_stop_end_to_end() -> R {
        let d = daemon().await?;
        let (dir, client, p) = (&d.dir, &d.client, &d.p);
        let fake = FakeCast::start().await?;
        let id = p
            .add_device(&format!("cast://127.0.0.1:{}", fake.addr()?.port()))
            .await?;
        let m = dir.path().join("m");
        std::fs::create_dir(&m)?;
        let files = media(&m, &["ep2.mp4", "ep10.mp4"])?;
        std::fs::write(m.join("notes.txt"), b"x")?;
        // The folder gives ep2 then ep10, not the text file.
        let folder = format!("file://{}", m.display());
        let path = p.cast(&[&folder], &id, "ask").await?;
        let s = session(client, path.as_str()).await?;
        assert_eq!(s.device().await?, id);

        let mut peer = accept(&fake).await?;
        let (m, title, url, _) = load(&mut peer).await?;
        assert_eq!(title, "ep2.mp4");
        let (code, _, body) =
            crate::http::tests::get(IpAddr::from([127, 0, 0, 1]), &url, "").await?;
        assert_eq!(
            (code, body.len() as u64),
            (200, std::fs::metadata(&files[0])?.len())
        );
        peer.reply(&m, media_status(1, "PLAYING", None)).await?;
        wait_state(&s, "playing").await?;
        assert_eq!(s.queue().await?, ["ep2.mp4", "ep10.mp4"]);
        assert!(p.list_devices().await?[0].playing);
        // REQ-UI-020: the session has its MPRIS player.
        let players = playerctl(&d._bus.address, &["-l"])?;
        assert!(
            players.starts_with("io.github.wireless_cable.Sjurygg.manual_"),
            "{players}"
        );
        assert_eq!(playerctl(&d._bus.address, &["status"])?, "Playing");

        // A second cast to the device gives the same session.
        let again = p.cast(&[&folder], &id, "append").await?;
        assert_eq!(again, path);

        s.next().await?;
        let (m, title, _, _) = load(&mut peer).await?;
        assert_eq!(title, "ep10.mp4");
        peer.reply(&m, media_status(2, "PLAYING", None)).await?;

        let mut changed = p.receive_devices_changed().await?;
        s.stop().await?;
        let m = expect(&mut peer, "STOP").await?;
        peer.reply(&m, media_status(2, "IDLE", Some("CANCELLED")))
            .await?;
        peer.expect_app_stop().await?;
        tokio::time::timeout(WAIT, futures_next(&mut changed)).await?;
        assert!(!p.list_devices().await?[0].playing);
        assert!(s.state().await.is_err(), "the session object is gone");
        let mut players = "?".to_owned();
        for _ in 0..50 {
            players = playerctl(&d._bus.address, &["-l"])?;
            if players.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(players, "", "the player goes with the session");
        Ok(())
    }

    /// IT-WEB-050: `CastYouTube` checks its arguments, refuses an FCast device with `Unsupported`, gives
    /// `YouTubeUnavailable` when the fake `youtube.com` refuses, and else returns the session when the YouTube app
    /// plays.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_web_050_cast_youtube() -> R {
        use sjurygg_dbus::Error as E;
        use std::collections::HashMap;
        use zbus::zvariant::Variant;
        let d = daemon().await?;
        let p = &d.p;
        let none = HashMap::<&str, Variant<'_>>::new;
        let fcast = p.add_device("fcast://127.0.0.1:46899").await?;
        let r = p.cast_youtube("dQw4w9WgXcQ", none(), &fcast, "ask").await;
        assert!(matches!(r, Err(E::Unsupported(_))), "{r:?}");
        let r = p.cast_youtube("dQw4w9WgXc", none(), &fcast, "ask").await;
        assert!(matches!(r, Err(E::InvalidArgument(_))), "{r:?}");
        let bad = HashMap::from([("page_url", Variant::from("https://a.b/"))]);
        let r = p.cast_youtube("dQw4w9WgXcQ", bad, &fcast, "ask").await;
        assert!(matches!(r, Err(E::InvalidArgument(_))), "{r:?}");
        let r = p.cast_youtube("dQw4w9WgXcQ", none(), &fcast, "later").await;
        assert!(matches!(r, Err(E::InvalidArgument(_))), "{r:?}");

        // A device without the YouTube app: the call gives Unsupported, also with mode ask.
        let fake = FakeCast::start().await?;
        let id = p
            .add_device(&format!("cast://127.0.0.1:{}", fake.addr()?.port()))
            .await?;
        let call = p.cast_youtube("dQw4w9WgXcQ", none(), &id, "ask");
        let device = async {
            let mut peer = accept(&fake).await?;
            expect(&mut peer, "CLOSE").await?;
            let m = expect(&mut peer, "LAUNCH").await?;
            let refused = serde_json::json!({"type": "LAUNCH_ERROR", "reason": "NOT_FOUND"});
            peer.reply(&m, refused).await?;
            Ok::<_, std::io::Error>(peer)
        };
        let (r, peer) = tokio::join!(call, device);
        let _peer = peer?;
        assert!(
            matches!(&r, Err(E::Unsupported(t)) if t.contains("NOT_FOUND")),
            "{r:?}"
        );
        p.remove_device(&id).await?;

        for refuse in [true, false] {
            // The happy case refuses the second bind: the replace below with the same video.
            let (web, lounge) =
                crate::youtube::tests::fake_lounge_from(if refuse { 0 } else { 1 }).await?;
            *lock(&d.shared.lounge) = Some(Arc::new(lounge));
            let fake = FakeCast::start().await?;
            let id = p
                .add_device(&format!("cast://127.0.0.1:{}", fake.addr()?.port()))
                .await?;
            let opts = HashMap::from([
                ("title", Variant::from("Song")),
                ("start", Variant::from(30.0)),
            ]);
            let call = p.cast_youtube("dQw4w9WgXcQ", opts, &id, "ask");
            let device = async {
                let mut peer = accept(&fake).await?;
                peer.youtube_launch("screen-1").await?;
                if !refuse {
                    peer.send(
                        castv2::NS_MEDIA,
                        fake_cast::YT_TRANSPORT_ID,
                        "*",
                        media_status(1, "PLAYING", None),
                    )
                    .await?;
                }
                Ok::<_, std::io::Error>(peer)
            };
            let (r, peer) = tokio::join!(call, device);
            let mut peer = peer?;
            if refuse {
                assert!(
                    matches!(&r, Err(E::YouTubeUnavailable(t)) if t == crate::youtube::UNAVAILABLE),
                    "{r:?}"
                );
                assert!(!format!("{r:?}").contains("tok-secret"));
                assert_eq!(web.heads().len(), 2);
            } else {
                let s = session(&d.client, r?.as_str()).await?;
                wait_state(&s, "playing").await?;
                assert_eq!(s.queue().await?, ["Song"]);
                assert!(web.heads()[2].contains("req0_currentTime=30&"));
                // The same video again with replace, on the session that plays it: the call sees the new item
                // fail, also with the same video ID.
                let call = p.cast_youtube("dQw4w9WgXcQ", none(), &id, "replace");
                let device = async {
                    let m = expect(&mut peer, "getMdxSessionStatus").await?;
                    let answer = serde_json::json!({"type": "mdxSessionStatus", "data": {"screenId": "screen-1"}});
                    peer.send(
                        castv2::NS_MDX,
                        fake_cast::YT_TRANSPORT_ID,
                        &m.source,
                        answer,
                    )
                    .await
                };
                let (r, sent) = tokio::join!(call, device);
                sent?;
                assert!(matches!(&r, Err(E::YouTubeUnavailable(_))), "{r:?}");
            }
            p.remove_device(&id).await?;
        }
        Ok(())
    }

    fn playerctl(addr: &str, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
        let out = std::process::Command::new("playerctl")
            .env("DBUS_SESSION_BUS_ADDRESS", addr)
            .args(args)
            .output()?;
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    }
}
