//! IT-ARC-002 (REQ-ARC-002): with no daemon, the first call to the name starts `sjuryggd` through the service file.
//! A private `dbus-daemon` with a temporary service folder. The daemon runs in a network namespace with only
//! loopback (`unshare -rn`, then `ip link set lo up`), so that its discovery sends nothing on the LAN, and with a temporary home.
#![cfg(feature = "it")]

use std::io::BufRead;
use std::process::{Command, Stdio};
use std::time::Duration;

use sjurygg_dbus::Daemon1Proxy;
use sjurygg_dbus::zbus::{self, fdo};

type R = Result<(), Box<dyn std::error::Error>>;

/// Kills the process when the test ends.
struct Kill(u32);
impl Drop for Kill {
    fn drop(&mut self) {
        let _ = Command::new("kill").arg(self.0.to_string()).status();
    }
}

/// The first program `name` in `PATH`, then in `extra`.
fn find(name: &str, extra: &[&str]) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(extra.iter().map(std::path::PathBuf::from))
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// The programs of the test: `unshare`, `ip` and `dbus-daemon`, or the reason to skip it.
fn tools() -> Result<(std::path::PathBuf, std::path::PathBuf), String> {
    let unshare = find("unshare", &[]).ok_or("no unshare")?;
    let ip = find("ip", &["/usr/sbin", "/sbin"]).ok_or("no ip")?;
    find("dbus-daemon", &[]).ok_or("no dbus-daemon")?;
    let ok = Command::new(&unshare)
        .args(["-rn", "true"])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        return Err("unprivileged user namespaces are off (unshare -rn true failed)".into());
    }
    Ok((unshare, ip))
}

#[tokio::test(flavor = "multi_thread")]
async fn it_arc_002_first_call_starts_the_daemon() -> R {
    let (unshare, ip) = match tools() {
        Ok(t) => t,
        Err(why) => {
            eprintln!("SKIP it_arc_002_first_call_starts_the_daemon: {why}");
            return Ok(());
        }
    };
    let dir = tempfile::tempdir()?;
    let services = dir.path().join("services");
    let home = dir.path().join("home");
    let runtime = dir.path().join("run");
    for d in [&services, &home, &runtime] {
        std::fs::create_dir_all(d)?;
    }
    std::fs::set_permissions(
        &runtime,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )?;
    // The service file of the repository, with the test binary in Exec.
    let file = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../integrations/desktop/io.github.wireless_cable.Sjurygg.service"
    ))?;
    // A new network namespace has loopback down, and mDNS needs it. `ip` needs root in the namespace; then a second
    // user namespace gives the user ID back, because the bus checks it (EXTERNAL).
    let (uid, gid) = (
        String::from_utf8(Command::new("id").arg("-u").output()?.stdout)?,
        String::from_utf8(Command::new("id").arg("-g").output()?.stdout)?,
    );
    let (uid, gid) = (uid.trim(), gid.trim());
    let (unshare, ip) = (unshare.display(), ip.display());
    let exec = format!(
        "Exec={unshare} -rn /bin/sh -c '{ip} link set lo up && exec {unshare} -U --map-user={uid} --map-group={gid} {}'",
        env!("CARGO_BIN_EXE_sjuryggd")
    );
    assert!(file.contains("Exec=/usr/bin/sjuryggd"));
    std::fs::write(
        services.join("io.github.wireless_cable.Sjurygg.service"),
        file.replace("Exec=/usr/bin/sjuryggd", &exec),
    )?;
    let socket = dir.path().join("bus");
    let address = format!("unix:path={}", socket.display());
    let config = dir.path().join("bus.conf");
    std::fs::write(
        &config,
        format!(
            "<busconfig><type>session</type><listen>{address}</listen><servicedir>{}</servicedir>\
             <policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/>\
             <allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>",
            services.display()
        ),
    )?;
    // The activated daemon gets this environment: both buses are the private one.
    let mut bus = Command::new("dbus-daemon")
        .arg(format!("--config-file={}", config.display()))
        .args(["--nofork", "--print-address"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("DBUS_SESSION_BUS_ADDRESS", &address)
        .env("DBUS_SYSTEM_BUS_ADDRESS", &address)
        .stdout(Stdio::piped())
        .spawn()?;
    let _bus = Kill(bus.id());
    let mut line = String::new();
    std::io::BufReader::new(bus.stdout.take().ok_or("no stdout")?).read_line(&mut line)?;
    let conn = zbus::connection::Builder::address(address.as_str())
        .build()
        .await?;
    let dbus = fdo::DBusProxy::new(&conn).await?;
    let name = zbus::names::BusName::try_from(sjurygg_dbus::APP_ID)?;
    assert!(
        !dbus.name_has_owner(name.clone()).await?,
        "a daemon runs before the call"
    );
    // The call of `sjurygg devices`.
    let rows = tokio::time::timeout(Duration::from_secs(20), async {
        Daemon1Proxy::new(&conn).await?.list_devices().await
    })
    .await??;
    let pid = dbus.get_connection_unix_process_id(name.clone()).await?;
    let _daemon = Kill(pid);
    let exe = std::fs::read_link(format!("/proc/{pid}/exe"))?;
    assert_eq!(exe, std::path::Path::new(env!("CARGO_BIN_EXE_sjuryggd")));
    assert!(rows.is_empty(), "no device in an empty network: {rows:?}");
    Ok(())
}
