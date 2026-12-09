//! sjuryggd: the sjurygg daemon (ARCHITECTURE.md §3).

mod backend;
// Linux desktop integration: D-Bus services of the session (not built on Windows).
#[cfg(unix)]
mod bus;
mod dbus_api;
mod devices;
mod discovery;
mod http;
mod image;
#[cfg(unix)]
mod inhibit;
#[cfg(unix)]
mod l10n;
mod manager;
#[cfg(unix)]
mod mpris;
#[cfg(unix)]
mod notify;
mod planner;
mod platform;
#[cfg(unix)]
mod servicemenu;
mod sessions;
mod settings;
mod sources;
mod subs;
#[cfg(unix)]
mod system;
/// Windows: no firewalld (REQ-NET-010 is for Linux). The type has no value, so the daemon offers no "Open Port" and
/// `OpenFirewallPort` answers false.
#[cfg(windows)]
mod system {
    pub enum Firewall {}

    impl Firewall {
        pub async fn zone(&self, _local: std::net::IpAddr) -> Option<String> {
            match *self {}
        }

        pub async fn open(&self, _zone: &str) -> Result<bool, String> {
            match *self {}
        }
    }
}
mod transcode;
mod webfetch;
mod webrelay;
mod weburl;
mod youtube;

use std::process::ExitCode;

use tokio::sync::mpsc;

#[tokio::main]
async fn main() -> ExitCode {
    // Before the bus and the log: `--version` must not start a second daemon.
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [] => {}
        [a] if a == "--version" => {
            println!("sjuryggd {}", sjurygg_dbus::VERSION);
            return ExitCode::SUCCESS;
        }
        _ => {
            eprintln!("usage: sjuryggd [--version]");
            return ExitCode::from(2);
        }
    }
    init_logging();
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e}");
            eprintln!("sjuryggd: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), String> {
    let path = settings::default_path().ok_or(settings::NO_HOME)?;
    let shared = dbus_api::Shared::new(settings::Store::load(path));
    // REQ-ARC-004: the one SDK context for discovery and all FCast devices.
    backend::fcast_context()?;
    // ponytail: a new port setting takes effect at the next start of the daemon (REQ-NET-005).
    let http = http::Http::new(dbus_api::lock(&shared.settings).get().port);
    let (session_tx, session_rx) = mpsc::channel(16);
    #[cfg(unix)]
    let flatpak_info = std::path::Path::new("/.flatpak-info");
    let desktop = manager::Desktop {
        #[cfg(unix)]
        mpris: Some(bus::Bus::Session),
        #[cfg(unix)]
        inhibit: Some(inhibit::Inhibitor::spawn(
            bus::Bus::Session,
            bus::Bus::System,
            flatpak_info,
        )),
        #[cfg(unix)]
        notify: Some(notify::Notifier::new(
            bus::Bus::Session,
            flatpak_info,
            &std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
            &sjurygg_dbus::search_dirs(),
        )),
    };
    #[cfg(unix)]
    let _ = shared
        .firewall
        .set(std::sync::Arc::new(system::Firewall::new(
            bus::Bus::System,
            flatpak_info,
            dbus_api::lock(&shared.settings).get().port,
        )));
    tokio::spawn(manager::run(session_rx, shared.clone(), http, desktop));
    #[cfg(windows)]
    let calls = serve_pipe(shared.clone(), session_tx)?;
    #[cfg(unix)]
    let builder = sjurygg_dbus::zbus::connection::Builder::session();
    #[cfg(unix)]
    let conn = dbus_api::serve(builder, shared.clone(), session_tx)
        .await
        .map_err(|e| {
            format!(
                "cannot serve {} on the session bus: {e}",
                sjurygg_dbus::APP_ID
            )
        })?;

    // REQ-FMI-020: the Dolphin service menu follows DevicesChanged.
    #[cfg(unix)]
    if let Some(dir) = servicemenu::default_dir() {
        tokio::spawn(servicemenu::run(conn.clone(), dir));
    }
    // After the bus name is ours: no other daemon of this user runs and uses the folders.
    if let Some(dir) = transcode::runtime_dir() {
        let n = transcode::remove_stale(&dir);
        if n > 0 {
            tracing::info!("deleted {n} stale transcode folders");
        }
    }

    let (tx, mut rx) = mpsc::channel(discovery::QUEUE);
    let _discovery = discovery::start(tx)?;
    #[cfg(unix)]
    let calls = sjurygg_dbus::zbus::MessageStream::from(&conn);
    let idle = dbus_api::idle_exit(calls, shared.clone(), IDLE_LIMIT, dbus_api::exe_replaced);
    tokio::pin!(idle);
    loop {
        tokio::select! {
            ev = rx.recv() => {
                // The discovery tasks ended: no daemon without discovery.
                let ev = ev.ok_or("discovery stopped")?;
                if on_discovery(&shared, ev) {
                    dbus_api::emit_devices_changed(&shared.peers).await;
                }
            }
            end = &mut idle => {
                match end {
                    dbus_api::IdleEnd::Limit => {
                        tracing::info!("no session and no call for {} s: exit", IDLE_LIMIT.as_secs());
                    }
                    dbus_api::IdleEnd::Replaced => {
                        tracing::info!("an update replaced the program file, and no session runs: exit");
                    }
                }
                return Ok(());
            }
        }
    }
}

