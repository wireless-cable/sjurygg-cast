//! The D-Bus side of the player window, for the GTK and the Qt window: the session list and the watch of one
//! session. The tasks run on a tokio runtime and send [`Event`]s to the window.

use std::collections::HashMap;

use futures_util::StreamExt;
use sjurygg_dbus::zbus::{self, fdo};
use sjurygg_dbus::zbus::{OwnedObjectPath, OwnedVariant};
use sjurygg_dbus::{Daemon1Proxy, Error, Session1Proxy, SessionStatus};
use tokio::sync::mpsc;

const DAEMON_PATH: &str = "/io/github/wireless_cable/Sjurygg";
const SESSION_IFACE: &str = "io.github.wireless_cable.Sjurygg.Session1";

/// One session of the daemon.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionRow {
    pub path: OwnedObjectPath,
    pub device: String,
    pub name: String,
}

/// The session to show: the wanted device (of a command line), else the shown session, else the first one. When the
/// wanted device shows, `wanted` becomes `None`: a later list change does not take the user's choice back.
pub fn pick(
    sessions: &[SessionRow],
    wanted: &mut Option<String>,
    shown: Option<&SessionRow>,
) -> Option<SessionRow> {
    let row = wanted
        .as_ref()
        .and_then(|w| sessions.iter().find(|r| r.device == *w))
        .or_else(|| shown.and_then(|s| sessions.iter().find(|r| r.path == s.path)))
        .or_else(|| sessions.first())
        .cloned();
    if row
        .as_ref()
        .is_some_and(|r| wanted.as_ref() == Some(&r.device))
    {
        *wanted = None;
    }
    row
}

/// The wanted device after the daemon left the bus: the shown device, so that it shows again when the daemon is back.
/// A device of a command line that did not show yet stays wanted.
pub fn wanted_after_down(wanted: Option<String>, shown: Option<SessionRow>) -> Option<String> {
    wanted.or(shown.map(|r| r.device))
}

/// What the D-Bus tasks tell the window.
pub enum Event {
    Sessions(Vec<SessionRow>),
    /// The status of the session that watch `generation` follows.
    Status(u64, SessionStatus),
    Error(u64, String, Vec<String>),
    /// A call of the user, or a read of the session, failed. The window gives the text (`explain`).
    CallFailed(u64, Error),
    Down(String),
}

/// Sends the session list now and after each change: a session object comes or goes, or the device names change.
/// When the daemon leaves the bus, it sends `Down` and waits until the daemon is back (`NameOwnerChanged`). No call
/// goes to a daemon that is not there, so this does not start one by D-Bus activation.
pub async fn follow_sessions(conn: zbus::Connection, events: mpsc::UnboundedSender<Event>) {
    let setup = async {
        let daemon = Daemon1Proxy::new(&conn).await?;
        let om = fdo::ObjectManagerProxy::builder(&conn)
            .destination(sjurygg_dbus::APP_ID)
            .path(DAEMON_PATH)
            .build()
            .await?;
        let bus = fdo::DBusProxy::new(&conn).await?;
        let owner = bus
            .receive_name_owner_changed_with_args(&[(0, sjurygg_dbus::APP_ID)])
            .await?;
        let added = om.receive_interfaces_added().await?;
        let removed = om.receive_interfaces_removed().await?;
        let names = daemon.receive_devices_changed().await?;
        Ok::<_, Error>((daemon, om, owner, added, removed, names))
    };
    let (daemon, om, mut owner, mut added, mut removed, mut names) = match setup.await {
        Ok(s) => s,
        Err(e) => {
            let _ = events.send(Event::Down(format!("{e:?}")));
            return;
        }
    };
    loop {
        let rows = sessions(&daemon, &om)
            .await
            .map_or_else(|e| Event::Down(format!("{e:?}")), Event::Sessions);
        if events.send(rows).is_err() {
            return;
        }
        let lost = tokio::select! {
            Some(_) = added.next() => false,
            Some(_) = removed.next() => false,
            Some(_) = names.next() => false,
            Some(c) = owner.next() => c.args().is_ok_and(|a| a.new_owner().is_none()),
            else => return,
        };
        if lost {
            if events
                .send(Event::Down("sjuryggd left the bus".into()))
                .is_err()
            {
                return;
            }
            loop {
                match owner.next().await {
                    Some(c) if c.args().is_ok_and(|a| a.new_owner().is_some()) => break,
                    Some(_) => {}
                    None => return,
                }
            }
        }
    }
}

