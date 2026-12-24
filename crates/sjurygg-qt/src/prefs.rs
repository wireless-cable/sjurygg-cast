//! The preferences window of KDE Plasma (REQ-SET-001, mockup 8 part B): the `Prefs` object for `qml/PrefsWindow.qml`. The
//! values, their ranges and their texts come from `sjurygg_ui_model::prefs`, as in the GTK window. Each change goes to
//! the daemon at once (`SetSetting`, `SetDeviceLimit`). The daemon checks each value. A refused value shows in a
//! notification, and the window reads the settings again.

use core::pin::Pin;
use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use cxx_qt::{CxxQtType, Threading};
use cxx_qt_lib::{QString, QStringList};
use futures_util::StreamExt;
use sjurygg_dbus::zbus::Variant;
use sjurygg_dbus::{Daemon1Proxy, DeviceRow, Error, keys};
use sjurygg_ui_model::prefs::{self as model, Values};

use crate::bridge::qobject;
use crate::player::{RUNTIME, list};
use crate::tr;

/// The bus name of the one Qt preferences window in the session.
pub const BUS_NAME: &str = "io.github.wireless_cable.Sjurygg.QtPreferences";

/// The first calls wait this long for the daemon, as in the GTK window.
const FIRST_CALL_LIMIT: Duration = Duration::from_secs(5);

/// The devices and their limits, as the window shows them.
type Shown = (Vec<DeviceRow>, HashMap<String, (u32, u64)>);

#[derive(Default)]
pub struct Inner {
    daemon: Option<Daemon1Proxy<'static>>,
    shown: Option<Shown>,
    /// The D-Bus task runs: "Try Again" then only reads the settings again, and D-Bus activation starts the daemon.
    live: bool,
}

#[derive(Default)]
pub struct PrefsRust {
    pub(crate) ready: bool,
    pub(crate) down: QString,
    pub(crate) open_window: bool,
    pub(crate) already_playing: i32,
    pub(crate) images_manual: bool,
    pub(crate) image_seconds: i32,
    pub(crate) image_transition: i32,
    pub(crate) cpu_only: bool,
    pub(crate) burn_in: bool,
    pub(crate) port: i32,
    pub(crate) port_min: i32,
    pub(crate) image_seconds_max: i32,
    pub(crate) bitrate_max: i32,
    pub(crate) devices: QStringList,
    pub(crate) device_subtitles: QStringList,
    pub(crate) self_check: bool,
    inner: Inner,
}

/// The second line of a device: the address of a manual device, and the limit.
fn subtitle(d: &DeviceRow, limit: (u32, u64)) -> String {
    d.added_address()
        .map(str::to_owned)
        .into_iter()
        .chain([model::limit_text(limit, tr)])
        .collect::<Vec<_>>()
        .join(" · ")
}

fn int(v: impl TryInto<i32>) -> i32 {
    v.try_into().unwrap_or(i32::MAX)
}

impl qobject::Prefs {
    pub fn start(mut self: Pin<&mut Self>) {
        crate::LOADED.store(true, std::sync::atomic::Ordering::Relaxed);
        let qt = self.qt_thread();
        crate::player::on_show(move |_| {
            let _ = qt.queue(|p| p.raise_window());
        });
        self.as_mut()
            .set_self_check(crate::SELF_CHECK.load(std::sync::atomic::Ordering::Relaxed));
        self.as_mut().set_port_min(i32::from(keys::PORT_MIN));
        self.as_mut()
            .set_image_seconds_max(int(keys::IMAGE_SECONDS_MAX));
        // The spin box counts tenths of Mbit/s.
        self.as_mut()
            .set_bitrate_max(int(keys::LIMIT_BITRATE_MAX / 100_000));
        // The defaults of the daemon, until it answers.
        self.as_mut().show_values(&Values::default());
        self.connect();
    }

