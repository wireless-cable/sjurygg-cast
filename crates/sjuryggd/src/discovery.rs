//! mDNS browse for `_googlecast._tcp` and `_fcast._tcp` (REQ-DSC-001, REQ-DSC-002). Data from the LAN is untrusted
//! (trust boundary B3): names and IDs are sanitised in `devices`.
//!
//! FCast uses the SDK browser. The SDK browses `_googlecast._tcp` only with its feature `chromecast`, which sjurygg
//! does not use (REQ-ARC-004). So Google Cast uses `mdns-sd`, the crate that the SDK browser is built on.

use std::net::IpAddr;
use std::sync::Arc;

use fcast_sender_sdk::DeviceDiscovererEventHandler;
use fcast_sender_sdk::device::DeviceInfo;
use sjurygg_core::device::sanitize_name;
use sjurygg_core::settings::Protocol;
use tokio::sync::mpsc::Sender;

use crate::devices::{Device, instance, make_id};

#[derive(Debug, PartialEq)]
pub enum Event {
    Up(Device),
    /// The mDNS instance that went ([`instance`]).
    Down(String),
}

const CAST_SERVICE: &str = "_googlecast._tcp.local.";

/// The events that wait for the registry. When the queue is full, the browsers drop events.
/// ponytail: a dropped `Down` keeps a device in the list until its next announce or a restart.
pub const QUEUE: usize = 1024;

/// The time before a browser that ended starts again.
const RESTART: std::time::Duration = std::time::Duration::from_secs(30);

/// Starts both browsers. Events go to `tx`. With `SJURYGG_NO_DISCOVERY=1` in the environment, no browser starts
/// (no socket on 0.0.0.0, so no firewall prompt in a Windows test run). Added devices still work.
pub fn start(tx: Sender<Event>) -> Result<(), String> {
    start_with(
        tx,
        std::env::var_os("SJURYGG_NO_DISCOVERY").is_some_and(|v| v == "1"),
    )
}

fn start_with(tx: Sender<Event>, off: bool) -> Result<(), String> {
    if off {
        tracing::info!("discovery is off (SJURYGG_NO_DISCOVERY=1)");
        return Ok(());
    }
    // REQ-ARC-004: the one context of the daemon.
    let fcast = crate::backend::fcast_context()?;
    let events = tx.clone();
    tokio::spawn(keep_browsing("FCast", move || {
        // The SDK drops the handler when its browser ends.
        let (_alive, ended) = tokio::sync::oneshot::channel();
        let tx = events.clone();
        fcast.start_discovery(Arc::new(FcastHandler { tx, _alive }));
        async {
            let _ = ended.await;
        }
    }));
    let mut first = Some(cast_browser()?);
    tokio::spawn(keep_browsing("Google Cast", move || {
        browse_cast(tx.clone(), first.take().map_or_else(cast_browser, Ok))
    }));
    Ok(())
}

/// Runs `browse` again each time it ends. The thread of `mdns-sd` 0.20.3 panics on a truncated HINFO record, so one
/// packet from the LAN ends both browsers. The wait limits the restarts and the log lines when such packets go on.
/// ponytail: a device that leaves in the wait stays in the list until the daemon stops. The restart can go when the
/// SDK uses `mdns-sd` 0.21.2 or later, which has no such panic.
async fn keep_browsing<F: Future<Output = ()>>(service: &str, mut browse: impl FnMut() -> F) {
    loop {
        browse().await;
        tracing::warn!(
            "the {service} discovery stopped: it starts again in {} s",
            RESTART.as_secs()
        );
        tokio::time::sleep(RESTART).await;
    }
}

type CastBrowser = (
    mdns_sd::ServiceDaemon,
    mdns_sd::Receiver<mdns_sd::ServiceEvent>,
);

fn cast_browser() -> Result<CastBrowser, String> {
    let cast = mdns_sd::ServiceDaemon::new().map_err(|e| format!("mDNS: {e}"))?;
    let rx = cast.browse(CAST_SERVICE).map_err(|e| {
        // The thread and its sockets do not end with the handle.
        let _ = cast.shutdown();
        format!("mDNS browse: {e}")
    })?;
    Ok((cast, rx))
}

