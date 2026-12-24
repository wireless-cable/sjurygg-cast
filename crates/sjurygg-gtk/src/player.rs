//! The player window of REQ-UI-010 (mockup 6). One window for each instance of `sjurygg-gtk --player`: GApplication
//! keeps one instance (app ID `PLAYER_ID`), and a second start only shows the device of its command line in that
//! window. The device picker in the header switches between the sessions of the daemon. Only D-Bus calls.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::{gio, glib};
use sjurygg_dbus::zbus;
use sjurygg_dbus::{Error, Session1Proxy, SessionStatus};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::{NOT_RUNNING, on_rt, tr};
use sjurygg_dbus::{ErrorAction, ErrorText, error_text};
use sjurygg_ui_model as model;
use sjurygg_ui_model::firewall;
use sjurygg_ui_model::follow::{self, Event, SessionRow, follow_sessions, watch};

pub const PLAYER_ID: &str = "io.github.wireless_cable.Sjurygg.Player";
/// A seek or a volume change waits this long for the next one: a drag sends one call, not one for each pixel.
const SETTLE: Duration = Duration::from_millis(250);

thread_local! {
    static PLAYER: RefCell<Option<Rc<Player>>> = const { RefCell::new(None) };
}

/// Starts the GApplication of the player. `device` is from the command line of each start.
pub fn run(rt: Handle) -> glib::ExitCode {
    // zbus proxies drop on the GTK thread (a session change) and then spawn on the runtime: without this context,
    // that panics ("there is no reactor running").
    let _context = rt.enter();
    let app = adw::Application::builder()
        .application_id(PLAYER_ID)
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();
    app.connect_command_line(move |app, cl| {
        let args: Vec<String> = cl
            .arguments()
            .iter()
            .skip(1)
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let device = match crate::parse(&args) {
            Ok(crate::Mode::Player { device }) => device,
            _ => {
                // ponytail: the primary instance prints the error of a second start. Upgrade: `printerr_literal` (GLib 2.80).
                eprintln!("sjurygg-gtk: {}", crate::USAGE);
                return glib::ExitCode::from(2);
            }
        };
        let player = PLAYER.with_borrow_mut(|p| {
            p.get_or_insert_with(|| Player::build(app, rt.clone()))
                .clone()
        });
        player.want(device);
        player.window.present();
        glib::ExitCode::SUCCESS
    });
    app.run_with_args(
        &std::env::args_os()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>(),
    )
}

struct Player {
    rt: Handle,
    window: adw::ApplicationWindow,
    stack: gtk::Stack,
    empty: adw::StatusPage,
    devices: gtk::DropDown,
    device_list: gtk::StringList,
    title: gtk::Label,
    transcode: gtk::Label,
    position: gtk::Label,
    seek: gtk::Scale,
    duration: gtk::Label,
    previous: gtk::Button,
    play: gtk::Button,
    next: gtk::Button,
    stop: gtk::Button,
    volume: gtk::Scale,
    subtitles: gtk::DropDown,
    subtitle_list: gtk::StringList,
    subtitle_ids: RefCell<Vec<String>>,
    queue_title: gtk::Label,
    queue: gtk::ListBox,
    banner: adw::Banner,
    banner_action: Cell<ErrorAction>,
    /// The last `FetchBlocked` (REQ-NET-011): the port, the firewalld zone when the daemon offers "Open Port"
    /// (REQ-NET-010), and the session that sent it.
    banner_fetch: RefCell<Option<firewall::Blocked>>,
    /// The open dialog of `banner_fetch`. It closes when the window stops to show its session.
    port_dialog: glib::WeakRef<adw::AlertDialog>,
    /// An `OpenFirewallPort` call runs.
    opening: Cell<bool>,

    conn: RefCell<Option<zbus::Connection>>,
    sessions: RefCell<Vec<SessionRow>>,
    /// The device of the last command line, until its session shows.
    wanted: RefCell<Option<String>>,
    shown: RefCell<Option<SessionRow>>,
    proxy: RefCell<Option<Session1Proxy<'static>>>,
    status: RefCell<SessionStatus>,
    /// Each watch of a session has a new number; events of an old watch are dropped.
    generation: Cell<u64>,
    /// The task that follows the shown session. A new generation stops it.
    watch: RefCell<Option<tokio::task::AbortHandle>>,
    events: mpsc::UnboundedSender<Event>,
    /// True while the code sets widgets: their handlers then send nothing.
    setting: Cell<bool>,
    /// The focus went to the device drop-down once (REQ-L10N-010).
    focused: Cell<bool>,
    seek_wait: Cell<u32>,
    volume_wait: Cell<u32>,
}

