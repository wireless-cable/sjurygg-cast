//! sjurygg-gtk: the GTK4 and libadwaita windows of sjurygg: the device picker of REQ-UI-040 (mockup 9), the player
//! window (REQ-UI-010), the queue dialog (REQ-CST-021) and the preferences window (REQ-SET-001). The picker lists
//! the devices of sjuryggd and casts the files of the command line to the device that the user picks. Thunar,
//! "Open With" and the CLI (`sjurygg cast` with several devices) open it. It only calls the D-Bus API (REQ-FMI-040).

mod model;
mod player;
mod prefs;
mod queue_dialog;

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use futures_util::StreamExt;
use gettextrs::{dgettext, dngettext};
use gtk::{gio, glib};
use sjurygg_dbus::{Daemon1Proxy, DeviceRow, Error, zbus};
use sjurygg_ui_model::queue::Ask;
use tokio::runtime::Handle;

const DOMAIN: &str = sjurygg_dbus::TEXT_DOMAIN;
const APP_ID: &str = "io.github.wireless_cable.Sjurygg.Picker";
/// Time limit of the first connection and `ListDevices`.
pub(crate) const FIRST_CALL_LIMIT: Duration = Duration::from_secs(5);
pub(crate) const USAGE: &str = "usage: sjurygg-gtk --picker [--append | --replace] [--] FILE-OR-URI...\n       sjurygg-gtk --player [DEVICE-ID]\n       sjurygg-gtk --ask-queue --device DEVICE-ID -- FILE-OR-URI...\n       sjurygg-gtk --ask-queue --device DEVICE-ID --print-choice\n       sjurygg-gtk --preferences";

pub(crate) fn tr(s: &str) -> String {
    dgettext(DOMAIN, s)
}

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// The picker. `cast_mode` is the `mode` argument of `Cast`.
    Picker {
        cast_mode: &'static str,
        files: Vec<String>,
    },
    Preferences,
    /// The player window (REQ-UI-010), with the session of `device` when it has one.
    Player {
        device: Option<String>,
    },
    /// The dialog of mockup 3 alone (REQ-CST-021). A caller that got `AskUser` for `device` starts it.
    AskQueue {
        device: String,
        files: Vec<String>,
    },
    /// The dialog alone, with no cast (REQ-WEB-060): stdout gets `replace`, `append` or `cancel`.
    PrintChoice {
        device: String,
    },
}

pub(crate) fn parse(args: &[String]) -> Result<Mode, String> {
    match args.first().map(String::as_str) {
        Some("--preferences") if args.len() == 1 => Ok(Mode::Preferences),
        // The notification of the daemon gives the device ID (B3: network text). It is one argument, never an
        // option.
        Some("--player") => match &args[1..] {
            [] => Ok(Mode::Player { device: None }),
            [id] | [_, id] if !id.starts_with('-') && (args.len() == 2 || args[1] == "--") => {
                Ok(Mode::Player {
                    device: Some(id.clone()),
                })
            }
            _ => Err(USAGE.into()),
        },
        Some("--ask-queue") => match sjurygg_ui_model::queue::parse(&args[1..]) {
            Some(Ask::Cast { device, files }) => Ok(Mode::AskQueue { device, files }),
            Some(Ask::Print { device }) => Ok(Mode::PrintChoice { device }),
            None => Err(USAGE.into()),
        },
        Some("--picker") => {
            let mut rest = &args[1..];
            let cast_mode = match rest.first().map(String::as_str) {
                Some("--append") => "append",
                Some("--replace") => "replace",
                _ => "ask",
            };
            if cast_mode != "ask" {
                rest = &rest[1..];
            }
            if rest.first().map(String::as_str) == Some("--") {
                rest = &rest[1..];
            } else if let Some(o) = rest.iter().find(|a| a.starts_with("--")) {
                return Err(format!("unknown option {o}"));
            }
            Ok(Mode::Picker {
                cast_mode,
                files: rest.to_vec(),
            })
        }
        _ => Err(USAGE.into()),
    }
}

