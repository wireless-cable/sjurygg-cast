//! Device registry: discovered and manual devices (ARCHITECTURE.md §3.1, REQ-DSC-003, REQ-DSC-010, REQ-DSC-011).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::IpAddr;

use sjurygg_core::device::{
    LocalNet, MAX_NAME_CHARS, in_net, is_link_local, preferred_address, sanitize_name, strip,
};
use sjurygg_core::settings::{ManualDevice, Protocol};
use sjurygg_dbus::{DeviceRow, protocol_name};

/// A device that a session can cast to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// `cast:…`, `fcast:…` or `manual:…`. Free of control characters.
    pub id: String,
    /// Sanitised (trust boundary B3).
    pub name: String,
    /// `None` for a manual device that was added without a protocol. sjurygg does not find its protocol yet.
    pub protocol: Option<Protocol>,
    pub addresses: Vec<IpAddr>,
    /// The host name of a manual device that was added by name. The session resolves it.
    pub host: Option<String>,
    /// From the SRV record (REQ-DSC-002) or the manual entry.
    pub port: Option<u16>,
    /// The FCast certificate fingerprint: the `fp` TXT value of the latest announce, or the pin of the pairing link
    /// (ARCHITECTURE.md §3.5).
    pub fingerprint: Option<String>,
    pub manual: bool,
    /// The prefix and the raw mDNS instance name of a discovered device, from [`instance`]. Not cleaned: it stays in
    /// the registry.
    pub instance: Option<String>,
}

impl Device {
    /// The address to cast to (REQ-DSC-003). `lan`: from [`lan`].
    pub fn address(&self, lan: &[LocalNet]) -> Option<IpAddr> {
        preferred_address(&self.addresses, lan)
    }

    pub fn row(&self, playing: bool, lan: &[LocalNet]) -> DeviceRow {
        let mut addresses: Vec<String> = self.host.iter().cloned().collect();
        let first = self.address(lan);
        addresses.extend(first.iter().map(IpAddr::to_string));
        addresses.extend(
            self.addresses
                .iter()
                .filter(|a| Some(**a) != first)
                .map(IpAddr::to_string),
        );
        DeviceRow {
            id: self.id.clone(),
            name: self.name.clone(),
            protocol: protocol_name(self.protocol).to_string(),
            addresses,
            playing,
        }
    }
}

/// An ID from untrusted text: a prefix and the sanitised text.
pub fn make_id(prefix: &str, raw: &str) -> String {
    format!("{prefix}:{}", sanitize_name(raw))
}

/// The key of an mDNS instance: two raw names that give the same [`make_id`] are two instances.
pub fn instance(prefix: &str, raw: &str) -> String {
    format!("{prefix}:{raw}")
}

/// The ID number `n` for a device whose usual ID belongs to another mDNS instance: the usual ID and a hash of the raw
/// name, so it is the same at each start. Another `n` gives another hash.
fn own_id(id: &str, instance: &str, n: usize) -> String {
    // FNV-1a.
    let bytes = instance.bytes().chain(std::iter::repeat_n(b'~', n));
    let hash = bytes.fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    });
    format!("{id}~{hash:016x}")
}

/// The "new key" warning comes at most once in this time for each manual device. The other ones log at debug.
const WARN_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// Most discovered devices in the registry: an mDNS flood from the LAN cannot fill the memory
/// and the menus. Manual devices do not count. A home has far fewer.
pub const MAX_DISCOVERED: usize = 256;

/// Most addresses of a discovered device. A real device has a few: one IPv4 address, and some IPv6 addresses for each
/// network prefix.
const MAX_ADDRESSES: usize = 16;

#[derive(Debug, Default)]
pub struct Registry {
    devices: BTreeMap<String, Device>,
    /// The time of the last "new key" warning for each manual device ID. A LAN host can announce a new fingerprint
    /// in each packet, so the warning is limited by time, not by fingerprint value.
    fp_warned: HashMap<String, std::time::Instant>,
    /// Manual devices with a link or QR pin whose receiver announced another fingerprint in mDNS (REQ-DSC-011):
    /// probably the receiver has a new key. A cast that cannot connect then says so.
    key_changed: HashSet<String>,
}

/// The warning for an announced fingerprint that is not the link pin. It names the first 8 characters of each: a
/// prefix of a public key hash is not a secret, and it shows in the log what the device sends.
fn new_fp_text(id: &str, fp: &str, pin: &str) -> String {
    let short = |f: &str| f.chars().take(8).collect::<String>();
    format!(
        "the receiver of {id:?} announced a new fingerprint {}…; the pin {}… stays",
        short(fp),
        short(pin)
    )
}

