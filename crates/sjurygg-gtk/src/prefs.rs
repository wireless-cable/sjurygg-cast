//! The preferences window of REQ-SET-001 (mockup 8, part B): the groups Playback, Conversion, Devices and Network.
//! Each change goes to the daemon at once (`SetSetting`, `SetDeviceLimit`). The daemon checks each value; a refused
//! value shows in a toast, and the window reads the settings again. "Keep PC awake" and the firewall row of the mockup
//! are not here: the daemon always keeps the PC awake (REQ-CST-030), and the player window offers "Open port…" when
//! a device does not fetch (REQ-NET-010, REQ-NET-011).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use futures_util::StreamExt;
use gtk::glib;
use sjurygg_dbus::zbus::Variant;
use sjurygg_dbus::zbus::fdo;
use sjurygg_dbus::{Daemon1Proxy, DeviceRow, Error, keys, zbus};
use tokio::runtime::Handle;

use crate::{FIRST_CALL_LIMIT, explain, on_rt, tr};
use sjurygg_ui_model::prefs::{self as model, Values};

const PREFS_ID: &str = "io.github.wireless_cable.Sjurygg.Preferences";

/// Starts the GApplication of the preferences window. A second start shows the open window.
pub fn run(rt: Handle) -> glib::ExitCode {
    let _context = rt.enter();
    let app = adw::Application::builder().application_id(PREFS_ID).build();
    app.connect_activate(move |app| match app.active_window() {
        Some(w) => w.present(),
        None => Prefs::build(app, rt.clone()),
    });
    app.run_with_args(&["sjurygg-gtk"])
}

/// The devices, their limits, and the rows that show them.
type Shown = (Vec<DeviceRow>, HashMap<String, (u32, u64)>);

/// A spin button sends its value this long after the last change: a press and hold of "+" sends one value.
const SETTLE: Duration = Duration::from_millis(300);

/// What the D-Bus task tells the window.
enum Event {
    DevicesChanged,
    /// sjuryggd left the bus (also its idle exit, REQ-ARC-003).
    Lost,
    /// sjuryggd is on the bus again.
    Back,
}

struct Prefs {
    rt: Handle,
    window: adw::ApplicationWindow,
    banner: adw::Banner,
    page: adw::PreferencesPage,
    toasts: adw::ToastOverlay,
    open_window: adw::SwitchRow,
    already_playing: adw::ComboRow,
    images: adw::ComboRow,
    image_row: adw::ActionRow,
    image_seconds: gtk::SpinButton,
    transition: adw::ComboRow,
    gpu: adw::ComboRow,
    burn_in: adw::SwitchRow,
    devices: adw::PreferencesGroup,
    device_rows: RefCell<Vec<gtk::Widget>>,
    shown: RefCell<Option<Shown>>,
    add: adw::EntryRow,
    port: gtk::SpinButton,
    daemon: RefCell<Option<Daemon1Proxy<'static>>>,
    /// True while the code sets widgets: their handlers then send nothing.
    setting: Cell<bool>,
    /// The D-Bus task runs: "Try Again" then only calls the daemon again, and D-Bus activation starts it.
    live: Cell<bool>,
}

/// Calls `f` [`SETTLE`] after the last change of `b` by the user. A change by the code (`setting`) calls nothing.
fn on_settled(p: &Rc<Prefs>, b: &gtk::SpinButton, f: impl Fn() + 'static) {
    let (p, n, f) = (p.clone(), Rc::new(Cell::new(0u32)), Rc::new(f));
    b.connect_value_changed(move |_| {
        if p.setting.get() {
            return;
        }
        n.set(n.get().wrapping_add(1));
        let (n, mine, f) = (n.clone(), n.get(), f.clone());
        glib::timeout_add_local_once(SETTLE, move || {
            if n.get() == mine {
                f();
            }
        });
    });
}

fn combo(title: &str, items: &[String]) -> adw::ComboRow {
    let items: Vec<&str> = items.iter().map(String::as_str).collect();
    adw::ComboRow::builder()
        .title(title)
        .model(&gtk::StringList::new(&items))
        .build()
}