fn main() -> glib::ExitCode {
    // Translations: errors here only leave the English text. GTK sets the locale when it starts, before the first
    // translated string.
    let _ = gettextrs::bindtextdomain(DOMAIN, sjurygg_dbus::locale_dir());
    let _ = gettextrs::bind_textdomain_codeset(DOMAIN, "UTF-8");
    // ponytail: a file name that is not UTF-8 changes to U+FFFD here, and the daemon refuses the URI. That is an
    // error message, not a panic of `std::env::args`. Upgrade: parse `OsString` arguments.
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    if args == ["--version"] {
        println!("sjurygg-gtk {}", sjurygg_dbus::VERSION);
        return glib::ExitCode::SUCCESS;
    }
    let (cast_mode, files) = match parse(&args) {
        Ok(Mode::Picker { cast_mode, files }) => (cast_mode, files),
        Ok(Mode::Player { .. }) => {
            return match runtime() {
                // The runtime lives until the window closes.
                Ok(rt) => player::run(rt.handle().clone()),
                Err(e) => {
                    eprintln!("sjurygg-gtk: {e}");
                    glib::ExitCode::FAILURE
                }
            };
        }
        Ok(Mode::AskQueue { device, files }) => return ask_queue(device, &files),
        Ok(Mode::PrintChoice { device }) => return print_choice(device),
        Ok(Mode::Preferences) => {
            return match runtime() {
                Ok(rt) => prefs::run(rt.handle().clone()),
                Err(e) => {
                    eprintln!("sjurygg-gtk: {e}");
                    glib::ExitCode::FAILURE
                }
            };
        }
        Err(e) => {
            eprintln!("sjurygg-gtk: {e}");
            return glib::ExitCode::from(2);
        }
    };
    let uris = to_uris(&files);
    // zbus runs on tokio. GTK keeps the main thread; D-Bus calls run on this runtime.
    let rt = match runtime() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("sjurygg-gtk: {e}");
            return glib::ExitCode::FAILURE;
        }
    };
    let handle = rt.handle().clone();
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_activate(move |app| Ui::build(app, handle.clone(), uris.clone(), cast_mode));
    // The files are already in `uris`: GTK must not read the arguments.
    app.run_with_args(&["sjurygg-gtk"])
}

/// `--ask-queue --print-choice`: one word and a newline on stdout, exit status 0. The exit status is 1 with no word
/// when the daemon does not answer.
fn print_choice(device: String) -> glib::ExitCode {
    // Stdout holds only the word. GLib writes debug and info messages (G_MESSAGES_DEBUG) and
    // g_print to stdout: here they go to stderr. ponytail: with G_MESSAGES_DEBUG set, all domains go to stderr, not
    // only the named ones.
    let debug = std::env::var_os("G_MESSAGES_DEBUG").is_some();
    glib::log_set_writer_func(move |level, fields| {
        if matches!(level, glib::LogLevel::Debug | glib::LogLevel::Info) {
            if debug {
                eprintln!("{}", glib::log_writer_format_fields(level, fields, false));
            }
            return glib::LogWriterOutput::Handled;
        }
        glib::log_writer_default(level, fields)
    });
    glib::set_print_handler(|s| eprint!("{s}"));
    let rt = match runtime() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("sjurygg-gtk: {e}");
            return glib::ExitCode::FAILURE;
        }
    };
    let handle = rt.handle().clone();
    let word = Rc::new(Cell::new(None));
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    let w = word.clone();
    app.connect_activate(move |app| {
        let hold = app.hold();
        let (app, w, rt, device) = (app.clone(), w.clone(), handle.clone(), device.clone());
        glib::spawn_future_local(async move {
            w.set(queue_dialog::choose_alone(rt, device).await);
            drop(hold);
            app.quit();
        });
    });
    app.run_with_args(&["sjurygg-gtk"]);
    match word.get() {
        Some(word) => {
            println!("{word}");
            glib::ExitCode::SUCCESS
        }
        None => glib::ExitCode::FAILURE,
    }
}

