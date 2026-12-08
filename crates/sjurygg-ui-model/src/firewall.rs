//! The action of the error `FetchBlocked` for both player windows (REQ-NET-010, REQ-NET-011): the dialog text, the
//! commands and the call `Session1.OpenFirewallPort`.

use std::time::Duration;

use sjurygg_dbus::zbus::{self, OwnedObjectPath};
use sjurygg_dbus::{Error, ErrorAction, ErrorText, Session1Proxy, fill};

use crate::{NOT_RUNNING, n_};

/// The button of the error `FetchBlocked`.
pub const OPEN_PORT_ACTION: &str = n_("Open port…");
/// The title of the dialog.
pub const OPEN_THE_PORT: &str = n_("Open the port");
/// The button of the dialog that calls `OpenFirewallPort`.
pub const OPEN_PORT: &str = n_("Open Port");
/// The banner while `OpenFirewallPort` runs. A second open waits for its end.
pub const OPENING: &str = n_("Opening the port…");
/// The error code of the action.
pub const FETCH_BLOCKED: &str = "FetchBlocked";

/// The limit of `OpenFirewallPort` in the player. polkit asks for the password, and firewalld waits up to 60 s for
/// it. The daemon gives each firewalld call 90 s. So this call has its own connection and a limit of 2 minutes,
/// longer than the 25 s of the other calls.
pub const OPEN_LIMIT: Duration = Duration::from_secs(120);

/// A `FetchBlocked` with a valid port: the action of the banner is the dialog.
#[derive(Debug, Clone, PartialEq)]
pub struct Blocked {
    pub port: u16,
    /// The firewalld zone: `Some` only when the daemon can open the port. Checked by `fetch_blocked_args`.
    pub zone: Option<String>,
    /// The session that sent the error. `OpenFirewallPort` opens the zone of this session.
    pub path: OwnedObjectPath,
}

impl Blocked {
    /// `None` for an invalid port: then no commands show (the banner has only Close).
    pub fn new(args: &[String], path: OwnedObjectPath) -> Option<Self> {
        let (port, zone) = sjurygg_dbus::fetch_blocked_args(args)?;
        Some(Self {
            port,
            zone: zone.map(str::to_owned),
            path,
        })
    }

    /// The dialog of an error of the shown session (`path`). Not `FetchBlocked`, or an invalid port: `None`, and a
    /// `FetchBlocked` then gets the action Close (no commands).
    pub fn of_error(
        code: &str,
        args: &[String],
        path: Option<OwnedObjectPath>,
        text: &mut ErrorText,
    ) -> Option<Self> {
        if code != FETCH_BLOCKED {
            return None;
        }
        let b = path.and_then(|p| Self::new(args, p));
        if b.is_none() {
            text.action = ErrorAction::Dismiss;
        }
        b
    }

    /// The text of the dialog above the commands.
    pub fn why(&self, tr: impl Fn(&str) -> String) -> String {
        let p = self.port.to_string();
        let mut body = fill(
            &tr(
                "The TV gets the file from this PC on port {port}/tcp. Open this port in the firewall of this PC with one of these commands, then cast again.",
            ),
            &[("port", &p)],
        );
        if let Some(z) = &self.zone {
            body.push_str("\n\n");
            body.push_str(&fill(
                &tr(
                    "\"Open Port\" opens port {port}/tcp in the firewalld zone \"{zone}\" permanently. It asks for your password.",
                ),
                &[("port", &p), ("zone", z)],
            ));
        }
        body
    }

    /// The commands for each firewall, then the commands that close the port again. Commands are not translated.
    pub fn commands(&self, tr: impl Fn(&str) -> String) -> String {
        let zone = self.zone.as_deref();
        let mut text: Vec<String> = sjurygg_dbus::firewall_commands(self.port, zone)
            .iter()
            .map(|(firewall, lines)| format!("{firewall}:\n  {}", lines.replace('\n', "\n  ")))
            .collect();
        text.push(format!(
            "\n{}\n  {}",
            tr("To close the port again (firewalld):"),
            sjurygg_dbus::firewall_close_commands(self.port, zone).replace('\n', "\n  ")
        ));
        text.join("\n")
    }

    /// Calls `OpenFirewallPort` on a connection of its own with [`OPEN_LIMIT`]. `None`: no answer in the limit.
    pub async fn open(&self) -> Option<Result<bool, Error>> {
        let call = async {
            let conn = zbus::connection::Builder::session()
                .method_timeout(OPEN_LIMIT + Duration::from_secs(10))
                .build()
                .await?;
            Session1Proxy::builder(&conn)
                .path(self.path.clone())
                .build()
                .await?
                .open_firewall_port()
                .await
        };
        tokio::time::timeout(OPEN_LIMIT, call).await.ok()
    }

