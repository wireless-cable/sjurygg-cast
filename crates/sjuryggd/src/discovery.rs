//! mDNS browse for `_googlecast._tcp` and `_fcast._tcp` (REQ-DSC-001, REQ-DSC-002). Data from the LAN is untrusted
//! (trust boundary B3): names and IDs are sanitised in `devices`.
//!
//! FCast uses the SDK browser. The SDK browses `_googlecast._tcp` only with its feature `chromecast`, which sjurygg
//! does not use (REQ-ARC-004). So Google Cast uses `mdns-sd`, the crate that the SDK browser is built on.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;

use fcast_sender_sdk::DeviceDiscovererEventHandler;
use fcast_sender_sdk::device::DeviceInfo;
use sjurygg_core::device::sanitize_name;
use sjurygg_core::settings::Protocol;
use tokio::sync::mpsc::Sender;

use crate::devices::{Device, make_id};

#[derive(Debug, PartialEq)]
pub enum Event {
    Up(Device),
    Down(String),
}

const CAST_SERVICE: &str = "_googlecast._tcp.local.";

/// The events that wait for the registry. When the queue is full, the browsers drop events.
/// ponytail: a dropped `Down` keeps a device in the list until its next announce or a restart.
pub const QUEUE: usize = 1024;

/// Most mDNS names that the Google Cast browser keeps for the removal event. Above it, a new name gets no `Down`.
const MAX_NAMES: usize = 4 * crate::devices::MAX_DISCOVERED;

/// Keeps the browsers alive. Drop it to stop discovery.
pub struct Discovery {
    _cast: Option<mdns_sd::ServiceDaemon>,
    /// Without discovery: the sender stays, so the daemon does not stop for "discovery stopped".
    _tx: Option<Sender<Event>>,
}

/// Starts both browsers. Events go to `tx`. With `SJURYGG_NO_DISCOVERY=1` in the environment, no browser starts
/// (no socket on 0.0.0.0, so no firewall prompt in a Windows test run). Added devices still work.
pub fn start(tx: Sender<Event>) -> Result<Discovery, String> {
    start_with(
        tx,
        std::env::var_os("SJURYGG_NO_DISCOVERY").is_some_and(|v| v == "1"),
    )
}

fn start_with(tx: Sender<Event>, off: bool) -> Result<Discovery, String> {
    if off {
        tracing::info!("discovery is off (SJURYGG_NO_DISCOVERY=1)");
        return Ok(Discovery {
            _cast: None,
            _tx: Some(tx),
        });
    }
    // REQ-ARC-004: the one context of the daemon.
    crate::backend::fcast_context()?.start_discovery(Arc::new(FcastHandler(tx.clone())));
    let cast = mdns_sd::ServiceDaemon::new().map_err(|e| format!("mDNS: {e}"))?;
    let rx = cast
        .browse(CAST_SERVICE)
        .map_err(|e| format!("mDNS browse: {e}"))?;
    tokio::spawn(async move {
        // mDNS full name to device ID, for the removal event.
        let mut ids: HashMap<String, String> = HashMap::new();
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
                    if ids.len() < MAX_NAMES || ids.contains_key(&s.fullname) {
                        ids.insert(s.fullname.clone(), d.id.clone());
                    }
                    let _ = tx.try_send(Event::Up(d));
                }
                mdns_sd::ServiceEvent::ServiceRemoved(_, fullname) => {
                    if let Some(id) = ids.remove(&fullname) {
                        let _ = tx.try_send(Event::Down(id));
                    }
                }
                _ => {}
            }
        }
    });
    Ok(Discovery {
        _cast: Some(cast),
        _tx: None,
    })
}

/// A Google Cast device from its mDNS data. The ID is the `id` TXT value, else the mDNS full name. The name is the
/// `fn` TXT value, else the instance name. An `fn` value that is empty after sanitising counts as missing.
fn cast_device(
    fullname: &str,
    friendly: Option<&str>,
    id: Option<&str>,
    addresses: Vec<IpAddr>,
    port: u16,
) -> Device {
    let instance = fullname
        .strip_suffix(&format!(".{CAST_SERVICE}"))
        .unwrap_or(fullname);
    Device {
        id: make_id("cast", id.filter(|i| !i.is_empty()).unwrap_or(fullname)),
        name: friendly
            .map(sanitize_name)
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| sanitize_name(instance)),
        protocol: Some(Protocol::Cast),
        addresses,
        host: None,
        port: Some(port),
        fingerprint: None,
        manual: false,
    }
}

/// An FCast device from the SDK. Keeps the `fp` TXT value (ARCHITECTURE.md §3.5).
fn fcast_device(info: DeviceInfo) -> Device {
    Device {
        id: make_id("fcast", &info.name),
        name: sanitize_name(&info.name),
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
    }
}

struct FcastHandler(Sender<Event>);

impl DeviceDiscovererEventHandler for FcastHandler {
    fn device_available(&self, info: DeviceInfo) {
        let _ = self.0.try_send(Event::Up(fcast_device(info)));
    }
    fn device_removed(&self, name: String) {
        let _ = self.0.try_send(Event::Down(make_id("fcast", &name)));
    }
    fn device_changed(&self, info: DeviceInfo) {
        let _ = self.0.try_send(Event::Up(fcast_device(info)));
    }
}

#[cfg(test)]
mod tests {
    /// SJURYGG_NO_DISCOVERY=1: no browser, and the channel stays open (the daemon goes on).
    #[tokio::test]
    async fn discovery_can_be_off() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(super::QUEUE);
        let d = super::start_with(tx, true);
        assert!(d.as_ref().is_ok_and(|d| d._cast.is_none()));
        assert_eq!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        );
        drop(d);
        assert_eq!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
        );
    }

    use super::*;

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
        let h = FcastHandler(tx);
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
        assert_eq!(rx.try_recv().ok(), Some(Event::Down("fcast:Desk".into())));
    }
}