/// `%U` gives URIs, `%F` and the CLI give paths. GIO makes a `file://` URI of both. The daemon checks each URI
/// (trust boundary B1); sjurygg-gtk does not check them again.
fn to_uris(files: &[String]) -> Vec<String> {
    files
        .iter()
        .map(|a| gio::File::for_commandline_arg(a).uri().into())
        .collect()
}

/// `--ask-queue`: the dialog with no picker window. The exit status is 1 when the cast failed.
fn ask_queue(device: String, files: &[String]) -> glib::ExitCode {
    let rt = match runtime() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("sjurygg-gtk: {e}");
            return glib::ExitCode::FAILURE;
        }
    };
    let (handle, uris) = (rt.handle().clone(), to_uris(files));
    let failed = Rc::new(Cell::new(false));
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    let f = failed.clone();
    app.connect_activate(move |app| {
        // The dialog has its own window, not one of the application: the hold keeps the application running.
        let hold = app.hold();
        let (app, f) = (app.clone(), f.clone());
        let (rt, device, uris) = (handle.clone(), device.clone(), uris.clone());
        glib::spawn_future_local(async move {
            f.set(!queue_dialog::run_alone(rt, device, uris).await);
            drop(hold);
            app.quit();
        });
    });
    app.run_with_args(&["sjurygg-gtk"]);
    if failed.get() {
        glib::ExitCode::FAILURE
    } else {
        glib::ExitCode::SUCCESS
    }
}

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
}

/// Runs `f` on the tokio runtime and waits for it on the GTK main loop.
pub(crate) async fn on_rt<T: Send + 'static>(
    rt: &Handle,
    f: impl Future<Output = T> + Send + 'static,
) -> Option<T> {
    rt.spawn(f).await.ok()
}

/// The text of a D-Bus error for the user.
pub(crate) fn explain(e: &Error) -> String {
    sjurygg_ui_model::explain(e, tr)
}

pub(crate) use sjurygg_ui_model::NOT_RUNNING;

/// The subtitle of the window: the file name for one file, else the count.
fn files_text(uris: &[String]) -> String {
    match uris {
        [] => tr("No files"),
        [one] => gio::File::for_uri(one)
            .basename()
            .map(|b| b.display().to_string())
            .unwrap_or_else(|| one.clone()),
        _ => {
            let n = uris.len();
            dngettext(
                DOMAIN,
                "{n} file",
                "{n} files",
                u32::try_from(n).unwrap_or(u32::MAX),
            )
            .replace("{n}", &n.to_string())
        }
    }
}

struct Ui {
    rt: Handle,
    uris: Vec<String>,
    cast_mode: &'static str,
    window: adw::ApplicationWindow,
    title: adw::WindowTitle,
    banner: adw::Banner,
    page: adw::PreferencesPage,
    /// The devices that the user added. Hidden when there is none.
    added: adw::PreferencesGroup,
    /// The discovered devices, or the row "Searching…" or "No devices".
    found: adw::PreferencesGroup,
    rows: RefCell<Vec<(adw::PreferencesGroup, adw::ActionRow)>>,
    add: adw::EntryRow,
    toasts: adw::ToastOverlay,
    daemon: RefCell<Option<Daemon1Proxy<'static>>>,
    /// The focus went to the first device row once.
    focused: Cell<bool>,
}

