//! firewalld (REQ-NET-010, ARCHITECTURE.md §3). The names and signatures are those of the firewalld source
//! (`src/firewall/server/firewalld.py`, `config.py`, `config_zone.py`). firewalld asks polkit itself, with user
//! interaction and a 60 s limit. The desktop policy gives `….info` and `….config.info` to every user, and
//! `….config` with `auth_admin_keep`: the check needs no password, the open asks once.

use std::net::IpAddr;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use sjurygg_dbus::zbus::{self, Connection, OwnedObjectPath};

use crate::bus::Bus;

const NAME: &str = "org.fedoraproject.FirewallD1";
const PATH: &str = "/org/fedoraproject/FirewallD1";
const CONFIG_PATH: &str = "/org/fedoraproject/FirewallD1/config";
/// More than the 60 s that firewalld gives polkit for the password.
const CALL_LIMIT: Duration = Duration::from_secs(90);
/// The check runs before the client shows the message: it must not keep it long.
const CHECK_LIMIT: Duration = Duration::from_secs(5);

/// The firewalld port of this daemon. B1: each session-bus peer can call `OpenFirewallPort`, so the caller gives no
/// value. Only the daemon's own port opens, TCP, in the zone that the session stored with its `FetchBlocked`.
pub struct Firewall {
    bus: Bus,
    /// In the Flatpak build there is no "Open Port" (REQ-NET-010).
    flatpak: bool,
    port: u16,
    /// One open at a time: a second call while the password prompt shows gets `false`.
    busy: tokio::sync::Mutex<()>,
    /// The time of the last refusal. A call in the next [`REFUSAL_PAUSE`] gets `false` with no prompt.
    refused: Mutex<Option<Instant>>,
}

/// After a refused password, no new prompt for this time.
const REFUSAL_PAUSE: Duration = Duration::from_secs(5);

impl Firewall {
    #[cfg_attr(windows, allow(dead_code))]
    pub fn new(bus: Bus, flatpak_info: &Path, port: u16) -> Self {
        Self {
            bus,
            flatpak: flatpak_info.exists(),
            port,
            busy: tokio::sync::Mutex::new(()),
            refused: Mutex::default(),
        }
    }

    /// After a `FetchBlocked` on `local`: the zone that "Open Port" can open the port in, or `None` (no offer). No
    /// offer in the Flatpak, or when firewalld does not answer. The calls need only `….info`, which every policy of
    /// firewalld gives without a password. No `queryPort`: the server policy asks a password for it. A port that is
    /// open already gives `ALREADY_ENABLED` at the open, which is a success.
    pub async fn zone(&self, local: IpAddr) -> Option<String> {
        if self.flatpak {
            return None;
        }
        let check = async { zone_of(&self.connect().await?, local).await };
        match tokio::time::timeout(CHECK_LIMIT, check).await {
            Ok(Ok(zone)) if sjurygg_dbus::firewall_zone_ok(&zone) => Some(zone),
            Ok(Ok(zone)) => {
                tracing::info!("firewalld: zone name {zone:?} is not used");
                None
            }
            Ok(Err(e)) => {
                tracing::debug!("firewalld check: {e}");
                None
            }
            Err(_) => None,
        }
    }

    /// `OpenFirewallPort`: adds the port to `zone`, at runtime and in the permanent configuration. A port that is
    /// already there counts as added. `Ok(false)`: polkit refused (for example, the user cancelled the password or no
    /// polkit agent runs), another open runs, or a refusal was less than [`REFUSAL_PAUSE`] ago.
    pub async fn open(&self, zone: &str) -> Result<bool, String> {
        if self.flatpak || !sjurygg_dbus::firewall_zone_ok(zone) {
            return Ok(false);
        }
        let Ok(_busy) = self.busy.try_lock() else {
            return Ok(false);
        };
        if crate::dbus_api::lock(&self.refused).is_some_and(|t| t.elapsed() < REFUSAL_PAUSE) {
            return Ok(false);
        }
        let r = async {
            let c = self.connect().await?;
            let port = self.port.to_string();
            let added: zbus::Result<String> = call(
                &c,
                PATH,
                "zone",
                "addPort",
                &(zone, port.as_str(), "tcp", 0i32),
            )
            .await;
            already(added.map(drop))?;
            let path: OwnedObjectPath =
                call(&c, CONFIG_PATH, "config", "getZoneByName", &(zone,)).await?;
            let r: zbus::Result<()> = call(
                &c,
                path.as_str(),
                "config.zone",
                "addPort",
                &(port.as_str(), "tcp"),
            )
            .await;
            already(r)?;
            tracing::info!("firewalld: port {port}/tcp added to zone {zone}");
            Ok::<_, zbus::Error>(true)
        }
        .await;
        match r {
            Ok(b) => Ok(b),
            Err(zbus::Error::MethodError(name, _, _))
                if name.as_str() == "org.fedoraproject.FirewallD1.NotAuthorizedException" =>
            {
                tracing::info!("firewalld: not authorized");
                *crate::dbus_api::lock(&self.refused) = Some(Instant::now());
                Ok(false)
            }
            Err(e) => Err(format!("firewalld: {e}")),
        }
    }