    /// Connects to sjuryggd and shows the settings and the devices. Then it follows the daemon: the devices again on
    /// each `DevicesChanged`, the banner when the daemon leaves the bus, and all values again when it is back. No call
    /// goes to a daemon that left, so the window does not start one by D-Bus activation; "Try Again" does.
    fn connect(mut self: Pin<&mut Self>) {
        let Some(rt) = RUNTIME.get() else {
            return;
        };
        if std::mem::replace(&mut self.as_mut().rust_mut().get_mut().inner.live, true) {
            return;
        }
        let qt = self.qt_thread();
        rt.spawn(async move {
            let first = tokio::time::timeout(FIRST_CALL_LIMIT, async {
                let conn = zbus::Connection::session().await?;
                let daemon = Daemon1Proxy::new(&conn).await?;
                let owner = zbus::fdo::DBusProxy::new(&conn)
                    .await?
                    .receive_name_owner_changed_with_args(&[(0, sjurygg_dbus::APP_ID)])
                    .await?;
                let changes = daemon.receive_devices_changed().await?;
                let settings = daemon.get_settings().await?;
                Ok::<_, Error>((daemon, owner, changes, settings))
            })
            .await;
            let (daemon, mut owner, mut changes, settings) = match first {
                Ok(Ok(d)) => d,
                Ok(Err(e)) => {
                    let _ = qt.queue(move |p| p.down_at_start(&format!("{e:?}")));
                    return;
                }
                Err(_) => {
                    let _ = qt.queue(|p| p.down_at_start("no answer in 5 s"));
                    return;
                }
            };
            let first = qt.queue(move |mut p| {
                p.as_mut().rust_mut().get_mut().inner.daemon = Some(daemon);
                p.as_mut().show_up();
                p.as_mut().show_values(&Values::from_settings(&settings));
                p.refresh();
            });
            if first.is_err() {
                return;
            }
            loop {
                let sent = tokio::select! {
                    Some(_) = changes.next() => qt.queue(|p| p.refresh()),
                    Some(c) = owner.next() => match c.args() {
                        Ok(a) if a.new_owner().is_none() => {
                            qt.queue(|p| p.show_down("sjuryggd left the bus"))
                        }
                        Ok(_) => qt.queue(|p| p.reload()),
                        Err(_) => continue,
                    },
                    else => break,
                };
                if sent.is_err() {
                    return;
                }
            }
            let _ = qt.queue(|mut p| p.as_mut().rust_mut().get_mut().inner.live = false);
        });
    }