impl Ui {
    fn build(app: &adw::Application, rt: Handle, uris: Vec<String>, cast_mode: &'static str) {
        let title = adw::WindowTitle::new(&tr("Cast to Device"), &files_text(&uris));
        let header = adw::HeaderBar::new();
        header.set_title_widget(Some(&title));
        header.set_decoration_layout(Some(":close"));
        let banner = down_banner();

        let added = adw::PreferencesGroup::builder()
            .title(tr("Added devices"))
            .build();
        let found = adw::PreferencesGroup::builder()
            .title(tr("Found on this network"))
            .build();
        let add = add_row();
        let add_group = adw::PreferencesGroup::builder()
            .description(tr("IP address, host name or fcast:// link"))
            .build();
        add_group.add(&add);
        let page = adw::PreferencesPage::new();
        page.add(&added);
        page.add(&found);
        page.add(&add_group);

        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&page));
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.add_top_bar(&banner);
        view.set_content(Some(&toasts));

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title(tr("Cast to Device"))
            .default_width(380)
            .default_height(500)
            .content(&view)
            .build();
        // Escape closes the picker.
        let keys = gtk::ShortcutController::new();
        keys.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("Escape"),
            Some(gtk::NamedAction::new("window.close")),
        ));
        window.add_controller(keys);

        let ui = Rc::new(Ui {
            rt,
            uris,
            cast_mode,
            window,
            title,
            banner,
            page,
            added,
            found,
            rows: RefCell::new(Vec::new()),
            add,
            toasts,
            daemon: RefCell::new(None),
            focused: Cell::new(false),
        });
        ui.show_rows(Some(&[]));
        let u = ui.clone();
        ui.add.connect_apply(move |row| {
            add_device(&u.rt, u.daemon.borrow().clone(), row, &u.toasts);
        });
        let u = ui.clone();
        ui.banner.connect_button_clicked(move |_| {
            glib::spawn_future_local(u.clone().connect());
        });
        ui.window.present();
        ui.add.grab_focus();
        glib::spawn_future_local(ui.connect());
    }

    fn toast(&self, text: &str) {
        self.toasts.add_toast(toast(text));
    }

    /// Mockup 9 state C: the banner stays until the daemon answers.
    fn show_down(self: &Rc<Self>, reason: &str) {
        eprintln!("sjurygg-gtk: {reason}");
        reveal(&self.banner, true);
        self.page.set_sensitive(false);
        self.show_rows(None);
    }

    /// Connects to sjuryggd, lists the devices, and lists them again on each `DevicesChanged`.
    async fn connect(self: Rc<Self>) {
        let first = on_rt(&self.rt, async {
            tokio::time::timeout(FIRST_CALL_LIMIT, async {
                let conn = zbus::Connection::session().await?;
                let daemon = Daemon1Proxy::new(&conn).await?;
                let devices = daemon.list_devices().await?;
                Ok::<_, Error>((daemon, devices))
            })
            .await
        })
        .await;
        let (daemon, devices) = match first {
            Some(Ok(Ok(d))) => d,
            Some(Ok(Err(e))) => return self.show_down(&format!("{e:?}")),
            Some(Err(_)) => return self.show_down("no answer in 5 s"),
            None => return self.show_down("the D-Bus task ended"),
        };
        reveal(&self.banner, false);
        self.page.set_sensitive(true);
        self.daemon.replace(Some(daemon.clone()));
        self.show_rows(Some(&devices));
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        self.rt.spawn(async move {
            let Ok(mut changes) = daemon.receive_devices_changed().await else {
                return;
            };
            while changes.next().await.is_some() {
                // A full channel already asks for a new list. A closed one: the window is gone.
                if let Err(tokio::sync::mpsc::error::TrySendError::Closed(())) = tx.try_send(()) {
                    return;
                }
            }
        });
        while rx.recv().await.is_some() {
            self.clone().refresh().await;
        }
    }

    async fn refresh(self: Rc<Self>) {
        let Some(daemon) = self.daemon.borrow().clone() else {
            return;
        };
        match on_rt(&self.rt, async move { daemon.list_devices().await }).await {
            Some(Ok(devices)) => self.show_rows(Some(&devices)),
            Some(Err(e)) => self.toast(&explain(&e)),
            None => {}
        }
    }

    /// `None`: the daemon is down (state C).
    fn show_rows(self: &Rc<Self>, devices: Option<&[DeviceRow]>) {
        for (group, row) in self.rows.take() {
            group.remove(&row);
        }
        let mut rows = self.rows.borrow_mut();
        let mut add = |group: &adw::PreferencesGroup, row: adw::ActionRow| {
            group.add(&row);
            rows.push((group.clone(), row));
        };
        let [added, found] = model::rows(devices.unwrap_or_default(), tr);
        let empty = added.is_empty() && found.is_empty();
        self.added.set_visible(!added.is_empty());
        self.found.set_visible(empty || !found.is_empty());
        if devices.is_none() {
            let none = adw::ActionRow::builder().title(tr("No devices")).build();
            add(&self.found, none);
            return;
        }
        if empty {
            let searching = adw::ActionRow::builder().title(tr("Searching…")).build();
            let spinner = gtk::Spinner::builder().spinning(true).build();
            searching.add_prefix(&spinner);
            searching.add_css_class("dim-label");
            add(&self.found, searching);
        }
        let added = added.iter().map(|r| (&self.added, r));
        for (group, r) in added.chain(found.iter().map(|r| (&self.found, r))) {
            let row = adw::ActionRow::builder()
                .title(&r.title)
                // The name comes from the network (trust boundary B3): plain text, never markup.
                .use_markup(false)
                .activatable(true)
                .sensitive(!self.uris.is_empty())
                .build();
            if !r.subtitle.is_empty() {
                row.set_subtitle(&r.subtitle);
            }
            let (ui, id, name) = (self.clone(), r.id.clone(), r.title.clone());
            row.connect_activated(move |_| {
                glib::spawn_future_local(ui.clone().cast(id.clone(), name.clone()));
            });
            add(group, row);
        }
        // With files and an empty Add field, Enter casts to the first device.
        if !self.focused.get()
            && !self.uris.is_empty()
            && self.add.text().is_empty()
            && let Some((_, first)) = rows.first().filter(|_| !empty)
        {
            first.grab_focus();
            self.focused.set(true);
        }
    }

    async fn cast(self: Rc<Self>, id: String, name: String) {
        let Some(daemon) = self.daemon.borrow().clone() else {
            return;
        };
        self.added.set_sensitive(false);
        self.found.set_sensitive(false);
        self.title
            .set_subtitle(&tr("Connecting to {name}…").replace("{name}", &name));
        let (uris, mode, d) = (self.uris.clone(), self.cast_mode, daemon.clone());
        let cast_id = id.clone();
        let r = on_rt(&self.rt, async move {
            let uris: Vec<&str> = uris.iter().map(String::as_str).collect();
            d.cast(&uris, &cast_id, mode).await.map(|_| None)
        })
        .await;
        // The device plays a queue: mockup 3 asks in this window (REQ-CST-021).
        let r = match r {
            Some(Err(Error::AskUser)) => {
                let (name, item) = queue_dialog::playing(&self.rt, &daemon, &id).await;
                let parent = self.window.clone().upcast::<gtk::Widget>();
                match queue_dialog::ask(Some(&parent), name.as_deref(), &item, self.uris.len())
                    .await
                {
                    Some(choice) => {
                        Some(queue_dialog::send(&self.rt, &daemon, &id, &self.uris, choice).await)
                    }
                    None => None,
                }
            }
            r => r,
        };
        match r {
            Some(Ok(None)) => return self.window.close(),
            // The cast started; only the setting failed. The window closes after the message, and the devices stay
            // off: no second cast.
            Some(Ok(Some(e))) => {
                let toast = toast(&explain(&e));
                let window = self.window.clone();
                toast.connect_dismissed(move |_| window.close());
                self.toasts.add_toast(toast);
                return;
            }
            Some(Err(e)) => self.toast(&explain(&e)),
            None => {}
        }
        self.title.set_subtitle(&files_text(&self.uris));
        self.added.set_sensitive(true);
        self.found.set_sensitive(true);
    }
}

