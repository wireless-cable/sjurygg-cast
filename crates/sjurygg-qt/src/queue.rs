//! The dialog of mockup 3 alone (REQ-CST-021, REQ-WEB-060): the `QueueDialog` object for `qml/QueueWindow.qml`. The same
//! command line and the same result as `sjurygg-gtk --ask-queue`. The texts, the device and item, and the cast come
//! from `sjurygg_ui_model::queue`.

use core::pin::Pin;
use std::sync::Mutex;

use cxx_qt::{CxxQtType, Threading};
use cxx_qt_lib::QString;
use sjurygg_dbus::{Daemon1Proxy, Error};
use sjurygg_ui_model::queue::{self as model, Ask, Choice};

use crate::bridge::qobject;
use crate::player::RUNTIME;
use crate::tr;

/// The mode of the command line; `main` sets it before the window loads.
pub static MODE: Mutex<Option<Ask>> = Mutex::new(None);

/// The result for `main` after the window closed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    /// `--print-choice`: the word for stdout. `None`: no word.
    pub word: Option<&'static str>,
    /// The exit status is 1: the daemon did not answer, or the cast or the setting failed.
    pub failed: bool,
}

pub static OUTCOME: Mutex<Outcome> = Mutex::new(Outcome {
    word: None,
    failed: false,
});

fn outcome(f: impl FnOnce(&mut Outcome)) {
    if let Ok(mut o) = OUTCOME.lock() {
        f(&mut o);
    }
}

#[derive(Default)]
pub struct QueueRust {
    pub(crate) heading: QString,
    pub(crate) body: QString,
    pub(crate) ready: bool,
    pub(crate) error: QString,
    pub(crate) self_check: bool,
    pub(crate) self_check_cancel: bool,
    daemon: Option<Daemon1Proxy<'static>>,
    /// The user answered: a later close of the window does nothing.
    answered: bool,
}

impl qobject::QueueDialog {
    pub fn start(mut self: Pin<&mut Self>) {
        crate::LOADED.store(true, std::sync::atomic::Ordering::Relaxed);
        self.as_mut()
            .set_self_check(crate::SELF_CHECK.load(std::sync::atomic::Ordering::Relaxed));
        self.as_mut().set_self_check_cancel(
            crate::SELF_CHECK_CANCEL.load(std::sync::atomic::Ordering::Relaxed),
        );
        let (Some(rt), Some(ask)) = (RUNTIME.get(), MODE.lock().ok().and_then(|m| m.clone()))
        else {
            return self.finished();
        };
        let (device, files) = match &ask {
            Ask::Cast { device, files } => (device.clone(), files.len()),
            Ask::Print { device } => (device.clone(), 1),
        };
        let print = matches!(ask, Ask::Print { .. });
        let qt = self.qt_thread();
        rt.spawn(async move {
            let daemon = async {
                let conn = zbus::Connection::session().await?;
                Ok::<_, Error>(Daemon1Proxy::new(&conn).await?)
            };
            let daemon = match daemon.await {
                Ok(d) => d,
                Err(e) => {
                    let _ = qt.queue(move |p| p.fail(&e));
                    return;
                }
            };
            // `--print-choice` with a stored choice: the word with no dialog.
            if print {
                match daemon.get_settings().await {
                    Ok(s) => {
                        if let Some(word) = model::stored_choice(&s) {
                            outcome(|o| o.word = Some(word));
                            let _ = qt.queue(|p| p.finished());
                            return;
                        }
                    }
                    Err(e) => {
                        let _ = qt.queue(move |p| p.fail(&e));
                        return;
                    }
                }
            }
            let (name, item) = model::playing(&daemon, &device).await;
            let _ = qt.queue(move |mut p| {
                let (heading, body) =
                    model::texts(name.as_deref(), &item, files, tr, |one, many, n| {
                        gettextrs::dngettext(crate::DOMAIN, one, many, n)
                    });
                p.as_mut().rust_mut().get_mut().daemon = Some(daemon);
                p.as_mut().set_heading(QString::from(&heading));
                p.as_mut().set_body(QString::from(&body));
                p.set_ready(true);
            });
        });
    }

    /// The error in the window and on stderr. The exit status is 1; `--print-choice` writes no word.
    fn fail(mut self: Pin<&mut Self>, e: &Error) {
        let text = sjurygg_ui_model::explain(e, tr);
        eprintln!("sjurygg-qt: {text}");
        outcome(|o| o.failed = true);
        self.as_mut().set_ready(false);
        self.set_error(QString::from(&text));
    }

    /// The answer of the user. `send` false: Cancel, Escape or the close of the window.
    pub fn answer(mut self: Pin<&mut Self>, send: bool, replace: bool, remember: bool) {
        if std::mem::replace(&mut self.as_mut().rust_mut().get_mut().answered, true) {
            return;
        }
        let ask = MODE.lock().ok().and_then(|m| m.clone());
        let print = matches!(ask, Some(Ask::Print { .. }));
        // `cancel` also when no daemon proxy exists yet.
        if !send {
            if print {
                outcome(|o| o.word = Some(model::CANCEL));
            }
            return self.finished();
        }
        let (Some(rt), Some(daemon), Some(ask)) = (RUNTIME.get(), self.rust().daemon.clone(), ask)
        else {
            return self.finished();
        };
        let choice = Choice {
            mode: if replace { "replace" } else { "append" },
            remember,
        };
        if print {
            outcome(|o| o.word = Some(choice.mode));
        }
        self.as_mut().set_ready(false);
        let qt = self.qt_thread();
        rt.spawn(async move {
            let e = match ask {
                // The word stays when the setting fails.
                Ask::Print { .. } if remember => model::remember(&daemon, choice.mode).await.err(),
                Ask::Print { .. } => None,
                Ask::Cast { device, files } => {
                    // `main` made the URIs.
                    match model::send(&daemon, &device, &files, choice).await {
                        Ok(e) => e,
                        Err(e) => Some(e),
                    }
                }
            };
            let _ = qt.queue(move |mut p| match e {
                Some(e) if print => {
                    // The word stays: the exit status too.
                    p.as_mut().fail(&e);
                    outcome(|o| o.failed = false);
                }
                Some(e) => p.fail(&e),
                None => p.finished(),
            });
        });
    }

    pub fn tr(&self, text: &QString) -> QString {
        QString::from(&tr(&text.to_string()))
    }
}