/// A row with a spin button. `adw::SpinRow` (libadwaita 1.9) does not show in the AT-SPI tree, so a screen reader
/// cannot reach it (REQ-L10N-010): the spin button of this row has the title as its name.
fn spin(
    title: &str,
    subtitle: &str,
    (min, max, step): (f64, f64, f64),
) -> (adw::ActionRow, gtk::SpinButton) {
    let b = gtk::SpinButton::with_range(min, max, step);
    b.set_digits(if step < 1.0 { 1 } else { 0 });
    b.set_valign(gtk::Align::Center);
    b.update_property(&[gtk::accessible::Property::Label(title)]);
    let row = adw::ActionRow::builder().title(title).build();
    if !subtitle.is_empty() {
        row.set_subtitle(subtitle);
        b.update_property(&[gtk::accessible::Property::Description(subtitle)]);
    }
    b.set_width_chars(6);
    b.set_alignment(0.5);
    if step < 1.0 {
        // The same text in every language: "0" and "0.5", not "0.0" and "0,5".
        b.connect_output(|b| {
            b.set_text(&model::decimal_text(b.value()));
            glib::Propagation::Stop
        });
    }
    row.add_suffix(&b);
    // Tab stops on the spin button only.
    row.set_focusable(false);
    // The scrolled page shows only the focused spin button; this shows the whole row.
    let focus = crate::show_row_on_focus(&b, &row);
    // GTK selects the text on focus; the selection stays drawn after the focus left.
    // The controller belongs to the spin button: a weak reference, so that they do not keep each other.
    let spin = b.downgrade();
    focus.connect_leave(move |_| {
        if let Some(b) = spin.upgrade() {
            b.select_region(0, 0);
        }
    });
    (row, b)
}