fn icon_button(icon: &str, label: &str) -> gtk::Button {
    let b = gtk::Button::from_icon_name(icon);
    b.set_tooltip_text(Some(label));
    b.update_property(&[gtk::accessible::Property::Label(label)]);
    b.add_css_class("circular");
    b
}

fn plain(text: &str) -> gtk::Label {
    // Titles and names come from files and the network (B3): plain text, never markup.
    let l = gtk::Label::new(Some(text));
    l.set_use_markup(false);
    l
}

impl Player {
    fn build(app: &adw::Application, rt: Handle) -> Rc<Self> {
        let device_list = gtk::StringList::new(&[]);
        let devices = gtk::DropDown::builder()
            .model(&device_list)
            .tooltip_text(tr("Device"))
            .build();
        // REQ-L10N-010: the drop-down puts the shown device into its own label. A relation comes before that label,
        // so the name stays "Device". The label of the relation is hidden.
        let device_label = plain(&tr("Device"));
        device_label.set_visible(false);
        devices.update_relation(&[gtk::accessible::Relation::LabelledBy(&[
            device_label.upcast_ref()
        ])]);
        let header = adw::HeaderBar::new();
        header.pack_start(&device_label);
        header.pack_start(&devices);
        header.set_title_widget(Some(&adw::WindowTitle::new("sjurygg", "")));

        let title = plain("");
        title.add_css_class("title-3");
        title.set_wrap(true);
        title.set_justify(gtk::Justification::Center);
        let transcode = plain("");
        // `dim-label` gave 3.2:1 on the light background (WCAG wants 4.5:1). `caption` alone keeps it apart.
        transcode.add_css_class("caption");
        let heading = gtk::Box::new(gtk::Orientation::Vertical, 2);
        heading.append(&title);
        heading.append(&transcode);

        let position = plain(&model::time(0.0));
        let duration = plain(&model::time(0.0));
        for l in [&position, &duration] {
            l.add_css_class("numeric");
            l.add_css_class("caption");
        }
        let seek = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 1.0);
        seek.set_hexpand(true);
        seek.update_property(&[gtk::accessible::Property::Label(&tr("Position"))]);
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        bar.append(&position);
        bar.append(&seek);
        bar.append(&duration);

        let previous = icon_button("media-skip-backward-symbolic", &tr("Previous"));
        let play = icon_button("media-playback-pause-symbolic", &tr("Pause"));
        play.add_css_class("suggested-action");
        play.add_css_class("sjurygg-play");
        let next = icon_button("media-skip-forward-symbolic", &tr("Next"));
        let stop = icon_button("media-playback-stop-symbolic", &tr("Stop"));
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        buttons.set_halign(gtk::Align::Center);
        for b in [&previous, &play, &next, &stop] {
            buttons.append(b);
        }