    /// The banner after [`Blocked::open`]. `None`: the runtime of the window is gone.
    pub fn result(
        &self,
        r: Option<Option<Result<bool, Error>>>,
        tr: impl Fn(&str) -> String,
    ) -> ErrorText {
        let closed = || tr("The port is still closed. Use the commands instead.");
        let (text, action) = match r {
            Some(Some(Ok(true))) => (
                fill(
                    &tr("Port {port}/tcp is open. Cast again."),
                    &[("port", &self.port.to_string())],
                ),
                ErrorAction::Dismiss,
            ),
            // A refused password, no polkit agent, or another open that runs: back to the commands.
            Some(Some(Ok(false))) => (closed(), ErrorAction::OpenPort),
            // The detail is English: it goes to the log, not into the translated text.
            Some(Some(Err(Error::Unavailable(why)))) => {
                eprintln!("sjurygg: OpenFirewallPort: {why}");
                (closed(), ErrorAction::OpenPort)
            }
            Some(Some(Err(e))) => (crate::explain(&e, &tr), ErrorAction::Dismiss),
            Some(None) => (
                tr("No answer from firewalld in 2 minutes. The port is probably still closed."),
                ErrorAction::OpenPort,
            ),
            None => (tr(NOT_RUNNING), ErrorAction::Dismiss),
        };
        ErrorText { text, action }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path() -> OwnedObjectPath {
        OwnedObjectPath::try_from("/io/github/wireless_cable/Sjurygg/session/1").unwrap_or_default()
    }

    /// REQ-NET-010, REQ-NET-011: the text, the commands and the result of the dialog in both windows.
    #[test]
    fn ut_net_010_dialog_and_result() {
        let a = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let mut t =
            sjurygg_dbus::error_text("FetchBlocked", &a(&["47800;x"]), "TV", false, str::to_owned);
        assert_eq!(t.action, ErrorAction::OpenPort);
        assert_eq!(
            Blocked::of_error("FetchBlocked", &a(&["47800;x"]), Some(path()), &mut t),
            None
        );
        assert_eq!(t.action, ErrorAction::Dismiss);
        let mut t =
            sjurygg_dbus::error_text("FetchBlocked", &a(&["47800"]), "TV", false, str::to_owned);
        assert!(Blocked::of_error("FetchBlocked", &a(&["47800"]), Some(path()), &mut t).is_some());
        assert_eq!(t.action, ErrorAction::OpenPort);
        assert_eq!(
            Blocked::of_error("ItemFailed", &a(&["47800"]), Some(path()), &mut t),
            None
        );
        let plain = Blocked::new(&a(&["47800"]), path());
        let b = Blocked::new(&a(&["47800", "firewalld", "home"]), path());
        let (Some(plain), Some(b)) = (plain, b) else {
            panic!("valid args");
        };
        assert_eq!(plain.zone, None);
        assert!(!plain.why(str::to_owned).contains("Open Port"));
        assert!(b.why(str::to_owned).ends_with(
            "\"Open Port\" opens port 47800/tcp in the firewalld zone \"home\" permanently. It asks for your password."
        ));
        let c = b.commands(str::to_owned);
        assert!(
            c.starts_with("firewalld:\n  sudo firewall-cmd --zone=home --add-port=47800/tcp\n  ")
        );
        assert!(c.ends_with(
            "To close the port again (firewalld):\n  sudo firewall-cmd --zone=home --remove-port=47800/tcp\n  \
             sudo firewall-cmd --zone=home --permanent --remove-port=47800/tcp"
        ));
        let r = |r| b.result(r, str::to_owned);
        assert_eq!(
            r(Some(Some(Ok(true)))),
            ErrorText {
                text: "Port 47800/tcp is open. Cast again.".into(),
                action: ErrorAction::Dismiss
            }
        );
        for refused in [Ok(false), Err(Error::Unavailable("no agent".into()))] {
            assert_eq!(
                r(Some(Some(refused))),
                ErrorText {
                    text: "The port is still closed. Use the commands instead.".into(),
                    action: ErrorAction::OpenPort
                }
            );
        }
        assert_eq!(r(Some(None)).action, ErrorAction::OpenPort);
        assert!(
            r(Some(None))
                .text
                .starts_with("No answer from firewalld in 2 minutes.")
        );
        assert_eq!(r(None).text, NOT_RUNNING);
    }
}