/// A toast with `text` as plain text. `adw::Toast` parses its title as Pango markup by default (libadwaita 1.4 and
/// later), and error texts can hold a device name from the network (trust boundary B3).
pub(crate) fn toast(text: &str) -> adw::Toast {
    adw::Toast::builder().title(text).use_markup(false).build()
}

/// The banner of a window when sjuryggd does not answer (mockup 9, state C). The window connects the button. Show
/// and hide it with [`reveal`].
pub(crate) fn down_banner() -> adw::Banner {
    adw::Banner::builder()
        .title(tr(NOT_RUNNING))
        .button_label(tr("Try Again"))
        .revealed(false)
        .visible(false)
        .build()
}

/// Shows or hides `banner`. A banner that is not revealed is also not visible, so that a screen reader does not find
/// it in the window (REQ-L10N-010).
pub(crate) fn reveal(banner: &adw::Banner, on: bool) {
    banner.set_visible(on);
    banner.set_revealed(on);
}

/// The row "Add device by address or QR…" of the picker and the preferences. AdwEntryRow shows the apply button after
/// an edit. A new text clears the error mark.
pub(crate) fn add_row() -> adw::EntryRow {
    let add = adw::EntryRow::builder()
        .title(tr("Add device by address or QR…"))
        .show_apply_button(true)
        .build();
    add.connect_changed(|row| row.remove_css_class("error"));
    show_row_on_focus(&add, &add);
    add
}