    /// Calls the daemon on the runtime, then `then` on the Qt thread with the result. No daemon: no call.
    fn call<T, F>(
        self: Pin<&mut Self>,
        f: impl FnOnce(Daemon1Proxy<'static>) -> F + Send + 'static,
        then: impl FnOnce(Pin<&mut Self>, Result<T, Error>) + Send + 'static,
    ) where
        T: Send + 'static,
        F: Future<Output = Result<T, Error>> + Send + 'static,
    {
        let (Some(rt), Some(d)) = (RUNTIME.get(), self.rust().inner.daemon.clone()) else {
            return;
        };
        let qt = self.qt_thread();
        rt.spawn(async move {
            let r = f(d).await;
            let _ = qt.queue(move |p| then(p, r));
        });
    }

    /// Sends one setting. A refused value shows in a notification, and the window shows the settings of the daemon
    /// again.
    fn set(self: Pin<&mut Self>, key: &'static str, value: Variant<'static>) {
        self.call(
            move |d| async move { d.set_setting(key, &value).await },
            move |mut p, r| {
                if let Err(e) = r {
                    p.as_mut().refused(key, &e);
                    p.reload();
                }
            },
        );
    }

    /// The notification of a refused call. `InvalidArgument` has an English detail: the window says the range itself.
    fn refused(self: Pin<&mut Self>, key: &str, e: &Error) {
        let text = match e {
            Error::InvalidArgument(_) => model::refused_text(key, tr),
            e => sjurygg_ui_model::explain(e, tr),
        };
        self.notice(QString::from(&text));
    }

    fn show_down(mut self: Pin<&mut Self>, reason: &str) {
        eprintln!("sjurygg-qt: {reason}");
        self.as_mut().set_ready(false);
        self.set_down(QString::from(&tr(sjurygg_ui_model::NOT_RUNNING)));
    }

    fn show_up(mut self: Pin<&mut Self>) {
        self.as_mut().set_down(QString::default());
        self.set_ready(true);
    }

    fn down_at_start(mut self: Pin<&mut Self>, reason: &str) {
        self.as_mut().rust_mut().get_mut().inner.live = false;
        self.show_down(reason);
    }

    pub fn retry(self: Pin<&mut Self>) {
        if self.rust().inner.live {
            self.reload();
        } else {
            self.connect();
        }
    }

    /// Reads all values again: after a refused value, and when the daemon is back.
    fn reload(self: Pin<&mut Self>) {
        self.call(
            |d| async move { d.get_settings().await },
            |mut p, r| match r {
                Ok(s) => {
                    p.as_mut().show_up();
                    p.as_mut().show_values(&Values::from_settings(&s));
                    p.as_mut().rust_mut().get_mut().inner.shown = None;
                    p.refresh();
                }
                Err(e) => p.show_down(&format!("{e:?}")),
            },
        );
    }

    fn show_values(mut self: Pin<&mut Self>, v: &Values) {
        self.as_mut().set_open_window(v.open_window);
        self.as_mut().set_already_playing(int(v.already_playing));
        self.as_mut().set_images_manual(v.image_seconds == 0);
        self.as_mut()
            .set_image_seconds(int(if v.image_seconds == 0 {
                model::IMAGE_SECONDS_DEFAULT
            } else {
                v.image_seconds
            }));
        self.as_mut().set_image_transition(int(v.image_transition));
        self.as_mut().set_cpu_only(v.cpu_only);
        self.as_mut().set_burn_in(v.burn_in);
        self.set_port(i32::from(v.port));
    }

    fn refresh(self: Pin<&mut Self>) {
        self.call(
            |d| async move { Ok((d.list_devices().await?, d.get_device_limits().await?)) },
            |mut p, r: Result<Shown, Error>| match r {
                Ok(mut shown) => {
                    shown.0.sort_by_cached_key(|d| d.sort_key());
                    // The rows stay when nothing changed, so that an open row and its focus stay too.
                    if p.rust().inner.shown.as_ref() != Some(&shown) {
                        p.as_mut().show_devices(shown);
                    }
                }
                Err(e) => p.notice(QString::from(&sjurygg_ui_model::explain(&e, tr))),
            },
        );
    }

    fn show_devices(mut self: Pin<&mut Self>, shown: Shown) {
        let (devices, limits) = &shown;
        let limit = |d: &DeviceRow| limits.get(&d.id).copied().unwrap_or((0, 0));
        let subtitles = list(devices.iter().map(|d| subtitle(d, limit(d))));
        let names = list(devices.iter().map(|d| d.name.clone()));
        // The rows are made again: an empty list first, also when the names did not change.
        self.as_mut().set_devices(QStringList::default());
        self.as_mut().set_device_subtitles(subtitles);
        self.as_mut().rust_mut().get_mut().inner.shown = Some(shown);
        self.set_devices(names);
    }

    /// The device of row `index` and its limit as the daemon has it.
    fn device(&self, index: i32) -> Option<(DeviceRow, (u32, u64))> {
        let (devices, limits) = self.rust().inner.shown.as_ref()?;
        let d = devices.get(usize::try_from(index).ok()?)?;
        Some((d.clone(), limits.get(&d.id).copied().unwrap_or((0, 0))))
    }

    pub fn device_heights(&self, index: i32) -> QStringList {
        let current = self.device(index).map_or(0, |(_, l)| l.0);
        list(model::heights(current).into_iter().map(|h| match h {
            0 => tr("No limit"),
            h => tr("{height}p").replace("{height}", &h.to_string()),
        }))
    }

    pub fn device_height(&self, index: i32) -> i32 {
        let current = self.device(index).map_or(0, |(_, l)| l.0);
        int(model::heights(current)
            .iter()
            .position(|h| *h == current)
            .unwrap_or(0))
    }

    /// The bit rate limit in tenths of Mbit/s.
    pub fn device_bitrate(&self, index: i32) -> i32 {
        let b = self.device(index).map_or(0, |(_, l)| l.1);
        // The spin box range keeps the value in i32.
        (model::mbit(b) * 10.0).round() as i32
    }

    pub fn device_manual(&self, index: i32) -> bool {
        self.device(index).is_some_and(|(d, _)| d.is_manual())
    }

    /// The name of the device in row `index`, for the Remove dialog.
    pub fn device_name(&self, index: i32) -> QString {
        QString::from(&self.device(index).map(|(d, _)| d.name).unwrap_or_default())
    }

    /// The ID of the device in row `index`, for the Remove dialog.
    pub fn device_id(&self, index: i32) -> QString {
        QString::from(&self.device(index).map(|(d, _)| d.id).unwrap_or_default())
    }

    pub fn change_height(self: Pin<&mut Self>, index: i32, at: i32) {
        let Some((_, (h, b))) = self.device(index) else {
            return;
        };
        let h = usize::try_from(at)
            .ok()
            .and_then(|i| model::heights(h).get(i).copied())
            .unwrap_or(0);
        self.send_limit(index, (h, b));
    }

    pub fn change_bitrate(self: Pin<&mut Self>, index: i32, tenths: i32) {
        let Some((_, (h, _))) = self.device(index) else {
            return;
        };
        self.send_limit(index, (h, model::bitrate(f64::from(tenths) / 10.0)));
    }

    /// One part of the limit changed: the call sends the other part as the daemon has it, so that a bit rate between
    /// two steps of the spin box stays.
    fn send_limit(self: Pin<&mut Self>, index: i32, (h, b): (u32, u64)) {
        let Some((d, _)) = self.device(index) else {
            return;
        };
        let id = d.id.clone();
        self.call(
            move |p| async move { p.set_device_limit(&id, h, b).await },
            move |mut p, r| match r {
                Ok(()) => {
                    let inner = &mut p.as_mut().rust_mut().get_mut().inner;
                    let Some((devices, limits)) = inner.shown.as_mut() else {
                        return;
                    };
                    // The next refresh compares with the new limit.
                    limits.insert(d.id, (h, b));
                    limits.retain(|_, l| *l != (0, 0));
                    let limit = |d: &DeviceRow| limits.get(&d.id).copied().unwrap_or((0, 0));
                    let subtitles = list(devices.iter().map(|d| subtitle(d, limit(d))));
                    p.set_device_subtitles(subtitles);
                }
                // The rows show the limits of the daemon again.
                Err(e) => {
                    p.as_mut().refused(model::LIMIT, &e);
                    p.as_mut().rust_mut().get_mut().inner.shown = None;
                    p.refresh();
                }
            },
        );
    }

    /// RemoveDevice after the user said yes. The daemon sends `DevicesChanged`, and the list follows it.
    pub fn remove_device(self: Pin<&mut Self>, id: &QString) {
        let id = id.to_string();
        self.call(
            move |p| async move { p.remove_device(&id).await },
            |p, r| {
                if let Err(e) = r {
                    p.notice(QString::from(&sjurygg_ui_model::explain(&e, tr)));
                }
            },
        );
    }

    pub fn add_device(self: Pin<&mut Self>, text: &QString) {
        let text = text.to_string().trim().to_owned();
        if text.is_empty() {
            return;
        }
        if self.rust().inner.daemon.is_none() {
            return self.notice(QString::from(&tr(sjurygg_ui_model::NOT_RUNNING)));
        }
        self.call(
            move |p| async move { p.add_device(&text).await },
            |mut p, r| match r {
                Ok(_) => {
                    p.as_mut().added();
                    p.notice(QString::from(&tr("Device added")));
                }
                Err(e) => p.notice(QString::from(&sjurygg_ui_model::explain(&e, tr))),
            },
        );
    }

    pub fn change_open_window(mut self: Pin<&mut Self>, on: bool) {
        self.as_mut().set_open_window(on);
        self.set(keys::OPEN_WINDOW, Variant::from(on));
    }

    pub fn change_already_playing(mut self: Pin<&mut Self>, index: i32) {
        self.as_mut().set_already_playing(index);
        let mode = model::already_playing(u32::try_from(index).unwrap_or(0));
        self.set(keys::ALREADY_PLAYING, Variant::from(mode));
    }

    pub fn change_images(mut self: Pin<&mut Self>, manual: bool, seconds: i32) {
        self.as_mut().set_images_manual(manual);
        self.as_mut().set_image_seconds(seconds);
        let v = model::image_advance(manual, f64::from(seconds));
        self.set(keys::IMAGE_ADVANCE, Variant::from(v));
    }

    pub fn change_image_transition(mut self: Pin<&mut Self>, index: i32) {
        self.as_mut().set_image_transition(index);
        // A negative index cannot come from the drop-down; it gives the default.
        let t = model::image_transition(u32::try_from(index).unwrap_or(u32::MAX));
        self.set(keys::IMAGE_TRANSITION, Variant::from(t));
    }

    pub fn change_gpu(mut self: Pin<&mut Self>, cpu_only: bool) {
        self.as_mut().set_cpu_only(cpu_only);
        let v = if cpu_only { "cpu_only" } else { "auto" };
        self.set(keys::GPU, Variant::from(v));
    }

    pub fn change_burn_in(mut self: Pin<&mut Self>, on: bool) {
        self.as_mut().set_burn_in(on);
        self.set(keys::BURN_IN, Variant::from(on));
    }

    pub fn change_port(mut self: Pin<&mut Self>, port: i32) {
        self.as_mut().set_port(port);
        // The range of the spin box keeps the value in u16.
        self.set(keys::PORT, Variant::from(u16::try_from(port).unwrap_or(0)));
    }

    /// The same number text in every language: "0" and "0.5", not "0.0" and "0,5".
    pub fn decimal_text(&self, value: f64) -> QString {
        QString::from(&model::decimal_text(value))
    }

    pub fn tr(&self, text: &QString) -> QString {
        QString::from(&tr(&text.to_string()))
    }
}