impl Registry {
    pub fn get(&self, id: &str) -> Option<&Device> {
        self.devices.get(id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Device> {
        self.devices.values()
    }

    /// The receiver of the manual device `id` announced a fingerprint that is not its link pin.
    pub fn key_changed(&self, id: &str) -> bool {
        self.key_changed.contains(id)
    }

    /// Returns true when the manual device `id` got no "new key" warning in the last [`WARN_EVERY`] before `now`,
    /// and records `now`. Then the caller logs a warning; otherwise it logs at debug.
    fn first_fp_warning(&mut self, id: &str, now: std::time::Instant) -> bool {
        // The map has one entry for each manual device that announced another key: few, and set by the user.
        if self
            .fp_warned
            .get(id)
            .is_some_and(|&t| now.saturating_duration_since(t) < WARN_EVERY)
        {
            return false;
        }
        self.fp_warned.insert(id.to_owned(), now);
        true
    }

    /// Adds or updates a discovered device. Its fingerprint is the `fp` of this announce: sjurygg does not store it
    /// (REQ-DSC-011). A manual device with a link pin at the same address and port gets the "new key" mark when the
    /// `fp` is another one. Returns true when the list changed.
    ///
    /// A known device keeps its ID: another mDNS instance with the same ID gets an ID of its own ([`own_id`]) and
    /// keeps it until it goes, also when the first device goes earlier.
    pub fn upsert(&mut self, mut d: Device) -> bool {
        if let Some(fp) = &d.fingerprint {
            let pinned: Vec<(String, String)> = self
                .devices
                .values()
                .filter(|m| {
                    m.manual
                        && m.port == d.port
                        && m.addresses.iter().any(|a| d.addresses.contains(a))
                })
                .filter_map(|m| Some((m.id.clone(), m.fingerprint.clone()?)))
                .collect();
            for (id, pin) in pinned {
                if *fp == pin {
                    self.key_changed.remove(&id);
                    continue;
                }
                // ponytail: one entry for each manual device; an announce of the pin and a connect with it remove
                // it. A host on the LAN can announce a false `fp` for the address: the mark changes only the text.
                self.key_changed.insert(id.clone());
                let text = new_fp_text(&id, fp, &pin);
                if self.first_fp_warning(&id, std::time::Instant::now()) {
                    tracing::warn!("{text}");
                } else {
                    tracing::debug!("{text}");
                }
            }
        }
        if let Some(i) = &d.instance {
            // The usual ID, then the own ones. A LAN host can announce names that are the text of own IDs. There are
            // more IDs than discovered devices, so one is free.
            let ids = || {
                std::iter::once(d.id.clone())
                    .chain((0..MAX_DISCOVERED).map(|n| own_id(&d.id, i, n)))
            };
            let owner = |id: &String| self.devices.get(id).map(|m| &m.instance);
            let Some(id) = ids()
                .find(|id| owner(id) == Some(&d.instance))
                .or_else(|| ids().find(|id| owner(id).is_none()))
            else {
                return false;
            };
            d.id = id;
        }
        if self.devices.get(&d.id) == Some(&d) {
            return false;
        }
        // At the limit, a new discovered device is refused. A known device (also the device of a session) still
        // updates, and manual devices are not discovered.
        // ponytail: a flood before the TV announces keeps the TV out until fake announces end; the user can add the
        // TV by address (REQ-DSC-010).
        if !self.devices.contains_key(&d.id)
            && self.devices.values().filter(|m| !m.manual).count() >= MAX_DISCOVERED
        {
            static WARNED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                tracing::warn!(
                    "{MAX_DISCOVERED} discovered devices: sjurygg ignores new announces"
                );
            }
            return false;
        }
        self.devices.insert(d.id.clone(), d);
        true
    }

    /// Removes the discovered device of an mDNS instance ([`instance`]). Manual devices stay. Returns true when the
    /// list changed.
    pub fn remove_discovered(&mut self, instance: &str) -> bool {
        let before = self.devices.len();
        self.devices
            .retain(|_, d| d.manual || d.instance.as_deref() != Some(instance));
        self.devices.len() != before
    }

    /// A session connected with `fp`: the TLS handshake proved the key. When `fp` is the pin of `id`, the "new key"
    /// mark goes (the mark can come from another host on the LAN).
    pub fn key_proved(&mut self, id: &str, fp: &str) {
        if self.get(id).and_then(|d| d.fingerprint.as_deref()) == Some(fp) {
            self.key_changed.remove(id);
        }
    }

    /// Replaces the manual devices with the list from the settings. A "new key" mark stays only on a device that
    /// keeps its pin.
    pub fn set_manual(&mut self, list: &[ManualDevice]) {
        let old = std::mem::take(&mut self.devices);
        let mut marks = std::mem::take(&mut self.key_changed);
        self.devices = old
            .iter()
            .filter(|(_, d)| !d.manual)
            .map(|(k, d)| (k.clone(), d.clone()))
            .collect();
        for m in list {
            let d = from_manual(m);
            self.devices.insert(d.id.clone(), d);
        }
        marks.retain(|id| {
            let fp = |r: &BTreeMap<String, Device>| r.get(id).and_then(|d| d.fingerprint.clone());
            fp(&self.devices).is_some() && fp(&self.devices) == fp(&old)
        });
        self.key_changed = marks;
        let devices = &self.devices;
        self.fp_warned.retain(|id, _| devices.contains_key(id));
    }
}

pub const CAST_PORT: u16 = 8009;
pub const FCAST_PORT: u16 = 46899;

/// The ports that a manual device can use: its port, the port of its protocol, or both default ports.
fn ports(m: &ManualDevice) -> Vec<u16> {
    match (m.port, m.protocol) {
        (Some(p), _) => vec![p],
        (None, Some(Protocol::Cast)) => vec![CAST_PORT],
        (None, Some(Protocol::Fcast)) => vec![FCAST_PORT],
        (None, None) => vec![CAST_PORT, FCAST_PORT],
    }
}

/// The IP address of a manual device, with an IPv4-mapped IPv6 address as IPv4. `None` for a host name.
fn manual_ip(m: &ManualDevice) -> Option<IpAddr> {
    Some(m.address.parse::<IpAddr>().ok()?.to_canonical())
}

/// Two entries that can reach the same receiver: the same IP address (in any spelling) or host name, and a common
/// port.
/// ponytail: a host name and an IP address of one receiver do not match.
pub fn same_endpoint(a: &ManualDevice, b: &ManualDevice) -> bool {
    let same = match (manual_ip(a), manual_ip(b)) {
        (None, None) => a.address == b.address,
        (a, b) => a == b,
    };
    same && ports(a).iter().any(|p| ports(b).contains(p))
}

/// The ID of an added device: its address as the settings file has it. Spaces stay: the file keeps limits by ID, and two
/// entries must not get one ID.
pub fn manual_id(m: &ManualDevice) -> String {
    let address = match m.port {
        Some(p) => format!("{}:{p}", m.address),
        None => m.address.clone(),
    };
    let id: String = strip(&address).chars().take(MAX_NAME_CHARS).collect();
    format!("manual:{id}")
}

fn from_manual(m: &ManualDevice) -> Device {
    let ip = manual_ip(m);
    Device {
        id: manual_id(m),
        name: m
            .name
            .as_deref()
            .map(sanitize_name)
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| sanitize_name(&m.address)),
        protocol: m.protocol,
        addresses: ip.into_iter().collect(),
        host: ip.is_none().then(|| m.address.clone()),
        port: m.port,
        fingerprint: m.fcast_fingerprint.clone(),
        manual: true,
        instance: None,
    }
}

/// An address of `manager::lan_address` (private IPv4, link-local, IPv6 ULA) or in a subnet of `lan`. A private
/// address counts also behind an mDNS reflector, a bridge, a bond or a VLAN that `lan` does not list.
fn is_lan(a: IpAddr, lan: &[LocalNet]) -> bool {
    crate::manager::lan_address(a) || lan.iter().any(|&n| in_net(a, n))
}

/// A discovered device with only its LAN addresses ([`is_lan`]). An mDNS announce can name any address: an internet
/// host or a local port. Above [`MAX_ADDRESSES`], the addresses that [`preferred_address`] selects first stay. `None`
/// when no address stays.
pub fn on_lan(mut d: Device, lan: &[LocalNet]) -> Option<Device> {
    d.addresses.retain(|&a| is_lan(a, lan));
    if d.addresses.len() > MAX_ADDRESSES {
        let mut rest = std::mem::take(&mut d.addresses);
        while d.addresses.len() < MAX_ADDRESSES
            && let Some(a) = preferred_address(&rest, lan)
        {
            d.addresses.push(a);
            rest.retain(|&r| r != a);
        }
    }
    (!d.addresses.is_empty()).then_some(d)
}