/// Windows (ARCHITECTURE.md §4, B6): makes the first instance of the pipe of this user and serves each client on its
/// own peer connection. Fails when the pipe exists: another daemon runs, or another program has the name. The method
/// calls of all clients come out of the stream, for `idle_exit`.
#[cfg(windows)]
fn serve_pipe(
    shared: std::sync::Arc<dbus_api::Shared>,
    sessions: mpsc::Sender<dbus_api::ManagerCommand>,
) -> Result<
    impl futures_util::Stream<Item = sjurygg_dbus::zbus::Result<sjurygg_dbus::zbus::Message>> + Unpin,
    String,
> {
    let sid = sjurygg_win::user_sid().map_err(|e| format!("cannot read the user SID: {e}"))?;
    let name = sjurygg_win::pipe_name(&sid);
    let mut server = sjurygg_win::pipe_server(&name, &sid, true)
        .map_err(|e| format!("cannot make the pipe (another sjuryggd runs?): {e}"))?;
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let connected = server.connect().await;
            // The next instance before this one is served, so a client never finds no pipe (the tokio pattern).
            let next = match sjurygg_win::pipe_server(&name, &sid, false) {
                Ok(n) => n,
                Err(e) => {
                    // A daemon without a pipe cannot get new clients; the next client starts a new daemon.
                    // The tools end with the daemon (job objects).
                    tracing::error!("no new pipe instance, sjuryggd exits: {e}");
                    std::process::exit(1);
                }
            };
            let client = std::mem::replace(&mut server, next);
            if let Err(e) = connected {
                tracing::debug!("pipe connect failed: {e}");
                continue;
            }
            // B6: the access list admits only this user. A second check, of the process at the other end.
            match sjurygg_win::client_sid(&client) {
                Ok(s) if s == sid => {}
                other => {
                    tracing::warn!("pipe client refused: not this user ({other:?})");
                    continue;
                }
            }
            let (shared, sessions, tx) = (shared.clone(), sessions.clone(), tx.clone());
            tokio::spawn(async move {
                if let Err(e) = dbus_api::serve_peer(client, shared, sessions, tx).await {
                    tracing::debug!("pipe client: {e}");
                }
            });
        }
    });
    Ok(Box::pin(futures_util::stream::unfold(rx, |mut rx| async {
        rx.recv().await.map(|m| (Ok(m), rx))
    })))
}

/// REQ-ARC-003: the daemon exits this long after the last session ends.
const IDLE_LIMIT: std::time::Duration = std::time::Duration::from_secs(600);

/// Applies one discovery event to the registry. True when the device list changed.
fn on_discovery(shared: &dbus_api::Shared, ev: discovery::Event) -> bool {
    match ev {
        // Only LAN addresses. ponytail: the interface list is read for each announce; keep it
        // when a flood makes that slow.
        discovery::Event::Up(d) => devices::on_lan(d, &devices::lan())
            .is_some_and(|d| dbus_api::lock(&shared.registry).upsert(d)),
        discovery::Event::Down(id) => dbus_api::lock(&shared.registry).remove_discovered(&id),
    }
}

/// Logs to the journal (ARCHITECTURE.md §8.2). Without a journal, logs go nowhere. Windows: to
/// `%LOCALAPPDATA%\sjurygg\sjuryggd.log` ([`platform::LogFile`]), else to stderr.
fn init_logging() {
    use tracing_subscriber::Layer;
    use tracing_subscriber::layer::SubscriberExt;
    #[cfg(windows)]
    {
        let filter = tracing_subscriber::filter::LevelFilter::INFO;
        let file = std::env::var_os("LOCALAPPDATA")
            .map(|d| std::path::PathBuf::from(d).join("sjurygg"))
            .filter(|d| d.is_absolute())
            .map(|d| platform::LogFile::open(&d));
        let layer = match file {
            Some(Ok(f)) => tracing_subscriber::fmt::layer()
                .with_writer(std::sync::Mutex::new(f))
                .with_filter(filter)
                .boxed(),
            other => {
                if let Some(Err(e)) = other {
                    eprintln!("sjuryggd: the log file does not open, the log goes to stderr: {e}");
                }
                tracing_subscriber::fmt::layer()
                    .with_writer(std::io::stderr)
                    .with_filter(filter)
                    .boxed()
            }
        };
        let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layer));
    }
    #[cfg(unix)]
    if let Ok(layer) = tracing_journald::layer() {
        let layer = layer.with_filter(tracing_subscriber::filter::LevelFilter::INFO);
        let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layer));
    }
}