/// Sends the events of `browser` to `tx`. Returns when the browser ends.
async fn browse_cast(tx: Sender<Event>, browser: Result<CastBrowser, String>) {
    let (_cast, rx) = match browser {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!("{e}");
            return;
        }
    };
    while let Ok(ev) = rx.recv_async().await {
        match ev {
            mdns_sd::ServiceEvent::ServiceResolved(s) => {
                let addrs = s.addresses.iter().map(|a| a.to_ip_addr()).collect();
                let d = cast_device(
                    &s.fullname,
                    s.get_property_val_str("fn"),
                    s.get_property_val_str("id"),
                    addrs,
                    s.port,
                );
                let _ = tx.try_send(Event::Up(d));
            }
            mdns_sd::ServiceEvent::ServiceRemoved(_, fullname) => {
                let _ = tx.try_send(Event::Down(instance("cast", &fullname)));
            }
            _ => {}
        }
    }
}

/// A Google Cast device from its mDNS data. The ID is the `id` TXT value, else the mDNS full name. The name is the
/// `fn` TXT value, else the instance name, else the protocol. An `fn` value that is empty after sanitising counts as missing.
fn cast_device(
    fullname: &str,
    friendly: Option<&str>,
    id: Option<&str>,
    addresses: Vec<IpAddr>,
    port: u16,
) -> Device {
    let label = fullname
        .strip_suffix(&format!(".{CAST_SERVICE}"))
        .unwrap_or(fullname);
    Device {
        id: make_id("cast", id.filter(|i| !i.is_empty()).unwrap_or(fullname)),
        name: friendly
            .map(sanitize_name)
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| name_or(label, "Google Cast")),
        protocol: Some(Protocol::Cast),
        addresses,
        host: None,
        port: Some(port),
        fingerprint: None,
        manual: false,
        instance: Some(instance("cast", fullname)),
    }
}

/// The cleaned name, or `protocol` when nothing visible is left: each row in a list needs a name.
fn name_or(raw: &str, protocol: &str) -> String {
    let name = sanitize_name(raw);
    if name.is_empty() {
        protocol.into()
    } else {
        name
    }
}

/// An FCast device from the SDK. Keeps the `fp` TXT value (ARCHITECTURE.md §3.5).
fn fcast_device(info: DeviceInfo) -> Device {
    Device {
        id: make_id("fcast", &info.name),
        name: name_or(&info.name, "FCast"),
        protocol: Some(Protocol::Fcast),
        addresses: info.addresses.iter().map(Into::into).collect(),
        host: None,
        port: Some(info.port),
        fingerprint: info
            .txt_records
            .get("fp")
            .filter(|f| crate::devices::valid_fingerprint(f))
            .cloned(),
        manual: false,
        instance: Some(instance("fcast", &info.name)),
    }
}

struct FcastHandler {
    tx: Sender<Event>,
    /// Closes its channel when the SDK drops the handler.
    _alive: tokio::sync::oneshot::Sender<()>,
}

impl DeviceDiscovererEventHandler for FcastHandler {
    fn device_available(&self, info: DeviceInfo) {
        let _ = self.tx.try_send(Event::Up(fcast_device(info)));
    }
    fn device_removed(&self, name: String) {
        let _ = self.tx.try_send(Event::Down(instance("fcast", &name)));
    }
    fn device_changed(&self, info: DeviceInfo) {
        let _ = self.tx.try_send(Event::Up(fcast_device(info)));
    }
}

