//! The dialog of mockup 3 (REQ-CST-021): the device plays a sjurygg queue, and `Cast` with the mode `ask` answered
//! `AskUser`. The user picks "Add to the queue" or "Replace and play now". With "Remember my choice", the choice goes
//! into the setting of REQ-SET-002 (`SetSetting`), so the daemon does not ask again. The picker shows the dialog in
//! its window. `sjurygg-gtk --ask-queue` shows it alone for the file managers and the CLI.

use adw::prelude::*;
use gettextrs::dngettext;
use gtk::{gdk, glib};
use sjurygg_dbus::{Daemon1Proxy, Error};
pub(crate) use sjurygg_ui_model::queue::Choice;
use sjurygg_ui_model::queue::{self as model};
use tokio::runtime::Handle;

use crate::{DOMAIN, on_rt, tr};

/// The device name and the title of the current item ([`model::playing`]), on the runtime.
pub(crate) async fn playing(
    rt: &Handle,
    daemon: &Daemon1Proxy<'static>,
    id: &str,
) -> (Option<String>, String) {
    let (daemon, id) = (daemon.clone(), id.to_owned());
    on_rt(rt, async move { model::playing(&daemon, &id).await })
        .await
        .unwrap_or((None, String::new()))
}

/// Shows the dialog over `parent` (a separate window with `None`) and waits for the user.
pub(crate) async fn ask(
    parent: Option<&gtk::Widget>,
    name: Option<&str>,
    item: &str,
    files: usize,
) -> Option<Choice> {
    let (heading, body) = model::texts(name, item, files, tr, |one, many, n| {
        dngettext(DOMAIN, one, many, n)
    });
    let dialog = adw::AlertDialog::new(Some(&heading), Some(&body));
    let rows = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    // The row takes the focus: one Tab stop for each row.
    let append = gtk::CheckButton::builder()
        .active(true)
        .can_focus(false)
        .build();
    let replace = gtk::CheckButton::builder()
        .group(&append)
        .can_focus(false)
        .build();
    for (button, label) in [
        (&append, tr("Add to the queue")),
        (&replace, tr("Replace and play now")),
    ] {
        let row = adw::ActionRow::builder()
            .title(label)
            .activatable_widget(button)
            .build();
        row.add_prefix(button);
        rows.append(&row);
    }
    // Mockup 3 shows the box on. Only the box and its label take a click.
    let label = gtk::Label::builder()
        .label(tr("Remember my choice"))
        .margin_start(4)
        .build();
    let remember = gtk::CheckButton::builder()
        .child(&label)
        .active(true)
        .halign(gtk::Align::Start)
        .build();
    let extra = gtk::Box::new(gtk::Orientation::Vertical, 12);
    extra.append(&rows);
    extra.append(&remember);
    dialog.set_extra_child(Some(&extra));
    dialog.add_responses(&[("cancel", &tr("Cancel")), ("send", &tr("Send"))]);
    dialog.set_response_appearance("send", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("send"));
    dialog.set_close_response("cancel");
    // Return sends from a row or the box too. A focused row or box would else use Return, and the box
    // would change. The buttons keep their own Return: Cancel stays Cancel.
    let enter = gtk::EventControllerKey::new();
    enter.set_propagation_phase(gtk::PropagationPhase::Capture);
    // Weak: the dialog owns the controller.
    let (d, e) = (dialog.downgrade(), extra.downgrade());
    enter.connect_key_pressed(move |_, key, _, _| {
        let (Some(d), Some(e)) = (d.upgrade(), e.upgrade()) else {
            return glib::Propagation::Proceed;
        };
        let in_extra = d.focus().is_some_and(|f| f.is_ancestor(&e));
        if in_extra
            && matches!(
                key,
                gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::ISO_Enter
            )
        {
            d.set_close_response("send");
            d.close();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    dialog.add_controller(enter);
    let answer = dialog.choose_future(parent).await;
    (answer == "send").then(|| Choice {
        mode: if replace.is_active() {
            "replace"
        } else {
            "append"
        },
        remember: remember.is_active(),
    })
}

/// [`model::send`] on the runtime.
pub(crate) async fn send(
    rt: &Handle,
    daemon: &Daemon1Proxy<'static>,
    id: &str,
    uris: &[String],
    choice: Choice,
) -> Result<Option<Error>, Error> {
    let (daemon, id, uris) = (daemon.clone(), id.to_owned(), uris.to_vec());
    on_rt(
        rt,
        async move { model::send(&daemon, &id, &uris, choice).await },
    )
    .await
    .unwrap_or_else(|| Err(Error::Unavailable("the D-Bus task ended".into())))
}

/// Shows `e` in a dialog of its own and waits until the user closes it. The text also goes to stderr.
async fn show_error(e: &Error) {
    let text = crate::explain(e);
    eprintln!("sjurygg-gtk: {text}");
    let dialog = adw::AlertDialog::new(None, Some(&text));
    dialog.add_response("close", &tr("Close"));
    dialog.choose_future(None::<&gtk::Widget>).await;
}

/// `sjurygg-gtk --ask-queue --print-choice` (REQ-WEB-060): the word for the caller, with no cast. A stored choice
/// gives its word with no dialog. With "Remember my choice", the choice goes into the setting; a dialog shows a
/// setting error, and the word stays. `None`: the daemon does not answer, and a dialog shows the error.
pub(crate) async fn choose_alone(rt: Handle, id: String) -> Option<&'static str> {
    let daemon = match connect(&rt).await? {
        Ok(d) => d,
        Err(e) => {
            show_error(&e).await;
            return None;
        }
    };
    let d = daemon.clone();
    let settings = on_rt(&rt, async move { d.get_settings().await }).await;
    let stored = match settings {
        Some(Ok(s)) => model::stored_choice(&s),
        Some(Err(e)) => {
            show_error(&e).await;
            return None;
        }
        None => return None,
    };
    if let Some(word) = stored {
        return Some(word);
    }
    let (name, item) = playing(&rt, &daemon, &id).await;
    let Some(choice) = ask(None, name.as_deref(), &item, 1).await else {
        return Some(model::CANCEL);
    };
    if choice.remember {
        let mode = choice.mode;
        let set = on_rt(&rt, async move { model::remember(&daemon, mode).await }).await;
        if let Some(Err(e)) = set {
            show_error(&e).await;
        }
    }
    Some(choice.mode)
}

/// The daemon proxy on the session bus. `None`: the D-Bus task ended.
async fn connect(rt: &Handle) -> Option<Result<Daemon1Proxy<'static>, Error>> {
    on_rt(rt, async {
        let conn = sjurygg_dbus::zbus::Connection::session().await?;
        Ok::<_, Error>(Daemon1Proxy::new(&conn).await?)
    })
    .await
}

/// `sjurygg-gtk --ask-queue`: the dialog alone. Returns false when the cast or the setting failed; a dialog shows
/// the error.
pub(crate) async fn run_alone(rt: Handle, id: String, uris: Vec<String>) -> bool {
    let daemon = match connect(&rt).await {
        Some(Ok(d)) => d,
        Some(Err(e)) => {
            show_error(&e).await;
            return false;
        }
        None => return false,
    };
    let (name, item) = playing(&rt, &daemon, &id).await;
    let Some(choice) = ask(None, name.as_deref(), &item, uris.len()).await else {
        return true;
    };
    match send(&rt, &daemon, &id, &uris, choice).await {
        Ok(None) => true,
        Ok(Some(e)) | Err(e) => {
            show_error(&e).await;
            false
        }
    }
}