        let volume = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 100.0, 1.0);
        // A wheel step while the user scrolls the window must not set the volume or seek.
        for scale in [&volume, &seek] {
            let wheel = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
            wheel.set_propagation_phase(gtk::PropagationPhase::Capture);
            wheel.connect_scroll(|_, _, _| glib::Propagation::Stop);
            scale.add_controller(wheel);
        }
        volume.set_hexpand(true);
        // ponytail: the daemon has no volume property, so the slider starts at 100 % and shows only what the user
        // set. Upgrade: a `Volume` property in `Session1`.
        volume.set_value(100.0);
        let volume_label = gtk::Label::new(Some(&tr("Volume")));
        let subtitle_list = gtk::StringList::new(&[]);
        let subtitles = gtk::DropDown::builder().model(&subtitle_list).build();
        let subtitles_label = gtk::Label::new(Some(&tr("Subtitles")));
        let options = gtk::Grid::builder()
            .column_spacing(12)
            .row_spacing(8)
            .build();
        volume_label.set_halign(gtk::Align::Start);
        subtitles_label.set_halign(gtk::Align::Start);
        volume.update_relation(&[gtk::accessible::Relation::LabelledBy(&[
            volume_label.upcast_ref()
        ])]);
        subtitles.update_relation(&[gtk::accessible::Relation::LabelledBy(&[
            subtitles_label.upcast_ref()
        ])]);
        options.attach(&volume_label, 0, 0, 1, 1);
        options.attach(&volume, 1, 0, 1, 1);
        options.attach(&subtitles_label, 0, 1, 1, 1);
        options.attach(&subtitles, 1, 1, 1, 1);

        let queue_title = plain("");
        queue_title.set_halign(gtk::Align::Start);
        queue_title.add_css_class("heading");
        let queue = gtk::ListBox::new();
        queue.add_css_class("boxed-list");
        queue.set_selection_mode(gtk::SelectionMode::None);
        queue.update_relation(&[gtk::accessible::Relation::LabelledBy(&[
            queue_title.upcast_ref()
        ])]);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 16);
        content.set_margin_top(18);
        content.set_margin_bottom(18);
        content.set_margin_start(18);
        content.set_margin_end(18);
        for w in [
            heading.upcast_ref::<gtk::Widget>(),
            bar.upcast_ref(),
            buttons.upcast_ref(),
            options.upcast_ref(),
            queue_title.upcast_ref(),
            queue.upcast_ref(),
        ] {
            content.append(w);
        }
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&content)
            .build();
        let empty = adw::StatusPage::builder()
            .icon_name("video-display-symbolic")
            .title(tr(model::NOTHING_CASTING))
            .description(tr(model::CAST_HINT))
            .build();
        let stack = gtk::Stack::new();
        stack.add_named(&scroll, Some("player"));
        stack.add_named(&empty, Some("empty"));
        stack.set_visible_child_name("empty");

        let banner = adw::Banner::builder().revealed(false).build();
        // The text has titles and device text (B3).
        banner.set_use_markup(false);
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.add_top_bar(&banner);
        view.set_content(Some(&stack));

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("sjurygg")
            .default_width(420)
            .default_height(640)
            .content(&view)
            .build();

        let css = gtk::CssProvider::new();
        css.load_from_string(".sjurygg-play { min-width: 48px; min-height: 48px; }");
        gtk::style_context_add_provider_for_display(
            &gtk::prelude::WidgetExt::display(&window),
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        let (events, rx) = mpsc::unbounded_channel();
        let p = Rc::new(Player {
            rt,
            window,
            stack,
            empty,
            devices,
            device_list,
            title,
            transcode,
            position,
            seek,
            duration,
            previous,
            play,
            next,
            stop,
            volume,
            subtitles,
            subtitle_list,
            subtitle_ids: RefCell::new(Vec::new()),
            queue_title,
            queue,
            banner,
            banner_action: Cell::new(ErrorAction::Dismiss),
            banner_fetch: RefCell::default(),
            port_dialog: glib::WeakRef::new(),
            opening: Cell::new(false),
            conn: RefCell::new(None),
            sessions: RefCell::new(Vec::new()),
            wanted: RefCell::new(None),
            shown: RefCell::new(None),
            proxy: RefCell::new(None),
            status: RefCell::new(SessionStatus::default()),
            generation: Cell::new(0),
            watch: RefCell::new(None),
            events,
            setting: Cell::new(false),
            focused: Cell::new(false),
            seek_wait: Cell::new(0),
            volume_wait: Cell::new(0),
        });
        p.connect_handlers();
        let weak = Rc::downgrade(&p);
        p.window.connect_close_request(move |_| {
            if let Some(p) = weak.upgrade() {
                p.new_generation();
            }
            glib::Propagation::Proceed
        });
        glib::spawn_future_local(p.clone().receive(rx));
        p.clone().start();
        let weak = Rc::downgrade(&p);
        glib::timeout_add_seconds_local(1, move || {
            let Some(p) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            p.tick();
            glib::ControlFlow::Continue
        });
        p
    }

    fn connect_handlers(self: &Rc<Self>) {
        let call = |p: &Rc<Self>,
                    f: fn(
            Session1Proxy<'static>,
        )
            -> futures_util::future::BoxFuture<'static, Result<(), Error>>| {
            let p = Rc::downgrade(p);
            move |_: &gtk::Button| {
                if let Some(p) = p.upgrade() {
                    p.send_with(f);
                }
            }
        };
        self.previous
            .connect_clicked(call(self, |s| Box::pin(async move { s.previous().await })));
        self.next
            .connect_clicked(call(self, |s| Box::pin(async move { s.next().await })));
        self.stop
            .connect_clicked(call(self, |s| Box::pin(async move { s.stop().await })));
        let p = Rc::downgrade(self);
        self.play.connect_clicked(move |_| {
            let Some(p) = p.upgrade() else { return };
            if model::controls(&p.status.borrow()).resume {
                p.send_with(|s| Box::pin(async move { s.resume().await }));
            } else {
                p.send_with(|s| Box::pin(async move { s.pause().await }));
            }
        });
        let p = Rc::downgrade(self);
        self.seek.connect_change_value(move |_, _, v| {
            if let Some(p) = p.upgrade() {
                p.settle(
                    |p| &p.seek_wait,
                    move |p| {
                        p.status.borrow_mut().position = v;
                        p.send_with(move |s| Box::pin(async move { s.seek(v).await }));
                    },
                );
            }
            glib::Propagation::Proceed
        });
        let p = Rc::downgrade(self);
        self.volume.connect_change_value(move |_, _, v| {
            if let Some(p) = p.upgrade() {
                let level = (v / 100.0).clamp(0.0, 1.0);
                p.settle(
                    |p| &p.volume_wait,
                    move |p| {
                        p.send_with(move |s| Box::pin(async move { s.set_volume(level).await }));
                    },
                );
            }
            glib::Propagation::Proceed
        });
        let p = Rc::downgrade(self);
        self.subtitles.connect_selected_notify(move |d| {
            let Some(p) = p.upgrade() else { return };
            if p.setting.get() {
                return;
            }
            let Some(id) = p.subtitle_ids.borrow().get(d.selected() as usize).cloned() else {
                return;
            };
            p.send_with(move |s| Box::pin(async move { s.set_text_track(&id).await }));
        });
        let p = Rc::downgrade(self);
        self.devices.connect_selected_notify(move |d| {
            let Some(p) = p.upgrade() else { return };
            if p.setting.get() {
                return;
            }
            let row = p.sessions.borrow().get(d.selected() as usize).cloned();
            if let Some(row) = row {
                // The user chose: an older command line no longer decides.
                p.wanted.replace(None);
                p.show(row);
            }
        });
        let p = Rc::downgrade(self);
        self.banner.connect_button_clicked(move |b| {
            let Some(p) = p.upgrade() else { return };
            b.set_revealed(false);
            match p.banner_action.get() {
                ErrorAction::InstallFfmpeg => p.install_ffmpeg(),
                ErrorAction::OpenPort => p.open_port(),
                ErrorAction::Dismiss => {}
            }
        });
    }

    /// Runs `f` after [`SETTLE`], unless another call with the same counter comes first.
    fn settle(self: &Rc<Self>, wait: fn(&Self) -> &Cell<u32>, f: impl FnOnce(&Rc<Self>) + 'static) {
        let n = wait(self).get().wrapping_add(1);
        wait(self).set(n);
        let p = Rc::downgrade(self);
        glib::timeout_add_local_once(SETTLE, move || {
            if let Some(p) = p.upgrade()
                && wait(&p).get() == n
            {
                f(&p);
            }
        });
    }

    /// Calls the shown session on the runtime. An error shows in the banner.
    fn send_with(
        &self,
        f: impl FnOnce(
            Session1Proxy<'static>,
        ) -> futures_util::future::BoxFuture<'static, Result<(), Error>>
        + Send
        + 'static,
    ) {
        let Some(proxy) = self.proxy.borrow().clone() else {
            return;
        };
        let events = self.events.clone();
        let generation = self.generation.get();
        self.rt.spawn(async move {
            if let Err(e) = f(proxy).await {
                let _ = events.send(Event::CallFailed(generation, e));
            }
        });
    }

    /// Starts a new generation: the watch of the old session stops, and its late events are dropped. The dialog of the
    /// old session closes: after a daemon restart, a new session can have the same path.
    fn new_generation(&self) -> u64 {
        if let Some(w) = self.watch.take() {
            w.abort();
        }
        let g = self.generation.get() + 1;
        self.generation.set(g);
        if let Some(d) = self.port_dialog.upgrade() {
            d.force_close();
        }
        g
    }

    /// The device of a command line: show its session now, or when it starts.
    fn want(self: &Rc<Self>, device: Option<String>) {
        if device.is_some() {
            self.wanted.replace(device);
        }
        self.pick();
    }

    /// Connects, lists the sessions and lists them again on each change of the daemon objects.
    fn start(self: Rc<Self>) {
        let events = self.events.clone();
        let rt = self.rt.clone();
        glib::spawn_future_local(async move {
            let got = on_rt(&rt, async move {
                let conn = zbus::Connection::session().await?;
                Ok::<_, Error>(conn)
            })
            .await;
            let conn = match got {
                Some(Ok(c)) => c,
                Some(Err(e)) => return self.down(&format!("{e:?}")),
                None => return self.down("the D-Bus task ended"),
            };
            self.conn.replace(Some(conn.clone()));
            self.rt.spawn(follow_sessions(conn, events));
        });
    }

    /// The daemon does not answer. When it is back, the session list shows a session again: `shown` is empty, so
    /// [`Self::show`] starts a new watch.
    fn down(&self, reason: &str) {
        eprintln!("sjurygg-gtk: {reason}");
        self.new_generation();
        // The banner is about a session that is gone.
        self.banner.set_revealed(false);
        self.banner_fetch.take();
        // When the daemon is back, the same device shows again, unless a command line asked for another one.
        let wanted = follow::wanted_after_down(self.wanted.take(), self.shown.take());
        self.wanted.replace(wanted);
        self.proxy.replace(None);
        self.sessions.replace(Vec::new());
        self.setting.set(true);
        self.device_list.splice(0, self.device_list.n_items(), &[]);
        self.setting.set(false);
        self.devices.set_visible(false);
        // No local tick without a daemon.
        self.status.replace(SessionStatus::default());
        self.empty.set_title(&tr(NOT_RUNNING));
        self.empty.set_description(None);
        self.stack.set_visible_child_name("empty");
    }

    async fn receive(self: Rc<Self>, mut rx: mpsc::UnboundedReceiver<Event>) {
        while let Some(e) = rx.recv().await {
            match e {
                Event::Sessions(rows) => self.sessions_changed(rows),
                Event::Status(g, s) if g == self.generation.get() => self.apply(s),
                Event::Error(g, code, args) if g == self.generation.get() => {
                    let next = model::has_next(&self.status.borrow());
                    let mut text = error_text(&code, &args, &self.device_name(), next, tr);
                    // Only a new FetchBlocked replaces the dialog: another error during the open keeps it.
                    if code == firewall::FETCH_BLOCKED {
                        let path = self.shown.borrow().as_ref().map(|r| r.path.clone());
                        self.banner_fetch
                            .replace(firewall::Blocked::of_error(&code, &args, path, &mut text));
                    }
                    self.error(&text);
                }
                Event::CallFailed(g, e) if g == self.generation.get() => {
                    self.error(&ErrorText {
                        text: crate::explain(&e),
                        action: ErrorAction::Dismiss,
                    });
                }
                Event::Down(why) => self.down(&why),
                _ => {}
            }
        }
    }

    fn sessions_changed(self: &Rc<Self>, rows: Vec<SessionRow>) {
        self.sessions.replace(rows);
        self.setting.set(true);
        let names: Vec<String> = self
            .sessions
            .borrow()
            .iter()
            .map(|r| r.name.clone())
            .collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        self.device_list
            .splice(0, self.device_list.n_items(), &names);
        self.devices.set_visible(!names.is_empty());
        // REQ-L10N-010: GTK puts the header bar of the ToolbarView after the content in the Tab order. With the
        // first focus on the device drop-down, Tab goes top to bottom and wraps to the top.
        if !names.is_empty() && !self.focused.get() {
            self.focused.set(self.devices.grab_focus());
        }
        self.setting.set(false);
        self.pick();
    }

    /// Shows the wanted device, else the shown one, else the first session.
    fn pick(self: &Rc<Self>) {
        let mut wanted = self.wanted.take();
        let row = follow::pick(
            &self.sessions.borrow(),
            &mut wanted,
            self.shown.borrow().as_ref(),
        );
        self.wanted.replace(wanted);
        match row {
            Some(r) => self.show(r),
            None => {
                self.new_generation();
                self.shown.replace(None);
                self.proxy.replace(None);
                self.banner.set_revealed(false);
                if self.conn.borrow().is_some() {
                    self.empty.set_title(&tr(model::NOTHING_CASTING));
                    self.empty.set_description(Some(&tr(model::CAST_HINT)));
                }
                self.stack.set_visible_child_name("empty");
            }
        }
    }

    fn show(self: &Rc<Self>, row: SessionRow) {
        let index = self
            .sessions
            .borrow()
            .iter()
            .position(|r| r.path == row.path);
        if let Some(i) = index {
            self.setting.set(true);
            self.devices.set_selected(i as u32);
            self.setting.set(false);
        }
        if self
            .shown
            .borrow()
            .as_ref()
            .is_some_and(|s| s.path == row.path)
        {
            return;
        }
        let Some(conn) = self.conn.borrow().clone() else {
            return;
        };
        let generation = self.new_generation();
        self.banner.set_revealed(false);
        self.banner_fetch.take();
        self.shown.replace(Some(row.clone()));
        self.status.replace(SessionStatus::default());
        self.proxy.replace(None);
        let events = self.events.clone();
        let p = Rc::downgrade(self);
        let rt = self.rt.clone();
        glib::spawn_future_local(async move {
            let path = row.path.clone();
            let proxy = on_rt(&rt, async move {
                Session1Proxy::builder(&conn)
                    .path(path)
                    .cache_properties(zbus::proxy::CacheProperties::No)
                    .build()
                    .await
            })
            .await;
            let (Some(p), Some(Ok(proxy))) = (p.upgrade(), proxy) else {
                return;
            };
            if p.generation.get() != generation {
                return;
            }
            p.proxy.replace(Some(proxy.clone()));
            p.stack.set_visible_child_name("player");
            let task = p.rt.spawn(watch(proxy, generation, events));
            p.watch.replace(Some(task.abort_handle()));
        });
    }

    fn apply(self: &Rc<Self>, s: SessionStatus) {
        let old = self.status.replace(s.clone());
        let c = model::controls(&s);
        self.setting.set(true);
        self.title.set_text(&s.item);
        self.transcode.set_text(&if s.transcode {
            tr(model::CONVERTING)
        } else {
            String::new()
        });
        self.transcode.set_visible(s.transcode);
        self.seek.set_range(0.0, s.duration.max(1.0));
        self.seek.set_value(s.position);
        self.seek.set_sensitive(c.seek);
        self.position.set_text(&model::time(s.position));
        self.duration.set_text(&model::time(s.duration));
        self.play.set_icon_name(if c.resume {
            "media-playback-start-symbolic"
        } else {
            "media-playback-pause-symbolic"
        });
        let play_label = if c.resume { tr("Resume") } else { tr("Pause") };
        self.play.set_tooltip_text(Some(&play_label));
        self.play
            .update_property(&[gtk::accessible::Property::Label(&play_label)]);
        self.play.set_sensitive(c.play_pause);
        self.previous.set_sensitive(c.previous);
        self.next.set_sensitive(c.next);
        self.stop.set_sensitive(c.stop);
        self.volume.set_sensitive(c.volume);
        let update = model::subtitle_update(
            &old,
            &s,
            &self.subtitle_ids.borrow(),
            Some(self.subtitles.selected() as usize),
            tr,
        );
        if let Some((choices, at)) = update {
            let labels: Vec<&str> = choices.iter().map(|(_, l)| l.as_str()).collect();
            self.subtitle_list
                .splice(0, self.subtitle_list.n_items(), &labels);
            self.subtitle_ids
                .replace(choices.into_iter().map(|(id, _)| id).collect());
            self.subtitles.set_selected(at as u32);
        }
        self.subtitles.set_sensitive(c.subtitles);
        if old.queue != s.queue || old.item != s.item {
            while let Some(row) = self.queue.row_at_index(0) {
                self.queue.remove(&row);
            }
            for (t, playing) in model::queue_rows(&s) {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                row.set_margin_top(8);
                row.set_margin_bottom(8);
                row.set_margin_start(12);
                row.set_margin_end(12);
                let item = gtk::ListBoxRow::builder().child(&row).build();
                // REQ-L10N-010: the row has the name of its title, and the playing row says so.
                item.update_property(&[gtk::accessible::Property::Label(&t)]);
                if playing {
                    let icon = gtk::Image::from_icon_name("media-playback-start-symbolic");
                    icon.set_accessible_role(gtk::AccessibleRole::Presentation);
                    row.append(&icon);
                    row.add_css_class("accent");
                    item.update_property(&[gtk::accessible::Property::Description(&tr("Playing"))]);
                }
                let l = plain(&t);
                l.set_halign(gtk::Align::Start);
                l.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
                row.append(&l);
                self.queue.append(&item);
            }
            self.queue_title
                .set_text(&tr("Queue · {n}").replace("{n}", &s.queue.len().to_string()));
        }
        self.setting.set(false);
    }

    fn tick(&self) {
        let (state, pos, dur) = {
            let s = self.status.borrow();
            (s.state.clone(), s.position, s.duration)
        };
        let now = model::tick(&state, pos, dur);
        if now != pos {
            self.status.borrow_mut().position = now;
            self.position.set_text(&model::time(now));
            self.seek.set_value(now);
        }
    }

    fn device_name(&self) -> String {
        self.shown
            .borrow()
            .as_ref()
            .map(|r| r.name.clone())
            .unwrap_or_default()
    }

    fn error(&self, e: &ErrorText) {
        self.banner.set_title(&e.text);
        self.banner.set_button_label(Some(&match e.action {
            ErrorAction::InstallFfmpeg => tr(model::HOW_TO_INSTALL_FFMPEG),
            ErrorAction::OpenPort => tr(firewall::OPEN_PORT_ACTION),
            ErrorAction::Dismiss => tr("Close"),
        }));
        self.banner_action.set(e.action);
        self.banner.set_revealed(true);
    }

    /// The dialog of the "Open port…" button (mockup 5, REQ-NET-011): the commands for each firewall, the commands
    /// that close the port again, and "Open Port" when the daemon offers it (REQ-NET-010).
    fn open_port(self: &Rc<Self>) {
        let Some(b) = self.banner_fetch.borrow().clone() else {
            return;
        };
        let d = adw::AlertDialog::new(Some(&tr(firewall::OPEN_THE_PORT)), Some(&b.why(tr)));
        let commands = plain(&b.commands(tr));
        commands.set_selectable(true);
        commands.add_css_class("monospace");
        commands.set_halign(gtk::Align::Start);
        let scroll = gtk::ScrolledWindow::builder()
            .child(&commands)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .build();
        d.set_extra_child(Some(&scroll));
        d.add_response("close", &tr("Close"));
        // REQ-NET-010: not in the Flatpak, and only when firewalld answers (the daemon checks and sends the zone).
        if b.zone.is_some() {
            d.add_response("open", &tr(firewall::OPEN_PORT));
            d.set_response_appearance("open", adw::ResponseAppearance::Suggested);
            d.set_default_response(Some("open"));
            let p = Rc::downgrade(self);
            let generation = self.generation.get();
            d.connect_response(Some("open"), move |_, _| {
                // Not while the dialog of an old session closes.
                if let Some(p) = p.upgrade()
                    && p.generation.get() == generation
                {
                    p.open_firewall(b.clone());
                }
            });
        }
        self.port_dialog.set(Some(&d));
        d.present(Some(&self.window));
    }

    /// `Session1.OpenFirewallPort` of the session of `b`, with its own long limit. `b` is what the dialog showed.
    fn open_firewall(self: &Rc<Self>, b: firewall::Blocked) {
        if self.opening.replace(true) {
            return;
        }
        self.error(&ErrorText {
            text: tr(firewall::OPENING),
            action: ErrorAction::Dismiss,
        });
        let generation = self.generation.get();
        let rt = self.rt.clone();
        let p = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let call = b.clone();
            let r = on_rt(&rt, async move { call.open().await }).await;
            let Some(p) = p.upgrade() else { return };
            p.opening.set(false);
            // The window shows another session now: the result is not for its banner.
            if p.generation.get() == generation {
                p.error(&b.result(r, tr));
            }
        });
    }

    /// The dialog of the "How to install ffmpeg" button (mockup 5).
    fn install_ffmpeg(&self) {
        let d = adw::AlertDialog::new(
            Some(&tr(model::INSTALL_FFMPEG)),
            Some(&tr(model::FFMPEG_WHY)),
        );
        let commands = plain(&format!(
            "{}{}",
            model::ffmpeg_commands(tr),
            tr(model::FFMPEG_DETAILS)
        ));
        commands.set_selectable(true);
        commands.add_css_class("monospace");
        commands.set_halign(gtk::Align::Start);
        // The Fedora line is wider than a narrow window: it scrolls, so the dialog fits and the line stays whole.
        let scroll = gtk::ScrolledWindow::builder()
            .child(&commands)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .build();
        d.set_extra_child(Some(&scroll));
        d.add_response("close", &tr("Close"));
        d.present(Some(&self.window));
    }
}