#[cfg(test)]
mod tests {
    /// SJURYGG_NO_DISCOVERY=1: no browser has a sender.
    #[tokio::test]
    async fn discovery_can_be_off() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(super::QUEUE);
        assert_eq!(super::start_with(tx, true), Ok(()));
        assert_eq!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
        );
    }

    use super::*;
    use std::collections::HashMap;

    /// B3: a browser that ends (a panic of its thread) starts again each time, at most once in [`RESTART`].
    #[tokio::test(start_paused = true)]
    async fn a_browser_that_ends_starts_again() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let run = tokio::spawn(keep_browsing("test", move || {
            let tx = tx.clone();
            async move {
                let _ = tx.send(tokio::time::Instant::now()).await;
            }
        }));
        let mut last = rx.recv().await;
        assert!(last.is_some());
        for n in 1..4 {
            let next = rx.recv().await;
            let gap = next.zip(last).map(|(n, l)| n - l);
            assert!(gap.is_some_and(|g| g >= RESTART), "start {n}: {gap:?}");
            last = next;
        }
        run.abort();
    }

    /// B3: two Google Cast instances with one `id` TXT value are two devices.
    #[test]
    fn two_cast_instances_with_one_id_are_two_devices() {
        let d = |name: &str, last: u8| {
            let addr = IpAddr::from([172, 20, 0, last]);
            cast_device(
                &format!("{name}.{CAST_SERVICE}"),
                Some("TV"),
                Some("abc"),
                vec![addr],
                8009,
            )
        };
        let mut r = crate::devices::Registry::default();
        assert!(r.upsert(d("Chromecast-abc", 7)));
        assert!(r.upsert(d("fake", 66)));
        let first = |r: &crate::devices::Registry| r.get("cast:abc").and_then(|d| d.address(&[]));
        assert_eq!(first(&r), Some(IpAddr::from([172, 20, 0, 7])));
        assert_eq!(r.iter().count(), 2);
        assert!(r.remove_discovered(&instance("cast", &format!("fake.{CAST_SERVICE}"))));
        assert_eq!(first(&r), Some(IpAddr::from([172, 20, 0, 7])));
    }

    #[test]
    fn dsc_002_cast_port_from_srv_and_name_from_txt() {
        let lan = IpAddr::from([172, 20, 38, 80]);
        let d = cast_device(
            "Chromecast-abc._googlecast._tcp.local.",
            Some("Living Room\u{1b} TV"),
            Some("abc123"),
            vec![lan],
            32187,
        );
        assert_eq!(d.id, "cast:abc123");
        assert_eq!(d.name, "Living Room TV");
        assert_eq!(d.port, Some(32187));
        let d = cast_device("Group._googlecast._tcp.local.", None, None, vec![], 8009);
        assert_eq!(d.name, "Group");
        for empty in ["", "\u{1b}\u{200b}"] {
            let d = cast_device(
                "Group._googlecast._tcp.local.",
                Some(empty),
                None,
                vec![],
                8009,
            );
            assert_eq!(d.name, "Group", "{empty:?}");
        }
        assert_eq!(d.id, "cast:Group._googlecast._tcp.local.");
    }

    #[test]
    fn fcast_handler_keeps_fingerprint_and_removes_by_name() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(super::QUEUE);
        let (_alive, _ended) = tokio::sync::oneshot::channel();
        let h = FcastHandler { tx, _alive };
        let txt = HashMap::from([("fp".to_string(), crate::devices::tests::FP.to_string())]);
        let addr = fcast_sender_sdk::IpAddr::from(&IpAddr::from([172, 20, 0, 7]));
        h.device_available(DeviceInfo::fcast(
            "Desk\u{202e}".into(),
            vec![addr],
            46899,
            txt,
        ));
        h.device_removed("Desk\u{202e}".into());
        let Some(Event::Up(d)) = rx.try_recv().ok() else {
            panic!("no Up event");
        };
        assert_eq!((d.id.as_str(), d.name.as_str()), ("fcast:Desk", "Desk"));
        assert_eq!(d.fingerprint.as_deref(), Some(crate::devices::tests::FP));
        let bad = HashMap::from([("fp".to_string(), "AAAA".to_string())]);
        assert_eq!(
            fcast_device(DeviceInfo::fcast("X".into(), vec![], 1, bad)).fingerprint,
            None
        );
        assert_eq!(d.address(&[]), Some(IpAddr::from([172, 20, 0, 7])));
        let down = rx.try_recv().ok();
        assert_eq!(down, Some(Event::Down("fcast:Desk\u{202e}".into())));
        assert_eq!(d.instance.as_deref(), Some("fcast:Desk\u{202e}"));
    }

    #[test]
    fn b3_blank_name_shows_the_protocol() {
        for blank in ["", " \u{3000}", "\u{2800}\u{202e}"] {
            let f = fcast_device(DeviceInfo::fcast(blank.into(), vec![], 1, HashMap::new()));
            assert_eq!(f.name, "FCast");
            let full = format!("{blank}._googlecast._tcp.local.");
            let c = cast_device(&full, Some(blank), Some("id1"), vec![], 8009);
            assert_eq!(c.name, "Google Cast");
        }
    }
}