/// The sessions, sorted by device name, with the device names of `ListDevices`.
async fn sessions(
    daemon: &Daemon1Proxy<'_>,
    om: &fdo::ObjectManagerProxy<'_>,
) -> Result<Vec<SessionRow>, Error> {
    let names: HashMap<String, String> = daemon
        .list_devices()
        .await?
        .into_iter()
        .map(|d| (d.id, d.name))
        .collect();
    let objects = om
        .get_managed_objects()
        .await
        .map_err(|e| Error::ZBus(e.into()))?;
    let mut rows: Vec<SessionRow> = objects
        .into_iter()
        .filter_map(|(path, ifaces)| {
            let props = ifaces.get(SESSION_IFACE)?;
            let device = String::try_from(props.get("Device")?.try_clone().ok()?).ok()?;
            let state = props
                .get("State")
                .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
                .unwrap_or_default();
            if matches!(state.as_str(), "stopped" | "failed") {
                return None;
            }
            let name = names
                .get(&device)
                .cloned()
                .unwrap_or_else(|| device.clone());
            Some(SessionRow { path, device, name })
        })
        .collect();
    rows.sort_by_cached_key(|r| (r.name.to_lowercase(), r.device.clone()));
    Ok(rows)
}

/// A failed read of the session: `None` when the session or the daemon is gone (the session list follows), else
/// the error for the user.
fn read_failed(e: &fdo::Error) -> Option<Error> {
    match e {
        fdo::Error::UnknownObject(_)
        | fdo::Error::UnknownInterface(_)
        | fdo::Error::ServiceUnknown(_)
        | fdo::Error::NameHasNoOwner(_) => None,
        e => Some(Error::ZBus(e.clone().into())),
    }
}

/// Follows one session: `GetAll` at the start, then the values of each `PropertiesChanged`. A property that the
/// signal only invalidates needs a new `GetAll`. It also forwards the `Error` signals.
pub async fn watch(
    proxy: Session1Proxy<'static>,
    generation: u64,
    events: mpsc::UnboundedSender<Event>,
) {
    let fail = |e: Error| {
        let _ = events.send(Event::CallFailed(generation, e));
    };
    let setup = async {
        let props = fdo::PropertiesProxy::builder(proxy.inner().connection())
            .destination(sjurygg_dbus::APP_ID)
            .path(proxy.inner().path().to_owned())
            .build()
            .await?;
        let changes = props.receive_properties_changed().await?;
        let errors = proxy.receive_error().await?;
        Ok::<_, zbus::Error>((props, changes, errors))
    };
    let (props, mut changes, mut errors) = match setup.await {
        Ok(s) => s,
        Err(e) => {
            return fail(Error::ZBus(e));
        }
    };
    let Ok(iface) = zbus::names::InterfaceName::try_from(SESSION_IFACE) else {
        return;
    };
    let mut values: HashMap<String, OwnedVariant> = HashMap::new();
    let mut read_all = true;
    loop {
        if read_all {
            match props.get_all(iface.clone()).await {
                Ok(p) => values = p,
                Err(e) => return read_failed(&e).map_or((), fail),
            }
        }
        if events
            .send(Event::Status(generation, crate::status_of(&values)))
            .is_err()
        {
            return;
        }
        read_all = tokio::select! {
            Some(c) = changes.next() => match c.args() {
                Ok(a) if a.interface_name().as_str() == SESSION_IFACE => {
                    for (k, v) in a.changed_properties() {
                        if let Ok(v) = v.try_to_owned() {
                            values.insert((*k).to_owned(), v);
                        }
                    }
                    !a.invalidated_properties().is_empty()
                }
                Ok(_) => false,
                Err(_) => true,
            },
            Some(e) = errors.next() => {
                if let Ok(a) = e.args() {
                    let args = a.args.iter().map(|s| (*s).to_owned()).collect();
                    if events.send(Event::Error(generation, a.code.to_owned(), args)).is_err() {
                        return;
                    }
                }
                false
            }
            else => return,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(n: u32, device: &str) -> SessionRow {
        SessionRow {
            path: sjurygg_dbus::session_path(n).try_into().unwrap_or_default(),
            device: device.into(),
            name: device.into(),
        }
    }

    #[test]
    fn ut_ui_010_pick() {
        let list = [row(1, "cast:a"), row(2, "cast:b")];
        // The wanted device wins, and it is wanted no more.
        let mut wanted = Some("cast:b".to_owned());
        assert_eq!(
            pick(&list, &mut wanted, Some(&list[0])),
            Some(list[1].clone())
        );
        assert_eq!(wanted, None);
        // A wanted device that has no session yet: the shown one stays, and the device stays wanted.
        let mut wanted = Some("cast:c".to_owned());
        assert_eq!(
            pick(&list, &mut wanted, Some(&list[1])),
            Some(list[1].clone())
        );
        assert_eq!(wanted.as_deref(), Some("cast:c"));
        // The shown session is gone: the first one.
        let mut none = None;
        assert_eq!(
            pick(&list, &mut none, Some(&row(9, "cast:z"))),
            Some(list[0].clone())
        );
        assert_eq!(pick(&[], &mut none, Some(&list[0])), None);
    }

    #[test]
    fn ut_ui_010_wanted_after_down() {
        let r = row(1, "cast:a");
        assert_eq!(
            wanted_after_down(None, Some(r.clone())).as_deref(),
            Some("cast:a")
        );
        assert_eq!(
            wanted_after_down(Some("cast:b".into()), Some(r)).as_deref(),
            Some("cast:b")
        );
        assert_eq!(wanted_after_down(None, None), None);
    }
}