    async fn connect(&self) -> zbus::Result<Connection> {
        self.bus.builder().method_timeout(CALL_LIMIT).build().await
    }
}

/// firewalld answers `ALREADY_ENABLED: …` for a port that the zone has.
fn already(r: zbus::Result<()>) -> zbus::Result<()> {
    match r {
        Err(zbus::Error::MethodError(_, Some(text), _)) if text.starts_with("ALREADY_ENABLED") => {
            Ok(())
        }
        r => r,
    }
}

async fn call<B, R>(
    c: &Connection,
    path: &str,
    iface: &str,
    method: &str,
    body: &B,
) -> zbus::Result<R>
where
    B: serde::Serialize + zbus::DynamicType,
    R: for<'d> serde::Deserialize<'d> + zbus::Type,
{
    let iface = if iface.is_empty() {
        NAME.to_owned()
    } else {
        format!("{NAME}.{iface}")
    };
    c.call_method(Some(NAME), path, Some(iface.as_str()), method, body)
        .await?
        .body()
        .deserialize()
}

/// The zone of the interface that has `local`, else the default zone.
async fn zone_of(c: &Connection, local: IpAddr) -> zbus::Result<String> {
    if let Some(i) = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .find(|i| i.ip() == local)
    {
        let zone: String = call(c, PATH, "zone", "getZoneOfInterface", &(i.name.as_str(),)).await?;
        if !zone.is_empty() {
            return Ok(zone);
        }
    }
    call(c, PATH, "", "getDefaultZone", &()).await
}

/// A fake firewalld on a private bus without service folders (tests/a11y/session.conf). No call reaches the real
/// firewalld or the system bus.
#[cfg(all(test, feature = "it", unix))]
pub(crate) mod it {
    use super::*;
    use crate::dbus_api::it::{Bus as TestBus, spawn_bus};
    use std::collections::HashMap;
    use std::sync::Arc;
    use zbus::interface;

    type R = Result<(), Box<dyn std::error::Error>>;

    #[derive(Debug, zbus::DBusError)]
    #[zbus(prefix = "org.fedoraproject.FirewallD1")]
    pub(crate) enum FwError {
        #[zbus(error)]
        ZBus(zbus::Error),
        NotAuthorizedException(String),
        Exception(String),
    }