/// The scrolled page shows all of `row`. This runs on the second frame: after the scroll of GTK to the focused widget,
/// and after the layout of rows that were just added.
pub(crate) fn show_row(row: &impl IsA<gtk::Widget>) {
    let first = std::cell::Cell::new(true);
    row.add_tick_callback(move |row, _| {
        if first.replace(false) {
            return glib::ControlFlow::Continue;
        }
        if let Some(v) = row
            .ancestor(gtk::Viewport::static_type())
            .and_downcast::<gtk::Viewport>()
        {
            v.scroll_to(row, None);
        }
        glib::ControlFlow::Break
    });
}

/// When the focus goes into `widget`, the scrolled page shows all of `row`, not only the focused part. Returns the
/// focus controller.
pub(crate) fn show_row_on_focus(
    widget: &impl IsA<gtk::Widget>,
    row: &impl IsA<gtk::Widget>,
) -> gtk::EventControllerFocus {
    let focus = gtk::EventControllerFocus::new();
    // `widget` owns the controller, and `row` contains `widget`: a weak reference, so that there is no cycle.
    let row = row.as_ref().downgrade();
    focus.connect_enter(move |_| {
        if let Some(row) = row.upgrade() {
            show_row(&row);
        }
    });
    widget.add_controller(focus.clone());
    focus
}