/// The subnets of the LAN interfaces of this host (REQ-DSC-003). A read error gives an empty list.
pub(crate) fn lan() -> Vec<LocalNet> {
    lan_of(
        if_addrs::get_if_addrs().unwrap_or_default(),
        std::path::Path::new("/sys/class/net"),
    )
}

/// The interfaces that are up, not loopback, and have a `<sysfs>/<name>/device` link, without link-local
/// addresses. A docker bridge, a veth or a VPN tunnel has no such link.
/// ponytail: a bridge, VLAN, bond or macvlan that carries the LAN (br0, eth0.10, bond0, macvlan0) also has no link,
/// so its subnet is not preferred and the address class and value decide. Follow `brif`, `lower_*` or
/// `bonding/slaves` in sysfs when a user casts through such an interface.
fn lan_of(interfaces: Vec<if_addrs::Interface>, sysfs: &std::path::Path) -> Vec<LocalNet> {
    interfaces
        .into_iter()
        .filter(|i| {
            i.is_oper_up() && !i.is_loopback() && sysfs.join(&i.name).join("device").exists()
        })
        .map(|i| match i.addr {
            if_addrs::IfAddr::V4(a) => (IpAddr::V4(a.ip), a.prefixlen),
            if_addrs::IfAddr::V6(a) => (IpAddr::V6(a.ip), a.prefixlen),
        })
        .filter(|&(ip, _)| !is_link_local(ip))
        .collect()
}

/// Parses the argument of `AddDevice` (REQ-DSC-010, REQ-DSC-011).
///
/// Accepted: an `fcast://r/…` pairing link, or `[cast://|fcast://]host[:port]`, where `host` is an IP address, an
/// IPv6 address in brackets, or a DNS host name.
pub fn parse_manual(input: &str) -> Result<ManualDevice, String> {
    let input = input.trim();
    if input.starts_with("fcast://r/") {
        return parse_link(input);
    }
    let (protocol, rest) = if let Some(r) = input.strip_prefix("cast://") {
        (Some(Protocol::Cast), r)
    } else if let Some(r) = input.strip_prefix("fcast://") {
        (Some(Protocol::Fcast), r)
    } else {
        (None, input)
    };
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let (host, port) = split_host_port(rest).ok_or("not an address")?;
    if protocol.is_none() && port.is_some_and(|p| p != CAST_PORT && p != FCAST_PORT) {
        return Err("add the device with cast:// or fcast://".into());
    }
    let valid = host.parse::<IpAddr>().is_ok() || is_host_name(host);
    if !valid {
        return Err("not an IP address or host name".into());
    }
    Ok(ManualDevice {
        address: host.to_string(),
        port,
        protocol,
        fcast_fingerprint: None,
        name: None,
    })
}

fn split_host_port(s: &str) -> Option<(&str, Option<u16>)> {
    let port = |p: &str| p.parse::<u16>().ok().filter(|&p| p != 0);
    if let Some(r) = s.strip_prefix('[') {
        let (h, tail) = r.split_once(']')?;
        h.parse::<std::net::Ipv6Addr>().ok()?;
        return match tail {
            "" => Some((h, None)),
            t => Some((h, Some(port(t.strip_prefix(':')?)?))),
        };
    }
    if s.parse::<std::net::Ipv6Addr>().is_ok() {
        return Some((s, None));
    }
    match s.rsplit_once(':') {
        Some((h, p)) => Some((h, Some(port(p)?))),
        None => Some((s, None)),
    }
}

/// RFC 1123 host name: labels of letters, digits and hyphens, at most 253 characters. The last label is not a
/// number (decimal, octal or `0x`): `getaddrinfo` reads such a name as an IPv4 address.
fn is_host_name(s: &str) -> bool {
    let s = s.strip_suffix('.').unwrap_or(s);
    let last = s.rsplit('.').next().unwrap_or(s).to_ascii_lowercase();
    let number = match last.strip_prefix("0x") {
        Some(hex) => hex.bytes().all(|b| b.is_ascii_hexdigit()),
        None => last.bytes().all(|b| b.is_ascii_digit()),
    };
    !s.is_empty()
        && !number
        && s.len() <= 253
        && s.split('.').all(|l| {
            (1..=63).contains(&l.len())
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !l.starts_with('-')
                && !l.ends_with('-')
        })
}

/// The `fp` format that `fcast-sender-sdk` 0.3.0 can use: standard base64 with padding of the 32-byte SHA-256 hash
/// of the receiver's SubjectPublicKeyInfo (`fcast.rs:2821`, `fcast-protocol` `sender.rs:136`). That is 43 base64
/// characters and `=`. The last character carries 2 unused bits, which must be zero.
pub fn valid_fingerprint(fp: &str) -> bool {
    const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let b = fp.as_bytes();
    let Some((&last, body)) = b.strip_suffix(b"=").and_then(<[u8]>::split_last) else {
        return false;
    };
    body.len() == 42
        && body.iter().all(|c| B64.contains(c))
        && B64
            .iter()
            .position(|&c| c == last)
            .is_some_and(|v| v % 4 == 0)
}

/// The address to use from a pairing link. The addresses come from the maker of the link, not from the user, so only a
/// LAN address counts ([`is_lan`]), and not an address of this computer (a local service). `own`: the interfaces of this computer. When it is not readable, no address passes: the link
/// could name this computer, and the user can add the device later or type its address.
fn link_address(
    all: &[IpAddr],
    lan: &[LocalNet],
    own: std::io::Result<Vec<LocalNet>>,
) -> Result<IpAddr, String> {
    let own = own.map_err(|e| format!("cannot read the network interfaces: {e}"))?;
    let usable: Vec<IpAddr> = all
        .iter()
        .map(IpAddr::to_canonical)
        .filter(|&a| is_lan(a, lan) && !own.iter().any(|&(o, _)| o == a))
        .collect();
    preferred_address(&usable, lan)
        .ok_or_else(|| "the link has no LAN address of another computer".into())
}