    #[derive(Default)]
    pub(crate) struct State {
        pub(crate) zones: HashMap<String, String>,
        pub(crate) runtime: Vec<(String, String, String)>,
        pub(crate) permanent: Vec<(String, String, String)>,
        /// polkit refuses the next calls that need `….config`.
        pub(crate) deny: bool,
        /// The runtime `addPort` answers after 500 ms.
        pub(crate) slow: bool,
        pub(crate) calls: Vec<String>,
    }
    type Shared = Arc<Mutex<State>>;
    fn st(s: &Shared) -> std::sync::MutexGuard<'_, State> {
        crate::dbus_api::lock(s)
    }

    struct Main(Shared);
    #[interface(name = "org.fedoraproject.FirewallD1")]
    impl Main {
        #[zbus(name = "getDefaultZone")]
        fn get_default_zone(&self) -> String {
            st(&self.0).calls.push("getDefaultZone".into());
            "public".into()
        }
    }

    struct Zone(Shared);
    #[interface(name = "org.fedoraproject.FirewallD1.zone")]
    impl Zone {
        #[zbus(name = "getZoneOfInterface")]
        fn get_zone_of_interface(&self, iface: String) -> String {
            let mut s = st(&self.0);
            s.calls.push(format!("getZoneOfInterface {iface}"));
            s.zones.get(&iface).cloned().unwrap_or_default()
        }
        #[zbus(name = "queryPort")]
        fn query_port(&self, zone: String, port: String, protocol: String) -> bool {
            st(&self.0).runtime.contains(&(zone, port, protocol))
        }
        #[zbus(name = "addPort")]
        async fn add_port(
            &self,
            zone: String,
            port: String,
            protocol: String,
            timeout: i32,
        ) -> Result<String, FwError> {
            // A slow answer, as while the password prompt shows.
            let slow = st(&self.0).slow;
            if slow {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            let mut s = st(&self.0);
            if s.deny {
                return Err(FwError::NotAuthorizedException(
                    "Not Authorized(polkit): org.fedoraproject.FirewallD1.config".into(),
                ));
            }
            assert_eq!(timeout, 0, "no time limit");
            let p = (zone.clone(), port.clone(), protocol.clone());
            if s.runtime.contains(&p) {
                return Err(FwError::Exception(format!(
                    "ALREADY_ENABLED: '{port}:{protocol}' already in '{zone}'"
                )));
            }
            s.runtime.push(p);
            Ok(zone)
        }
    }

    struct Config(Shared);
    #[interface(name = "org.fedoraproject.FirewallD1.config")]
    impl Config {
        #[zbus(name = "getZoneByName")]
        fn get_zone_by_name(&self, zone: String) -> Result<OwnedObjectPath, FwError> {
            if st(&self.0).deny {
                return Err(FwError::NotAuthorizedException(
                    "Not Authorized(polkit)".into(),
                ));
            }
            OwnedObjectPath::try_from(format!("{CONFIG_PATH}/zone/{zone}"))
                .map_err(|e| FwError::Exception(e.to_string()))
        }
    }

    struct ConfigZone(Shared, String);
    #[interface(name = "org.fedoraproject.FirewallD1.config.zone")]
    impl ConfigZone {
        #[zbus(name = "addPort")]
        fn add_port(&self, port: String, protocol: String) -> Result<(), FwError> {
            let mut s = st(&self.0);
            let p = (self.1.clone(), port.clone(), protocol.clone());
            if s.permanent.contains(&p) {
                return Err(FwError::Exception(format!(
                    "ALREADY_ENABLED: {port}:{protocol}"
                )));
            }
            s.permanent.push(p);
            Ok(())
        }
    }

    pub(crate) fn session_conf_bus() -> Result<TestBus, Box<dyn std::error::Error>> {
        let conf = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/a11y/session.conf");
        spawn_bus(&[&format!("--config-file={conf}")])
    }

    /// Serves the fake on `address`. The zones "home" and "public" have config objects.
    pub(crate) async fn fake(address: &str, state: Shared) -> zbus::Result<Connection> {
        let mut b = zbus::connection::Builder::address(address)
            .name(NAME)
            .serve_at(PATH, Main(state.clone()))
            .serve_at(PATH, Zone(state.clone()))
            .serve_at(CONFIG_PATH, Config(state.clone()));
        for z in ["home", "public"] {
            b = b.serve_at(
                format!("{CONFIG_PATH}/zone/{z}"),
                ConfigZone(state.clone(), z.into()),
            );
        }
        b.build().await
    }

    fn lo() -> Option<String> {
        if_addrs::get_if_addrs()
            .ok()?
            .into_iter()
            .find(|i| i.ip() == IpAddr::from([127, 0, 0, 1]))
            .map(|i| i.name)
    }

    /// IT-NET-010: the offer is the zone of the interface of the URL, else the default zone, with read-only calls
    /// (no `queryPort`). The open adds the port at runtime and in the permanent configuration of that zone. A port
    /// already there counts as added. A refused password gives false, and the next call in 5 s gets false with no
    /// prompt. One open at a time. A zone name that is not plain gets no offer and no open. Without firewalld, or in
    /// the Flatpak, there is no offer.
    #[tokio::test]
    async fn it_net_010_firewalld_offer_and_open() -> R {
        let bus = session_conf_bus()?;
        let lo = lo().ok_or("no interface with 127.0.0.1")?;
        let dir = tempfile::tempdir()?;
        let none = dir.path().join("none");
        let fw = || Firewall::new(Bus::Address(bus.address.clone()), &none, 47800);
        let local = IpAddr::from([127, 0, 0, 1]);
        let f = fw();
        assert_eq!(f.zone(local).await, None, "no firewalld on the bus");
        let e = f.open("home").await.err().ok_or("no firewalld: an error")?;
        assert!(e.starts_with("firewalld: "), "{e}");

        let state: Shared = Arc::default();
        st(&state).zones.insert(lo.clone(), "home".into());
        let _fake = fake(&bus.address, state.clone()).await?;
        assert_eq!(f.zone(local).await.as_deref(), Some("home"));
        assert!(
            st(&state)
                .calls
                .contains(&format!("getZoneOfInterface {lo}"))
        );
        assert_eq!(
            f.zone(IpAddr::from([192, 0, 2, 1])).await.as_deref(),
            Some("public")
        );

        st(&state).deny = true;
        assert_eq!(f.open("home").await, Ok(false), "password cancelled");
        st(&state).deny = false;
        assert_eq!(
            f.open("home").await,
            Ok(false),
            "no new prompt right after a refusal"
        );
        assert!(st(&state).runtime.is_empty());

        let f = fw();
        assert_eq!(f.open("home").await, Ok(true));
        let p = ("home".to_owned(), "47800".to_owned(), "tcp".to_owned());
        assert_eq!(st(&state).runtime, vec![p.clone()]);
        assert_eq!(st(&state).permanent, vec![p.clone()]);
        assert_eq!(
            f.open("home").await,
            Ok(true),
            "ALREADY_ENABLED is a success"
        );

        st(&state).slow = true;
        let (a, b) = tokio::join!(f.open("public"), f.open("public"));
        assert_eq!((a, b), (Ok(true), Ok(false)), "one open at a time");
        st(&state).slow = false;

        assert_eq!(f.open("a b").await, Ok(false));
        st(&state).zones.insert(lo.clone(), "zöne".into());
        assert_eq!(f.zone(local).await, None, "a zone name that is not plain");

        let flatpak = dir.path().join(".flatpak-info");
        std::fs::write(&flatpak, "")?;
        let f = Firewall::new(Bus::Address(bus.address.clone()), &flatpak, 47801);
        assert_eq!(f.zone(local).await, None);
        assert_eq!(f.open("home").await, Ok(false));
        assert!(!st(&state).runtime.iter().any(|r| r.1 == "47801"));
        Ok(())
    }
}