/// "Add device by address or QR…" of the picker and the preferences: `AddDevice` with the text of `row`. The daemon
/// sends `DevicesChanged` after it, and the device list of the window follows that signal.
pub(crate) fn add_device(
    rt: &Handle,
    daemon: Option<Daemon1Proxy<'static>>,
    row: &adw::EntryRow,
    toasts: &adw::ToastOverlay,
) {
    let Some(daemon) = daemon else {
        return toasts.add_toast(toast(&tr(NOT_RUNNING)));
    };
    let text = row.text().trim().to_owned();
    if text.is_empty() {
        return;
    }
    let (rt, row, toasts) = (rt.clone(), row.clone(), toasts.clone());
    glib::spawn_future_local(async move {
        match on_rt(&rt, async move { daemon.add_device(&text).await }).await {
            Some(Ok(_)) => {
                // An edit with show-apply-button off does not show the button: the empty field has no extra Tab stop.
                // (Set show-apply-button off only for this: AdwEntryRow then misses the next edit, libadwaita 1.9.)
                row.set_show_apply_button(false);
                row.set_text("");
                row.set_show_apply_button(true);
                toasts.add_toast(toast(&tr("Device added")));
            }
            Some(Err(e)) => {
                row.add_css_class("error");
                toasts.add_toast(toast(&explain(&e)));
            }
            None => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn ui_040_command_line() {
        let picker = |cast_mode, files: &[&str]| {
            Ok(Mode::Picker {
                cast_mode,
                files: args(files),
            })
        };
        assert_eq!(
            parse(&args(&["--picker", "/a.mkv", "b"])),
            picker("ask", &["/a.mkv", "b"])
        );
        assert_eq!(
            parse(&args(&["--picker", "--append", "--", "--x.mkv"])),
            picker("append", &["--x.mkv"])
        );
        assert_eq!(
            parse(&args(&["--picker", "--replace", "a"])),
            picker("replace", &["a"])
        );
        assert_eq!(parse(&args(&["--picker"])), picker("ask", &[]));
        assert_eq!(parse(&args(&["--preferences"])), Ok(Mode::Preferences));
        let player = |d: Option<&str>| {
            Ok(Mode::Player {
                device: d.map(str::to_owned),
            })
        };
        assert_eq!(parse(&args(&["--player"])), player(None));
        assert_eq!(
            parse(&args(&["--player", "cast:a b"])),
            player(Some("cast:a b"))
        );
        assert_eq!(
            parse(&args(&["--player", "--", "cast:a"])),
            player(Some("cast:a"))
        );
        assert_eq!(
            parse(&args(&[
                "--ask-queue",
                "--device",
                "cast:a b",
                "--",
                "/a.mkv",
                "--b"
            ])),
            Ok(Mode::AskQueue {
                device: "cast:a b".into(),
                files: args(&["/a.mkv", "--b"])
            })
        );
        assert_eq!(
            parse(&args(&[
                "--ask-queue",
                "--device",
                "cast:a",
                "--print-choice"
            ])),
            Ok(Mode::PrintChoice {
                device: "cast:a".into()
            })
        );
        for bad in [
            &[
                "--ask-queue",
                "--device",
                "cast:a",
                "--print-choice",
                "/a.mkv",
            ][..],
            &[
                "--ask-queue",
                "--device",
                "cast:a",
                "--",
                "/a.mkv",
                "--print-choice",
            ],
            &["--ask-queue", "--device", "cast:a", "/a.mkv"],
            &["--ask-queue", "--device", "cast:a", "--"],
            &["--ask-queue", "cast:a", "--", "/a.mkv"],
            &["--ask-queue"],
            &[],
            &["a.mkv"],
            &["--picker", "a", "--append"],
            &["--preferences", "x"],
            &["--player", "--picker"],
            &["--player", "a", "b"],
            &["--player", "--", "--x"],
        ] {
            assert!(parse(&args(bad)).is_err(), "{bad:?}");
        }
    }

    /// REQ-UI-030 form: each error says what happened and what to do; daemon text stays visible.
    #[test]
    fn ui_040_explain() {
        assert_eq!(explain(&Error::Unavailable("sessions".into())), NOT_RUNNING);
        assert_eq!(
            explain(&Error::ZBus(zbus::Error::Failure("x".into()))),
            NOT_RUNNING
        );
        assert_eq!(
            explain(&Error::InvalidArgument("address bad".into())),
            "Not valid: address bad"
        );
        assert!(explain(&Error::InvalidUri("file:///x".into())).ends_with(": file:///x"));
        assert!(explain(&Error::UnknownDevice("cast:a".into())).contains("Pick another device"));
    }

    /// B3: a toast shows markup characters as they are. libadwaita needs a display. The test uses only X11 with
    /// DISPLAY set and WAYLAND_DISPLAY unset (Xvfb), never the Wayland session of the desktop. Else it skips.
    #[test]
    fn toast_is_plain_text() {
        let x11 =
            std::env::var_os("DISPLAY").is_some() && std::env::var_os("WAYLAND_DISPLAY").is_none();
        if !x11 {
            return eprintln!(
                "toast_is_plain_text: skipped, needs DISPLAY (Xvfb) and no WAYLAND_DISPLAY"
            );
        }
        gtk::gdk::set_allowed_backends("x11");
        if let Err(e) = adw::init() {
            return eprintln!("toast_is_plain_text: skipped, no X11 display: {e}");
        }
        let t = toast("<b>x</b> & y");
        assert_eq!(t.title().as_deref(), Some("<b>x</b> & y"));
        assert!(!t.uses_markup());
    }

    #[test]
    fn ui_040_files_text() {
        assert_eq!(files_text(&[]), "No files");
        assert_eq!(files_text(&args(&["file:///v/ep01.mkv"])), "ep01.mkv");
        assert_eq!(files_text(&args(&["file:///a", "file:///b"])), "2 files");
    }
}