impl Prefs {
    fn build(app: &adw::Application, rt: Handle) {
        let open_window = adw::SwitchRow::builder()
            .title(tr("Open player window when casting"))
            .build();
        let already_playing = combo(
            &tr("TV already playing"),
            &[tr("Ask"), tr("Add to queue"), tr("Replace")],
        );
        let images = combo(
            &tr("Images advance"),
            &[tr("Manually"), tr("After some seconds")],
        );
        let (image_row, image_seconds) = spin(
            &tr("Seconds per image"),
            "",
            (1.0, f64::from(keys::IMAGE_SECONDS_MAX), 1.0),
        );
        let transition = combo(
            &tr("Transition between images"),
            &[
                tr("None"),
                tr("Fade"),
                tr("Fade through black"),
                tr("Slide"),
                tr("Wipe"),
            ],
        );
        let playback = adw::PreferencesGroup::builder()
            .title(tr("Playback"))
            .build();
        playback.add(&open_window);
        playback.add(&already_playing);
        playback.add(&images);
        playback.add(&image_row);
        playback.add(&transition);

        let gpu = combo(&tr("Use GPU"), &[tr("Automatic"), tr("CPU only")]);
        let burn_in = adw::SwitchRow::builder()
            .title(tr("Burn in picture subtitles"))
            .build();
        let conversion = adw::PreferencesGroup::builder()
            .title(tr("Conversion"))
            .build();
        conversion.add(&gpu);
        conversion.add(&burn_in);

        let devices = adw::PreferencesGroup::builder()
            .title(tr("Devices"))
            .build();
        let add = crate::add_row();
        devices.add(&add);

        let (port_row, port) = spin(
            &tr("Streaming port"),
            &tr("The sjurygg service uses a new port after its next start."),
            (f64::from(keys::PORT_MIN), 65535.0, 1.0),
        );
        let network = adw::PreferencesGroup::builder()
            .title(tr("Network"))
            .build();
        network.add(&port_row);

        let page = adw::PreferencesPage::new();
        for g in [&playback, &conversion, &devices, &network] {
            page.add(g);
        }
        let banner = crate::down_banner();
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&page));
        let view = adw::ToolbarView::new();
        view.add_top_bar(&adw::HeaderBar::new());
        view.add_top_bar(&banner);
        view.set_content(Some(&toasts));
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title(tr("Preferences"))
            .default_width(480)
            .default_height(640)
            .content(&view)
            .build();
        let keys = gtk::ShortcutController::new();
        keys.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("Escape"),
            Some(gtk::NamedAction::new("window.close")),
        ));
        window.add_controller(keys);

        let p = Rc::new(Prefs {
            rt,
            window,
            banner,
            page,
            toasts,
            open_window,
            already_playing,
            images,
            image_row,
            image_seconds,
            transition,
            gpu,
            burn_in,
            devices,
            device_rows: RefCell::new(Vec::new()),
            shown: RefCell::new(None),
            add,
            port,
            daemon: RefCell::new(None),
            setting: Cell::new(false),
            live: Cell::new(false),
        });
        // The defaults of the daemon, until it answers.
        p.show(&Values::default());
        p.connect_widgets();
        p.page.set_sensitive(false);
        p.window.present();
        glib::spawn_future_local(p.connect());
    }

    fn connect_widgets(self: &Rc<Self>) {
        let p = self.clone();
        self.open_window.connect_active_notify(move |r| {
            p.set(keys::OPEN_WINDOW, Variant::from(r.is_active()));
        });
        let p = self.clone();
        self.already_playing.connect_selected_notify(move |r| {
            p.set(
                keys::ALREADY_PLAYING,
                Variant::from(model::already_playing(r.selected())),
            );
        });
        let p = self.clone();
        self.images.connect_selected_notify(move |_| p.set_image());
        let p = self.clone();
        on_settled(self, &self.image_seconds, move || p.set_image());
        let p = self.clone();
        self.transition.connect_selected_notify(move |r| {
            p.set(
                keys::IMAGE_TRANSITION,
                Variant::from(model::image_transition(r.selected())),
            );
        });
        let p = self.clone();
        self.gpu.connect_selected_notify(move |r| {
            p.set(
                keys::GPU,
                Variant::from(if r.selected() == 1 {
                    "cpu_only"
                } else {
                    "auto"
                }),
            );
        });
        let p = self.clone();
        self.burn_in.connect_active_notify(move |r| {
            p.set(keys::BURN_IN, Variant::from(r.is_active()));
        });
        let p = self.clone();
        on_settled(self, &self.port, move || {
            // The range of the spin button keeps the value in u16.
            p.set(keys::PORT, Variant::from(p.port.value().round() as u16));
        });
        let p = self.clone();
        self.add.connect_apply(move |row| {
            crate::add_device(&p.rt, p.daemon.borrow().clone(), row, &p.toasts);
        });
        let p = self.clone();
        self.banner.connect_button_clicked(move |_| {
            // A running D-Bus task waits for the daemon: a call starts it again, and `Back` follows.
            if p.live.get() {
                glib::spawn_future_local(p.clone().reload());
            } else {
                glib::spawn_future_local(p.clone().connect());
            }
        });
    }

    fn set_image(self: &Rc<Self>) {
        let manual = self.images.selected() == 0;
        self.show_manual(manual);
        let v = model::image_advance(manual, self.image_seconds.value());
        self.set(keys::IMAGE_ADVANCE, Variant::from(v));
    }

    /// "Manually" has no image time, and the transition has no effect (REQ-SET-004).
    fn show_manual(&self, manual: bool) {
        self.image_row.set_visible(!manual);
        self.transition.set_sensitive(!manual);
    }

    fn toast(&self, text: &str) {
        self.toasts.add_toast(crate::toast(text));
    }

    /// The toast of a refused call. `InvalidArgument` has an English detail: the window says the range itself.
    fn refused(&self, key: &str, e: &Error) {
        match e {
            Error::InvalidArgument(_) => self.toast(&model::refused_text(key, tr)),
            e => self.toast(&explain(e)),
        }
    }

    fn show_down(&self, reason: &str) {
        eprintln!("sjurygg-gtk: {reason}");
        crate::reveal(&self.banner, true);
        self.page.set_sensitive(false);
    }

    fn show_up(&self) {
        crate::reveal(&self.banner, false);
        self.page.set_sensitive(true);
    }

    /// Sends one setting. A refused value shows in a toast, and the widgets show the settings of the daemon again.
    fn set(self: &Rc<Self>, key: &'static str, value: Variant<'static>) {
        if self.setting.get() {
            return;
        }
        let Some(d) = self.daemon.borrow().clone() else {
            return;
        };
        let p = self.clone();
        glib::spawn_future_local(async move {
            let r = on_rt(&p.rt, async move { d.set_setting(key, &value).await }).await;
            if let Some(Err(e)) = r {
                p.refused(key, &e);
                p.clone().reload().await;
            }
        });
    }

    /// Connects to sjuryggd and shows the settings and the devices. Then it follows the daemon: the devices again on
    /// each `DevicesChanged`, the banner when the daemon leaves the bus, and all values again when it is back. No call
    /// goes to a daemon that left, so the window does not start one by D-Bus activation; "Try Again" does.
    async fn connect(self: Rc<Self>) {
        if self.live.replace(true) {
            return;
        }
        let first = on_rt(&self.rt, async {
            tokio::time::timeout(FIRST_CALL_LIMIT, async {
                let conn = zbus::Connection::session().await?;
                let daemon = Daemon1Proxy::new(&conn).await?;
                let owner = fdo::DBusProxy::new(&conn)
                    .await?
                    .receive_name_owner_changed_with_args(&[(0, sjurygg_dbus::APP_ID)])
                    .await?;
                let changes = daemon.receive_devices_changed().await?;
                let settings = daemon.get_settings().await?;
                Ok::<_, Error>((daemon, owner, changes, settings))
            })
            .await
        })
        .await;
        let (daemon, mut owner, mut changes, settings) = match first {
            Some(Ok(Ok(d))) => d,
            Some(Ok(Err(e))) => return self.down_at_start(&format!("{e:?}")),
            Some(Err(_)) => return self.down_at_start("no answer in 5 s"),
            None => return self.down_at_start("the D-Bus task ended"),
        };
        self.show_up();
        self.daemon.replace(Some(daemon));
        self.show(&Values::from_settings(&settings));
        // The page was insensitive, so the focus starts here: on the first row (REQ-L10N-010).
        if GtkWindowExt::focus(&self.window).is_none() {
            self.open_window.grab_focus();
        }
        self.clone().refresh().await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        self.rt.spawn(async move {
            loop {
                let e = tokio::select! {
                    Some(_) = changes.next() => Event::DevicesChanged,
                    Some(c) = owner.next() => match c.args() {
                        Ok(a) if a.new_owner().is_none() => Event::Lost,
                        Ok(_) => Event::Back,
                        Err(_) => continue,
                    },
                    else => return,
                };
                if tx.send(e).is_err() {
                    return;
                }
            }
        });
        while let Some(e) = rx.recv().await {
            match e {
                Event::DevicesChanged => self.clone().refresh().await,
                Event::Lost => self.show_down("sjuryggd left the bus"),
                Event::Back => self.clone().reload().await,
            }
        }
        self.live.set(false);
    }

    fn down_at_start(&self, reason: &str) {
        self.live.set(false);
        self.show_down(reason);
    }

    /// Reads all values again: after a refused value, and when the daemon is back.
    async fn reload(self: Rc<Self>) {
        let Some(d) = self.daemon.borrow().clone() else {
            return;
        };
        match on_rt(&self.rt, async move { d.get_settings().await }).await {
            Some(Ok(s)) => {
                self.show_up();
                self.show(&Values::from_settings(&s));
                self.shown.replace(None);
                self.clone().refresh().await;
            }
            Some(Err(e)) => self.show_down(&format!("{e:?}")),
            None => {}
        }
    }

    fn show(&self, v: &Values) {
        self.setting.set(true);
        self.open_window.set_active(v.open_window);
        self.already_playing.set_selected(v.already_playing);
        self.images.set_selected(u32::from(v.image_seconds != 0));
        self.show_manual(v.image_seconds == 0);
        self.transition.set_selected(v.image_transition);
        self.image_seconds
            .set_value(f64::from(if v.image_seconds == 0 {
                model::IMAGE_SECONDS_DEFAULT
            } else {
                v.image_seconds
            }));
        self.gpu.set_selected(u32::from(v.cpu_only));
        self.burn_in.set_active(v.burn_in);
        self.port.set_value(f64::from(v.port));
        self.setting.set(false);
    }

    async fn refresh(self: Rc<Self>) {
        let Some(d) = self.daemon.borrow().clone() else {
            return;
        };
        let r = on_rt(&self.rt, async move {
            Ok::<_, Error>((d.list_devices().await?, d.get_device_limits().await?))
        })
        .await;
        match r {
            Some(Ok(mut shown)) => {
                shown.0.sort_by_cached_key(|d| d.sort_key());
                // Rows that do not change stay, so that an open row and its focus stay too.
                if self.shown.borrow().as_ref() != Some(&shown) {
                    self.setting.set(true);
                    self.show_devices(&shown);
                    self.setting.set(false);
                    self.shown.replace(Some(shown));
                }
            }
            Some(Err(e)) => self.toast(&explain(&e)),
            None => {}
        }
    }

    fn show_devices(self: &Rc<Self>, (devices, limits): &Shown) {
        for w in self.device_rows.take() {
            self.devices.remove(&w);
        }
        // The Add row stays last and in its place, so that its focus and scroll stay after an add. AdwPreferencesGroup
        // has no insert: the rows go into its list box, before the Add row.
        let list = self.add.parent().and_downcast::<gtk::ListBox>();
        let mut rows = Vec::new();
        for d in devices {
            let limit = limits.get(&d.id).copied().unwrap_or((0, 0));
            let row = self.device_row(d, limit);
            match &list {
                Some(l) => l.insert(&row, self.add.index()),
                // This depends on libadwaita: AdwPreferencesGroup puts its rows straight into its GtkListBox
                // (libadwaita 1.9). Without that, the rows go after the Add row.
                None => {
                    eprintln!(
                        "sjurygg-gtk: the Add row is not in a list box, so the device rows go after it"
                    );
                    self.devices.add(&row)
                }
            }
            rows.push(row.upcast());
        }
        // A new row above can push the focused Add row out of the page.
        if self
            .add
            .state_flags()
            .contains(gtk::StateFlags::FOCUS_WITHIN)
        {
            crate::show_row(&self.add);
        }
        self.device_rows.replace(rows);
    }

    /// One device: its name, and inside the limit of REQ-MED-013 and, for a manual device, Remove. A change of one
    /// part sends the other part as the daemon has it, so that a bit rate between two steps of the spin button stays.
    fn device_row(self: &Rc<Self>, d: &DeviceRow, limit: (u32, u64)) -> adw::ExpanderRow {
        let address = model::is_manual(&d.id)
            .then(|| d.addresses.first().cloned())
            .flatten();
        let subtitle = move |limit| {
            address
                .iter()
                .cloned()
                .chain([model::limit_text(limit, tr)])
                .collect::<Vec<_>>()
                .join(" · ")
        };
        // The name comes from the network (trust boundary B3): plain text, never markup.
        let row = adw::ExpanderRow::builder()
            .title(&d.name)
            .subtitle(subtitle(limit))
            .use_markup(false)
            .build();
        let heights = model::heights(limit.0);
        let labels: Vec<String> = heights
            .iter()
            .map(|h| match h {
                0 => tr("No limit"),
                h => tr("{height}p").replace("{height}", &h.to_string()),
            })
            .collect();
        let height = combo(&tr("Maximum resolution"), &labels);
        let at = heights.iter().position(|h| *h == limit.0).unwrap_or(0);
        height.set_selected(u32::try_from(at).unwrap_or(0));
        let (rate_row, rate) = spin(
            &tr("Maximum bit rate"),
            &tr("Mbit/s, 0 is no limit"),
            (0.0, (keys::LIMIT_BITRATE_MAX / 1_000_000) as f64, 0.1),
        );
        rate.set_value(model::mbit(limit.1));
        row.add_row(&height);
        row.add_row(&rate_row);
        // The limit as the daemon has it.
        let stored = Rc::new(Cell::new(limit));
        let send = {
            let (p, id, row) = (self.clone(), d.id.clone(), row.clone());
            let stored = stored.clone();
            move |h: u32, b: u64| {
                let (p, id, row, stored) = (p.clone(), id.clone(), row.clone(), stored.clone());
                let subtitle = subtitle.clone();
                glib::spawn_future_local(async move {
                    let Some(d) = p.daemon.borrow().clone() else {
                        return;
                    };
                    let call_id = id.clone();
                    let r = on_rt(
                        &p.rt,
                        async move { d.set_device_limit(&call_id, h, b).await },
                    );
                    match r.await {
                        Some(Ok(())) => {
                            stored.set((h, b));
                            row.set_subtitle(&subtitle((h, b)));
                            // The next refresh compares with the new limit.
                            if let Some((_, limits)) = p.shown.borrow_mut().as_mut() {
                                limits.insert(id, (h, b));
                                limits.retain(|_, l| *l != (0, 0));
                            }
                        }
                        // The rows show the limits of the daemon again.
                        Some(Err(e)) => {
                            p.refused(model::LIMIT, &e);
                            p.shown.replace(None);
                            p.clone().refresh().await;
                        }
                        None => {}
                    }
                });
            }
        };
        let send = Rc::new(send);
        let (p, s, st) = (self.clone(), send.clone(), stored.clone());
        height.connect_selected_notify(move |c| {
            if p.setting.get() {
                return;
            }
            let h = usize::try_from(c.selected())
                .ok()
                .and_then(|i| heights.get(i))
                .copied()
                .unwrap_or(0);
            s(h, st.get().1);
        });
        let r = rate.clone();
        on_settled(self, &rate, move || {
            send(stored.get().0, model::bitrate(r.value()))
        });
        if model::is_manual(&d.id) {
            let remove = gtk::Button::builder()
                .label(tr("Remove"))
                .valign(gtk::Align::Center)
                .css_classes(["destructive-action"])
                .build();
            let r = adw::ActionRow::builder()
                .title(tr("Remove this device"))
                .build();
            r.add_suffix(&remove);
            // Tab stops on the button only.
            r.set_focusable(false);
            let (p, id, name) = (self.clone(), d.id.clone(), d.name.clone());
            remove.connect_clicked(move |_| {
                let (p, id, name) = (p.clone(), id.clone(), name.clone());
                glib::spawn_future_local(async move {
                    // AddDevice cannot bring back the protocol, the pin and the name of a removed device: the user
                    // says yes first.
                    let dialog = adw::AlertDialog::new(
                        Some(&tr("Remove {name}?").replace("{name}", &name)),
                        Some(&tr("To cast to it again, add it again by its address. If you added it from a link or QR code, add it again from the link or QR code.")),
                    );
                    dialog.add_responses(&[("cancel", &tr("Cancel")), ("remove", &tr("Remove"))]);
                    dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
                    dialog.set_default_response(Some("cancel"));
                    dialog.set_close_response("cancel");
                    if dialog.choose_future(Some(&p.window)).await != "remove" {
                        return;
                    }
                    let Some(d) = p.daemon.borrow().clone() else {
                        return;
                    };
                    // The daemon sends DevicesChanged after RemoveDevice, and the list follows it.
                    if let Some(Err(e)) =
                        on_rt(&p.rt, async move { d.remove_device(&id).await }).await
                    {
                        p.toast(&explain(&e));
                    }
                });
            });
            row.add_row(&r);
        }
        row
    }
}