/// An FCast pairing link, parsed by the SDK. sjurygg pins the fingerprint of the link. A link without `fp` adds an
/// unpinned device (REQ-DSC-011).
fn parse_link(link: &str) -> Result<ManualDevice, String> {
    let info = fcast_sender_sdk::device::device_info_from_url(link.to_string())
        .ok_or("not a valid FCast link")?;
    let addresses: Vec<IpAddr> = info.addresses.iter().map(Into::into).collect();
    let address = link_address(&addresses, &lan(), crate::webfetch::local_nets())?;
    let fp = info.txt_records.get("fp").filter(|f| !f.is_empty());
    if fp.is_some_and(|f| !valid_fingerprint(f)) {
        return Err("the fingerprint of the link is not a SHA-256 hash in base64".into());
    }
    Ok(ManualDevice {
        address: address.to_string(),
        port: Some(info.port),
        protocol: Some(Protocol::Fcast),
        fcast_fingerprint: fp.cloned(),
        name: Some(info.name).filter(|n| !n.is_empty()),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;

    fn discovered(id: &str, addrs: &[IpAddr], fp: Option<&str>) -> Device {
        Device {
            id: id.into(),
            name: "TV".into(),
            protocol: Some(Protocol::Fcast),
            addresses: addrs.to_vec(),
            host: None,
            port: Some(46899),
            fingerprint: fp.map(Into::into),
            manual: false,
            instance: Some(id.into()),
        }
    }

    /// The LAN list has only interfaces that are up and have a device link, and no link-local address.
    // Unix links, modes or sysfs.
    #[cfg(unix)]
    #[test]
    fn lan_has_only_physical_interfaces() -> std::io::Result<()> {
        use if_addrs::{IfAddr, IfOperStatus, Ifv4Addr, Ifv6Addr, Interface};
        let sysfs = tempfile::tempdir()?;
        std::fs::create_dir_all(sysfs.path().join("eth0/device"))?;
        std::fs::create_dir_all(sysfs.path().join("wlan0/device"))?;
        std::fs::create_dir_all(sysfs.path().join("br-x"))?;
        let v4 = |name: &str, ip: [u8; 4], prefixlen: u8, up: bool| Interface {
            name: name.into(),
            addr: IfAddr::V4(Ifv4Addr {
                ip: ip.into(),
                netmask: std::net::Ipv4Addr::UNSPECIFIED,
                prefixlen,
                broadcast: None,
            }),
            index: None,
            oper_status: if up {
                IfOperStatus::Up
            } else {
                IfOperStatus::Down
            },
            is_p2p: false,
        };
        let mut fe80 = v4("eth0", [0; 4], 64, true);
        fe80.addr = IfAddr::V6(Ifv6Addr {
            ip: [0xfe80u16, 0, 0, 0, 0, 0, 0, 1].into(),
            netmask: std::net::Ipv6Addr::UNSPECIFIED,
            prefixlen: 64,
            broadcast: None,
        });
        let all = vec![
            v4("eth0", [172, 20, 0, 3], 24, true),
            fe80,
            v4("br-x", [172, 18, 0, 1], 16, true),
            v4("lo", [127, 0, 0, 1], 8, true),
            v4("wlan0", [192, 168, 1, 5], 24, false),
        ];
        assert_eq!(
            lan_of(all, sysfs.path()),
            vec![(IpAddr::from([172, 20, 0, 3]), 24)]
        );
        Ok(())
    }

    /// An mDNS flood stops at [`MAX_DISCOVERED`]. Known devices still update, and a manual
    /// device stays.
    #[test]
    fn ut_dsc_001_mdns_flood_stops_at_the_limit() {
        let a = [IpAddr::from([172, 20, 0, 9])];
        let mut r = Registry::default();
        r.set_manual(&[ManualDevice {
            address: "172.20.0.2".into(),
            protocol: Some(Protocol::Cast),
            port: None,
            fcast_fingerprint: None,
            name: None,
        }]);
        assert!(r.upsert(discovered("fcast:TV", &a, None)), "control");
        for i in 1..MAX_DISCOVERED + 100 {
            r.upsert(discovered(&format!("fcast:fake{i}"), &a, None));
        }
        assert_eq!(r.iter().filter(|d| !d.manual).count(), MAX_DISCOVERED);
        assert!(!r.upsert(discovered("fcast:new", &a, None)));
        assert!(r.get("fcast:new").is_none());
        // The device of a session gets its new address.
        let b = [IpAddr::from([172, 20, 0, 10])];
        assert!(r.upsert(discovered("fcast:TV", &b, None)));
        assert_eq!(
            r.get("fcast:TV").map(|d| d.addresses.clone()),
            Some(b.to_vec())
        );
        assert!(r.iter().any(|d| d.manual));
        // A removal makes room again.
        assert!(r.remove_discovered("fcast:fake1"));
        assert!(r.upsert(discovered("fcast:new", &a, None)));
    }

    /// REQ-DSC-003, B3: an announce of another mDNS instance with the same cleaned ID does not replace a known device,
    /// and its goodbye does not remove it. The second device gets its own ID and keeps it when the first one goes.
    #[test]
    fn ut_dsc_003_another_instance_does_not_replace_a_device() {
        let raw = |raw: &str, last: u8, fp: &str| {
            let mut d = discovered(
                &make_id("fcast", raw),
                &[IpAddr::from([172, 20, 0, last])],
                Some(fp),
            );
            d.instance = Some(instance("fcast", raw));
            d
        };
        let fp = |r: &Registry, id: &str| r.get(id).and_then(|d| d.fingerprint.clone());
        let (tv, other) = ("fcast:TV", "TV\u{200b}");
        let mut r = Registry::default();
        assert!(r.upsert(raw("TV", 7, "aa")));
        assert!(r.upsert(raw(other, 66, "ee")));
        assert_eq!(fp(&r, tv).as_deref(), Some("aa"), "the first device stays");
        let second = own_id(tv, &instance("fcast", other), 0);
        assert_eq!(fp(&r, &second).as_deref(), Some("ee"), "its own ID");
        assert!(!r.upsert(raw(other, 66, "ee")), "no change");
        // The same instance changes its address and its key.
        assert!(r.upsert(raw("TV", 8, "bb")));
        assert_eq!(fp(&r, tv).as_deref(), Some("bb"));
        assert_eq!(r.iter().count(), 2);
        // The goodbye of the second one keeps the first one.
        assert!(r.remove_discovered(&instance("fcast", other)));
        assert_eq!(fp(&r, tv).as_deref(), Some("bb"));
        // The first one goes: the second one keeps its ID, and the first one gets its ID again.
        assert!(r.upsert(raw(other, 66, "ee")));
        assert!(r.remove_discovered(&instance("fcast", "TV")));
        assert!(r.upsert(raw(other, 67, "ee")));
        assert_eq!((fp(&r, tv), r.iter().count()), (None, 1));
        assert!(r.upsert(raw("TV", 7, "aa")));
        assert_eq!(fp(&r, tv).as_deref(), Some("aa"));
        // A name with the text of the second ID does not replace the second device.
        let text = second.trim_start_matches("fcast:");
        assert!(r.upsert(raw(text, 68, "dd")));
        assert_eq!(fp(&r, &second).as_deref(), Some("ee"));
    }

    /// B3: a fake that takes the usual ID, and more fakes whose names are the text of the next IDs of the real device,
    /// do not keep the real device out. The real device keeps its ID when a fake goes.
    #[test]
    fn ut_dsc_003_fakes_cannot_take_each_id_of_a_device() {
        let raw = |raw: &str| {
            let mut d = discovered(&make_id("fcast", raw), &[], None);
            d.instance = Some(instance("fcast", raw));
            d
        };
        let real = "TV\u{200b}";
        let id_of = |r: &Registry| {
            let i = instance("fcast", real);
            let mut ids = r.iter().filter(|d| d.instance.as_ref() == Some(&i));
            (ids.next().map(|d| d.id.clone()), ids.count())
        };
        // Each round, one more fake has the name of the ID that the real device got in the round before.
        let mut fakes = vec!["TV".to_owned()];
        for round in 0..20 {
            let mut r = Registry::default();
            for f in &fakes {
                assert!(r.upsert(raw(f)), "round {round}: {f}");
            }
            assert!(r.upsert(raw(real)), "round {round}: the real device");
            let (Some(id), 0) = id_of(&r) else {
                panic!("round {round}: not one entry");
            };
            assert_eq!(r.iter().count(), fakes.len() + 1);
            for f in &fakes {
                assert!(r.remove_discovered(&instance("fcast", f)));
                assert!(!r.upsert(raw(real)), "no change");
            }
            assert_eq!(id_of(&r), (Some(id.clone()), 0), "round {round}");
            fakes.push(id.trim_start_matches("fcast:").to_owned());
        }
    }

    /// A discovered device keeps only LAN addresses (private, link-local, ULA, or a subnet of a
    /// LAN interface). A device with only an internet or loopback address is not added.
    #[test]
    fn ut_dsc_001_mdns_address_must_be_on_the_lan() {
        let lan = [(IpAddr::from([172, 20, 0, 3]), 24)];
        let net = IpAddr::from([172, 20, 0, 9]);
        let fe80 = IpAddr::from([0xfe80u16, 0, 0, 0, 0, 0, 0, 1]);
        let far = IpAddr::from([203, 0, 113, 7]);
        let lo = IpAddr::from([127, 0, 0, 1]);
        let other = IpAddr::from([192, 168, 1, 9]);
        let ula = IpAddr::from([0xfd00u16, 0, 0, 0, 0, 0, 0, 1]);
        // A private address outside the listed subnets stays (mDNS reflector, br0, bond, VLAN).
        let d = on_lan(
            discovered("cast:TV", &[far, net, lo, fe80, other, ula], None),
            &lan,
        );
        assert_eq!(d.map(|d| d.addresses), Some(vec![net, fe80, other, ula]));
        assert_eq!(on_lan(discovered("cast:TV", &[far, lo], None), &lan), None);
        let d = on_lan(discovered("cast:TV", &[far, other], None), &[]);
        assert_eq!(d.map(|d| d.addresses), Some(vec![other]));
        // A public subnet of a LAN interface stays.
        let public = [(IpAddr::from([203, 0, 113, 1]), 24)];
        let d = on_lan(discovered("cast:TV", &[far, lo], None), &public);
        assert_eq!(d.map(|d| d.addresses), Some(vec![far]));
    }

    /// B3: a discovered device keeps at most [`MAX_ADDRESSES`] addresses, the ones that a cast prefers. The order of
    /// the announce does not change the result.
    #[test]
    fn ut_dsc_003_the_cut_keeps_the_preferred_addresses() {
        let v6 = |net: u16, n: u16| IpAddr::from([net, 0, 0, 0, 0, 0, 0, n]);
        let lan = [(IpAddr::from([172, 20, 0, 3]), 24), (v6(0xfd01, 1), 64)];
        let v4 = IpAddr::from([172, 20, 0, 9]);
        let near = v6(0xfd01, 9);
        let mut all: Vec<IpAddr> = (1..500).map(|n| v6(0xfe80, n)).collect();
        all.extend((1..500).map(|n| v6(0xfd00, n)));
        all.extend([near, v4]);
        let cut = |all: &[IpAddr]| {
            on_lan(discovered("cast:TV", all, None), &lan)
                .map(|d| d.addresses)
                .unwrap_or_default()
        };
        let kept = cut(&all);
        assert_eq!(kept.len(), MAX_ADDRESSES);
        assert_eq!(kept[..3], [v4, near, v6(0xfd00, 1)]);
        assert!(!kept.iter().any(|&a| is_link_local(a)), "{kept:?}");
        all.reverse();
        assert_eq!(cut(&all), kept, "another order");
        // Only link-local addresses: they stay usable.
        assert_eq!(cut(&all[502..]).len(), MAX_ADDRESSES);
    }

    #[test]
    fn ut_dsc_003_address_update_prefers_ipv4() {
        let ula = IpAddr::from([0xfd00u16, 0, 0, 0, 0, 0, 0, 1]);
        let lan = IpAddr::from([172, 20, 38, 80]);
        let mut r = Registry::default();
        assert!(r.upsert(discovered("fcast:TV", &[ula], None)));
        assert_eq!(r.get("fcast:TV").and_then(|d| d.address(&[])), Some(ula));
        assert!(r.upsert(discovered("fcast:TV", &[ula, lan], None)));
        assert_eq!(r.get("fcast:TV").and_then(|d| d.address(&[])), Some(lan));
        let row = r.get("fcast:TV").map(|d| d.row(false, &[]));
        assert_eq!(
            row.map(|r| r.addresses),
            Some(vec!["172.20.38.80".into(), "fd00::1".into()])
        );
        assert!(
            !r.upsert(discovered("fcast:TV", &[ula, lan], None)),
            "no change"
        );
    }

    /// REQ-DSC-011: the fingerprint of a discovered device is the `fp` of its latest announce. An announce with
    /// another `fp`, or with none, replaces it; nothing keeps the first one.
    #[test]
    fn ut_dsc_011_mdns_fingerprint_follows_the_announce() {
        let fp = |r: &Registry| r.get("fcast:TV").and_then(|d| d.fingerprint.clone());
        let mut r = Registry::default();
        r.upsert(discovered("fcast:TV", &[], Some("aa")));
        assert!(
            r.upsert(discovered("fcast:TV", &[], Some("bb"))),
            "a change"
        );
        assert_eq!(fp(&r).as_deref(), Some("bb"));
        r.remove_discovered("fcast:TV");
        r.upsert(discovered("fcast:TV", &[], Some("cc")));
        assert_eq!(fp(&r).as_deref(), Some("cc"), "after a goodbye");
        r.upsert(discovered("fcast:TV", &[], None));
        assert_eq!(fp(&r), None, "no fp: unpinned");
        assert!(!r.key_changed("fcast:TV"), "no mark without a link pin");
    }

    /// A manual device with a link pin, at 172.20.0.7:46899.
    fn link_pinned(r: &mut Registry, fp: &str) -> String {
        let m = ManualDevice {
            address: "172.20.0.7".into(),
            port: Some(46899),
            protocol: Some(Protocol::Fcast),
            fcast_fingerprint: Some(fp.into()),
            name: Some("TV".into()),
        };
        r.set_manual(std::slice::from_ref(&m));
        manual_id(&m)
    }

    /// REQ-DSC-011: an announce at the address and port of a link pin, with another `fp`, marks the key of the
    /// manual device as changed. The pin stays. An announce without `fp` keeps the mark; an announce of the pin, a
    /// connect with the pin and a new pin clear it. Another address or port, or a device with no link pin, gets no
    /// mark.
    #[test]
    fn ut_dsc_011_new_key_is_marked() {
        let ip = [IpAddr::from([172, 20, 0, 7])];
        let mut r = Registry::default();
        let id = link_pinned(&mut r, "aa");
        r.upsert(discovered("fcast:TV", &ip, Some("aa")));
        assert!(!r.key_changed(&id), "the pin");
        r.upsert(discovered("fcast:TV", &ip, Some("bb")));
        assert!(r.key_changed(&id), "another fingerprint");
        assert!(
            !r.key_changed("fcast:TV"),
            "the discovered device has no pin"
        );
        assert_eq!(
            r.get(&id).and_then(|d| d.fingerprint.as_deref()),
            Some("aa")
        );
        r.upsert(discovered("fcast:TV", &ip, None));
        assert!(r.key_changed(&id), "no fp: no news");
        r.upsert(discovered("fcast:TV", &ip, Some("aa")));
        assert!(!r.key_changed(&id), "the pin again");
        r.upsert(discovered("fcast:TV", &ip, Some("bb")));
        r.key_proved(&id, "bb");
        assert!(
            r.key_changed(&id),
            "a connect with another key proves nothing"
        );
        r.key_proved(&id, "aa");
        assert!(!r.key_changed(&id), "a connect with the pin");
        r.upsert(discovered("fcast:TV", &ip, Some("bb")));
        link_pinned(&mut r, "aa");
        assert!(r.key_changed(&id), "the same pin keeps the mark");
        link_pinned(&mut r, "bb");
        assert!(!r.key_changed(&id), "a new pin");
        r.upsert(discovered(
            "fcast:TV",
            &[IpAddr::from([172, 20, 0, 8])],
            Some("cc"),
        ));
        let mut other_port = discovered("fcast:TV", &ip, Some("cc"));
        other_port.port = Some(9000);
        r.upsert(other_port);
        assert!(!r.key_changed(&id), "another receiver");
        r.set_manual(&[]);
        assert!(!r.key_changed(&id), "the device is gone");
    }

    /// A receiver or a LAN host that announces a new fingerprint again and again (about 6 times each second in a
    /// measurement) gives one warning for each manual device in each [`WARN_EVERY`], also with 100 different
    /// fingerprint values. The other ones log at debug.
    #[test]
    fn dsc_011_new_fingerprint_warns_once_per_interval() {
        // The test counts the decision, not the log events: the tracing callsite cache is global, and parallel
        // tests that call upsert with no subscriber can make a scoped subscriber miss the warning.
        let ip = [IpAddr::from([172, 20, 0, 7])];
        let mut r = Registry::default();
        let id = link_pinned(&mut r, "aa");
        r.upsert(discovered("fcast:TV", &ip, Some("f0")));
        let first = r.fp_warned.get(&id).copied();
        assert!(first.is_some(), "upsert records the warning");
        for n in 1..100 {
            r.upsert(discovered("fcast:TV", &ip, Some(&format!("f{n}"))));
            assert!(r.key_changed(&id), "f{n} keeps the mark");
        }
        assert_eq!(r.fp_warned.get(&id).copied(), first, "no second warning");
        assert_eq!(r.fp_warned.len(), 1, "one entry for the device");
        let t0 = first.unwrap_or_else(std::time::Instant::now);
        let ms = std::time::Duration::from_millis;
        let warns: usize = (0..100)
            .map(|n| usize::from(r.first_fp_warning(&id, t0 + ms(n * 500))))
            .sum();
        assert_eq!(
            warns, 0,
            "no warning in the first interval: the upserts used it"
        );
        assert!(
            r.first_fp_warning(&id, t0 + WARN_EVERY),
            "one after the interval"
        );
        assert!(!r.first_fp_warning(&id, t0 + WARN_EVERY + ms(1)));
        r.set_manual(&[]);
        assert!(r.fp_warned.is_empty(), "the device is gone");
    }

    /// The warning names the first 8 characters of the new fingerprint and of the pin.
    #[test]
    fn new_fingerprint_warning_names_both_prefixes() {
        assert_eq!(
            new_fp_text(
                "manual:172.20.0.7:46899",
                "AAAAAAAAbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb=",
                "BBBBBBBBccccccccccccccccccccccccccccccccccc="
            ),
            "the receiver of \"manual:172.20.0.7:46899\" announced a new fingerprint AAAAAAAA…; the pin BBBBBBBB… stays"
        );
    }

    #[test]
    fn manual_devices_survive_discovery_removal() -> Result<(), String> {
        let mut r = Registry::default();
        let m = parse_manual("tv.lan:8009")?;
        r.set_manual(std::slice::from_ref(&m));
        let id = manual_id(&m);
        assert_eq!(id, "manual:tv.lan:8009");
        assert!(!r.remove_discovered(&id));
        assert_eq!(r.get(&id).and_then(|d| d.host.as_deref()), Some("tv.lan"));
        r.set_manual(&[]);
        assert!(r.get(&id).is_none());
        Ok(())
    }

    /// A valid `fp`: standard base64 of 32 bytes.
    pub(crate) const FP: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAE=";

    #[test]
    fn dsc_011_fingerprint_format() {
        assert!(valid_fingerprint(FP));
        assert!(valid_fingerprint(
            "q83vASNFZ4mrze8BI0VniavN7wEjRWeJq83vASNFZ4k="
        ));
        for bad in [
            "",
            "c2hhMjU2",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAE",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAE==",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAF=",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA-E=",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\nE=",
        ] {
            assert!(!valid_fingerprint(bad), "{bad:?}");
        }
    }

    #[test]
    fn b3_id_strips_control_characters() {
        assert_eq!(make_id("fcast", "TV\n\u{1b}x"), "fcast:TVx");
    }

    /// The settings file keeps limits by ID, so the ID of an added device has the address as the file has it: two
    /// addresses that differ only in a space stay two devices. A name that is blank gives the address.
    #[test]
    fn ut_dsc_010_blank_characters_keep_the_added_devices() {
        let m = |address: &str, name: Option<&str>| ManualDevice {
            address: address.into(),
            port: None,
            protocol: None,
            fcast_fingerprint: None,
            name: name.map(Into::into),
        };
        let mut r = Registry::default();
        r.set_manual(&[
            m("tv.lan", Some(" \u{2800}\u{3164}")),
            m("tv.lan ", Some("Desk  \u{2800} TV")),
        ]);
        let got: Vec<_> = r.iter().map(|d| (d.id.as_str(), d.name.as_str())).collect();
        assert_eq!(
            got,
            [("manual:tv.lan", "tv.lan"), ("manual:tv.lan ", "Desk TV")]
        );
    }

    /// B3: two discovered names that differ only in blank characters are two devices, also when nothing is left.
    #[test]
    fn b3_blank_names_are_two_devices() {
        for (a, b) in [("TV Desk", "TV \u{2800} Desk"), (" ", "\u{3164}")] {
            let mut r = Registry::default();
            for raw in [a, b] {
                let mut d = discovered(&make_id("fcast", raw), &[], None);
                d.instance = Some(instance("fcast", raw));
                assert!(r.upsert(d));
            }
            let usual = make_id("fcast", a);
            let own = own_id(&usual, &instance("fcast", b), 0);
            let ids: Vec<_> = r.iter().map(|d| d.id.clone()).collect();
            assert_eq!(ids, [usual, own]);
        }
    }

    /// REQ-DSC-011: two spellings of one IP address are one endpoint, so a second entry cannot go round a pin. The
    /// "new key" mark also finds a manual device with another spelling.
    #[test]
    fn ut_dsc_011_twin_check_compares_addresses() -> Result<(), String> {
        let twin =
            |a: &str, b: &str| Ok::<_, String>(same_endpoint(&parse_manual(a)?, &parse_manual(b)?));
        for (a, b) in [
            ("fd00::1", "FD00:0::1"),
            ("fd00::1", "[fd00:0:0:0:0:0:0:1]:46899"),
            ("172.20.0.7", "::ffff:172.20.0.7"),
            ("172.20.0.7", "[::ffff:ac14:7]:46899"),
            ("tv.lan", "tv.lan"),
        ] {
            assert!(twin(a, b)? && twin(b, a)?, "{a} {b}");
        }
        for (a, b) in [
            ("fd00::1", "fd00::2"),
            ("172.20.0.7", "::ffff:172.20.0.8"),
            ("tv.lan", "tv2.lan"),
            ("cast://172.20.0.7", "fcast://::ffff:172.20.0.7"),
        ] {
            assert!(!twin(a, b)?, "{a} {b}");
        }
        let mut m = parse_manual("fcast://[::ffff:172.20.0.7]:46899")?;
        m.fcast_fingerprint = Some("aa".into());
        let mut r = Registry::default();
        r.set_manual(std::slice::from_ref(&m));
        r.upsert(discovered(
            "fcast:TV",
            &[IpAddr::from([172, 20, 0, 7])],
            Some("bb"),
        ));
        assert!(r.key_changed(&manual_id(&m)));
        Ok(())
    }

    #[test]
    fn dsc_010_parse_manual_addresses() {
        let ok = |s: &str| parse_manual(s).map(|m| (m.address, m.port, m.protocol));
        assert_eq!(ok("172.20.0.5"), Ok(("172.20.0.5".into(), None, None)));
        assert_eq!(
            ok("172.20.0.5:8009"),
            Ok(("172.20.0.5".into(), Some(8009), None))
        );
        assert_eq!(ok("fd00::1"), Ok(("fd00::1".into(), None, None)));
        assert_eq!(
            ok("[fd00::1]:46899"),
            Ok(("fd00::1".into(), Some(46899), None))
        );
        assert_eq!(
            ok("cast://tv.lan"),
            Ok(("tv.lan".into(), None, Some(Protocol::Cast)))
        );
        assert_eq!(
            ok("cast://172.20.0.5:9000"),
            Ok(("172.20.0.5".into(), Some(9000), Some(Protocol::Cast)))
        );
        assert_eq!(
            ok("172.20.0.5:46899"),
            Ok(("172.20.0.5".into(), Some(46899), None))
        );
        assert_eq!(
            ok("fcast://tv.lan:46899/"),
            Ok(("tv.lan".into(), Some(46899), Some(Protocol::Fcast)))
        );
        for bad in [
            "",
            "tv lan",
            "172.20.0.5:0",
            "172.20.0.5:70000",
            "[fd00::1",
            "-x.lan",
            "a\nb",
            "http://tv",
            "fcast://r/!!",
            // A port other than 8009 or 46899 needs cast:// or fcast://.
            "172.20.0.5:9000",
            "tv.lan:8010",
            "[fd00::1]:9000",
        ] {
            assert!(parse_manual(bad).is_err(), "{bad:?}");
        }
    }

    /// REQ-DSC-011, B1: a pairing link gives only a LAN address. A link with only an internet, loopback or unspecified
    /// address is refused. The same address stays permitted when the user types it.
    #[test]
    fn ut_dsc_011_pairing_link_needs_a_lan_address() -> Result<(), Box<dyn std::error::Error>> {
        let link = |addresses: &[&str]| {
            fcast_protocol::FCastNetworkConfig {
                name: "Desk".into(),
                addresses: addresses.iter().map(|a| (*a).into()).collect(),
                services: vec![fcast_protocol::FCastService {
                    port: 46899,
                    r#type: 0,
                }],
                txt: None,
            }
            .to_url()
        };
        for far in [
            "8.8.8.8",
            "2001:4860:4860::8888",
            "127.0.0.1",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:8.8.8.8",
            "0.0.0.0",
            "::",
        ] {
            assert!(parse_manual(&link(&[far])?).is_err(), "{far}");
            assert_eq!(parse_manual(far)?.address, far, "typed");
        }
        assert!(parse_manual(&link(&[])?).is_err(), "no address");
        for (all, want) in [
            // The addresses of a receiver with loopback, a global IPv6 address and the LAN.
            (
                &["127.0.0.1", "::1", "2001:4860::7", "fe80::7", "172.20.0.7"][..],
                "172.20.0.7",
            ),
            (&["8.8.8.8", "fd00::7"], "fd00::7"),
            (&["fe80::7"], "fe80::7"),
            (&["169.254.0.7"], "169.254.0.7"),
            (&["::ffff:172.20.0.7"], "172.20.0.7"),
        ] {
            assert_eq!(parse_manual(&link(all)?)?.address, want, "{all:?}");
        }
        Ok(())
    }

    /// `getaddrinfo` reads a name whose last label is a number as an IPv4 address (`172.20.7` is 172.20.0.7), so such
    /// a name would go round the twin check. It is not a host name.
    #[test]
    fn dsc_010_a_number_is_not_a_host_name() {
        for bad in [
            "2886991879",
            "172.20.7",
            "0xac.0x14.0.7",
            "0XAC140007",
            "0254.20.0.7",
            "172.20.0.7.",
            "tv.7",
            "tv.0x",
            "cast://172.20.7:8009",
        ] {
            assert!(parse_manual(bad).is_err(), "{bad}");
        }
        for good in [
            "tv.lan",
            "7tv",
            "7.lan",
            "0xtv",
            "tv-7",
            "0xac.lan.",
            "face",
        ] {
            assert!(parse_manual(good).is_ok(), "{good}");
        }
    }

    /// REQ-DSC-011, B1: a pairing link cannot name an address of this computer. The user can type it.
    #[test]
    fn ut_dsc_011_pairing_link_refuses_this_computer() -> Result<(), Box<dyn std::error::Error>> {
        for (own, _) in crate::webfetch::local_nets()? {
            let link = fcast_protocol::FCastNetworkConfig {
                name: "Desk".into(),
                addresses: vec![own.to_string()],
                services: vec![fcast_protocol::FCastService {
                    port: 46899,
                    r#type: 0,
                }],
                txt: None,
            };
            assert!(parse_manual(&link.to_url()?).is_err(), "{own}");
            assert!(parse_manual(&own.to_string()).is_ok(), "typed {own}");
        }
        // A machine with only loopback has no such address, so also with a given list.
        let ip = |s: &str| s.parse::<IpAddr>();
        let own = || Ok(vec![(ip("172.20.0.3")?, 24), (ip("fe80::3")?, 64)]);
        let (this, other) = (ip("172.20.0.3")?, ip("fd00::7")?);
        let of = |all: &[IpAddr], own: Result<Vec<LocalNet>, std::net::AddrParseError>| {
            link_address(all, &[], own.map_err(std::io::Error::other))
        };
        for bad in ["172.20.0.3", "::ffff:172.20.0.3", "fe80::3"] {
            assert!(of(&[ip(bad)?], own()).is_err(), "{bad}");
        }
        assert_eq!(of(&[this, other], own()), Ok(other));
        assert_eq!(of(&[this], Ok(vec![])), Ok(this), "control");
        // Without the list, an address of this computer is not known.
        let unread = Err(std::io::Error::other("no list"));
        assert!(link_address(&[other], &[], unread).is_err());
        Ok(())
    }

    #[test]
    fn ut_dsc_011_pairing_link_pins_fingerprint() -> Result<(), Box<dyn std::error::Error>> {
        let cfg = |txt: Option<HashMap<String, String>>| fcast_protocol::FCastNetworkConfig {
            name: "Desk".into(),
            addresses: vec!["fd00::2".into(), "172.20.0.7".into()],
            services: vec![fcast_protocol::FCastService {
                port: 46899,
                r#type: 0,
            }],
            txt,
        };
        let fp = HashMap::from([("fp".to_string(), FP.to_string())]);
        let m = parse_manual(&cfg(Some(fp)).to_url()?)?;
        assert_eq!(m.address, "172.20.0.7");
        assert_eq!(m.port, Some(46899));
        assert_eq!(m.protocol, Some(Protocol::Fcast));
        assert_eq!(m.fcast_fingerprint.as_deref(), Some(FP));
        assert_eq!(m.name.as_deref(), Some("Desk"));
        let unpinned = parse_manual(&cfg(None).to_url()?)?;
        assert_eq!(unpinned.fcast_fingerprint, None, "no fingerprint, no pin");
        assert_eq!(unpinned.protocol, Some(Protocol::Fcast));
        let short = HashMap::from([("fp".to_string(), "c2hhMjU2".to_string())]);
        assert!(
            parse_manual(&cfg(Some(short)).to_url()?).is_err(),
            "not a SHA-256 hash"
        );
        Ok(())
    }
}

/// Settings files from older versions: their `[[pins]]` rows hold fingerprints from mDNS.
#[cfg(test)]
mod old_pins {
    use super::tests::FP;
    use super::*;
    use crate::dbus_api::{Shared, lock};
    use crate::settings::Store;

    type R = Result<(), Box<dyn std::error::Error>>;
    const FP2: &str = "BAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAE=";

    fn fcast(fp: &str) -> Device {
        Device {
            id: "fcast:TV".into(),
            name: "TV".into(),
            protocol: Some(Protocol::Fcast),
            addresses: vec![],
            host: None,
            port: Some(46899),
            fingerprint: Some(fp.into()),
            manual: false,
            instance: Some("fcast:TV".into()),
        }
    }

    /// REQ-DSC-011: an old learned pin in the settings file is not used. The announce with another `fp` gives the
    /// fingerprint of the connection, and the key is not marked as changed. The next write drops the old rows; the
    /// other settings stay.
    #[test]
    fn dsc_011_old_learned_pin_is_not_used() -> R {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("settings.toml");
        std::fs::write(
            &path,
            format!(
                "port = 47801\n[[pins]]\nid = \"fcast:TV\"\nfcast_fingerprint = \"{FP}\"\nused = true\n"
            ),
        )?;
        let shared = Shared::new(Store::load(path.clone()));
        assert_eq!(lock(&shared.settings).get().port, 47801);
        lock(&shared.registry).upsert(fcast(FP2));
        let reg = lock(&shared.registry);
        assert_eq!(
            reg.get("fcast:TV").and_then(|d| d.fingerprint.as_deref()),
            Some(FP2)
        );
        assert!(!reg.key_changed("fcast:TV"));
        drop(reg);
        lock(&shared.settings).update(|s| {
            s.burn_in = true;
            Ok(())
        })?;
        let text = std::fs::read_to_string(&path)?;
        assert!(!text.contains("[[pins]]") && !text.contains(FP), "{text}");
        assert!(text.contains("port = 47801"), "{text}");
        Ok(())
    }

    /// REQ-DSC-011: a fingerprint from mDNS is not stored. A settings write after an announce has no fingerprint.
    #[test]
    fn dsc_011_mdns_fingerprint_is_not_stored() -> R {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("settings.toml");
        let shared = Shared::new(Store::load(path.clone()));
        lock(&shared.registry).upsert(fcast(FP));
        lock(&shared.settings).update(|s| {
            s.burn_in = true;
            Ok(())
        })?;
        let text = std::fs::read_to_string(&path)?;
        assert!(!text.contains(FP) && !text.contains("fcast:TV"), "{text}");
        assert!(
            lock(&Shared::new(Store::load(path)).registry)
                .get("fcast:TV")
                .is_none()
        );
        Ok(())
    }
}
