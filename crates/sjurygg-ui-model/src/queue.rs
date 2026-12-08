//! The dialog of mockup 3 (REQ-CST-021) without a toolkit: its text, the device and item for it, and the cast with
//! the choice. `sjurygg-gtk` and `sjurygg-qt` show it. `--ask-queue --device DEVICE-ID -- FILES` casts the files with
//! the choice. `--ask-queue --device DEVICE-ID --print-choice` casts nothing (REQ-WEB-060): a caller that got
//! `AskUser` for a web cast starts it, and the program writes one word and a newline to stdout.

use std::collections::HashMap;
use std::time::Duration;

use sjurygg_dbus::zbus::fdo;
use sjurygg_dbus::zbus::{OwnedVariant, Variant};
use sjurygg_dbus::{Daemon1Proxy, Error, keys};

const SESSION_IFACE: &str = "io.github.wireless_cable.Sjurygg.Session1";
/// The dialog text waits this long for the device name and the current item. Then it shows less text.
const TEXT_LIMIT: Duration = Duration::from_secs(2);

/// The word when the user closes the dialog. The other words are the `Cast` modes `replace` and `append`.
pub const CANCEL: &str = "cancel";

/// The device ID of `--device DEVICE-ID --print-choice`: the arguments after `--ask-queue`. `None` for other
/// arguments, also for files: the caller casts, not this program. The device ID is network text (trust boundary
/// B3): one argument after `--device`.
pub fn print_choice_device(rest: &[String]) -> Option<String> {
    match rest {
        [opt, id, flag] if opt == "--device" && flag == "--print-choice" => Some(id.clone()),
        _ => None,
    }
}

/// The stored choice of REQ-SET-002 from `GetSettings`: `replace` or `append`. `None` for `ask` and for a
/// missing or wrong value: then the dialog asks.
pub fn stored_choice(settings: &HashMap<String, OwnedVariant>) -> Option<&'static str> {
    let value = settings.get(keys::ALREADY_PLAYING)?.try_clone().ok()?;
    match String::try_from(value).ok()?.as_str() {
        "replace" => Some("replace"),
        "append" => Some("append"),
        _ => None,
    }
}

/// The mode of `--ask-queue`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    /// `--device DEVICE-ID -- FILES`: the dialog casts the files.
    Cast { device: String, files: Vec<String> },
    /// `--device DEVICE-ID --print-choice`: the dialog casts nothing and writes the word.
    Print { device: String },
}

/// The arguments after `--ask-queue`. `None`: a usage error. The device ID is network text (B3): one argument after
/// `--device`, never an option.
pub fn parse(rest: &[String]) -> Option<Ask> {
    if rest.last().is_some_and(|a| a == "--print-choice") {
        return print_choice_device(rest).map(|device| Ask::Print { device });
    }
    match rest {
        [opt, id, sep, files @ ..] if opt == "--device" && sep == "--" && !files.is_empty() => {
            Some(Ask::Cast {
                device: id.clone(),
                files: files.to_vec(),
            })
        }
        _ => None,
    }
}

/// What the user picked. `None` from the dialog: Cancel or Escape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choice {
    /// The `mode` argument of `Cast`: `append` or `replace`.
    pub mode: &'static str,
    pub remember: bool,
}

/// The heading and the body of mockup 3. `name` and `item` come from the network (trust boundary B3): the dialog
/// shows them as plain text. `name` is `None` and `item` is empty when the daemon does not tell them. `ngettext`
/// gives the singular or plural translation for `files`.
pub fn texts(
    name: Option<&str>,
    item: &str,
    files: usize,
    tr: impl Fn(&str) -> String,
    ngettext: impl Fn(&str, &str, u32) -> String,
) -> (String, String) {
    let n = u32::try_from(files).unwrap_or(u32::MAX);
    let body = if item.is_empty() {
        ngettext(
            "What should happen with the new file?",
            "What should happen with the {n} new files?",
            n,
        )
    } else {
        ngettext(
            "{item} is on the TV. What should happen with the new file?",
            "{item} is on the TV. What should happen with the {n} new files?",
            n,
        )
    };
    // `{item}` last: a title with `{n}` in it stays as it is.
    let body = body
        .replace("{n}", &files.to_string())
        .replace("{item}", item);
    let heading = match name {
        Some(name) => tr("{name} is playing").replace("{name}", name),
        None => tr("The device is playing"),
    };
    (heading, body)
}

/// The device name and the title of the current item of `id`, for the dialog text. `None` and an empty title when
/// the daemon does not tell them in [`TEXT_LIMIT`]. Runs on the tokio runtime.
pub async fn playing(daemon: &Daemon1Proxy<'static>, id: &str) -> (Option<String>, String) {
    let found = tokio::time::timeout(TEXT_LIMIT, async {
        let name = daemon
            .list_devices()
            .await
            .ok()
            .and_then(|rows| rows.into_iter().find(|r| r.id == id))
            .map(|r| r.name);
        let om = fdo::ObjectManagerProxy::builder(daemon.inner().connection())
            .destination(sjurygg_dbus::APP_ID)
            .path(sjurygg_dbus::DAEMON_PATH);
        let objects = match om.build().await {
            Ok(om) => om.get_managed_objects().await.unwrap_or_default(),
            Err(_) => Default::default(),
        };
        let text = |props: &HashMap<String, OwnedVariant>, key: &str| {
            props
                .get(key)
                .and_then(|v| v.try_clone().ok())
                .and_then(|v| String::try_from(v).ok())
                .unwrap_or_default()
        };
        let item = objects
            .values()
            .filter_map(|ifaces| ifaces.get(SESSION_IFACE))
            .find(|p| {
                text(p, "Device") == id
                    && !matches!(text(p, "State").as_str(), "stopped" | "failed")
            })
            .map(|p| text(p, "Item"))
            .unwrap_or_default();
        (name, item)
    })
    .await;
    found.unwrap_or((None, String::new()))
}

/// Writes the choice into the setting of REQ-SET-002, so that the daemon does not ask again.
pub async fn remember(daemon: &Daemon1Proxy<'static>, mode: &str) -> Result<(), Error> {
    daemon
        .set_setting(keys::ALREADY_PLAYING, &Variant::from(mode))
        .await
}

/// Casts with the choice. With "Remember my choice" it then writes the setting. `Err`: the cast failed.
/// `Ok(Some(e))`: the cast started, but the setting did not change. Runs on the tokio runtime.
pub async fn send(
    daemon: &Daemon1Proxy<'static>,
    id: &str,
    uris: &[String],
    choice: Choice,
) -> Result<Option<Error>, Error> {
    let refs: Vec<&str> = uris.iter().map(String::as_str).collect();
    daemon.cast(&refs, id, choice.mode).await?;
    if !choice.remember {
        return Ok(None);
    }
    Ok(remember(daemon, choice.mode).await.err())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn ut_web_060_print_choice_arguments() {
        assert_eq!(
            print_choice_device(&args(&["--device", "cast:a b", "--print-choice"])),
            Some("cast:a b".into())
        );
        for bad in [
            &["--device", "cast:a", "--print-choice", "/a.mkv"][..],
            &["--device", "cast:a", "--print-choice", "--", "/a.mkv"],
            &["--device", "cast:a", "--", "/a.mkv"],
            &["--print-choice", "--device", "cast:a"],
            &["--device", "--print-choice"],
            &[],
        ] {
            assert_eq!(print_choice_device(&args(bad)), None, "{bad:?}");
        }
    }

    #[test]
    fn ut_web_060_stored_choice() {
        let with = |v: Variant<'_>| {
            HashMap::from([(
                keys::ALREADY_PLAYING.to_owned(),
                OwnedVariant::try_from(v).unwrap_or_else(|_| unreachable!()),
            )])
        };
        assert_eq!(
            stored_choice(&with(Variant::from("replace"))),
            Some("replace")
        );
        assert_eq!(
            stored_choice(&with(Variant::from("append"))),
            Some("append")
        );
        assert_eq!(stored_choice(&with(Variant::from("ask"))), None);
        assert_eq!(stored_choice(&with(Variant::from(7u32))), None);
        assert_eq!(stored_choice(&HashMap::new()), None);
    }

    /// Mockup 3 text, with the English plural forms. Device text stays as it is.
    #[test]
    fn ut_cst_021_dialog_text() {
        let tr = |s: &str| s.to_owned();
        let ngettext = |one: &str, many: &str, n: u32| if n == 1 { one } else { many }.to_owned();
        assert_eq!(
            texts(Some("Living Room TV"), "ep01.mkv", 2, tr, ngettext),
            (
                "Living Room TV is playing".into(),
                "ep01.mkv is on the TV. What should happen with the 2 new files?".into()
            )
        );
        assert_eq!(
            texts(None, "", 1, tr, ngettext),
            (
                "The device is playing".into(),
                "What should happen with the new file?".into()
            )
        );
        assert_eq!(
            texts(Some("{name}"), "a {n} b", 3, tr, ngettext),
            (
                "{name} is playing".into(),
                "a {n} b is on the TV. What should happen with the 3 new files?".into()
            )
        );
    }

    #[test]
    fn ut_cst_021_ask_queue_arguments() {
        assert_eq!(
            parse(&args(&["--device", "cast:a b", "--", "/a.mkv", "--b"])),
            Some(Ask::Cast {
                device: "cast:a b".into(),
                files: args(&["/a.mkv", "--b"])
            })
        );
        assert_eq!(
            parse(&args(&["--device", "cast:a", "--print-choice"])),
            Some(Ask::Print {
                device: "cast:a".into()
            })
        );
        for bad in [
            &["--device", "cast:a", "--print-choice", "/a.mkv"][..],
            &["--device", "cast:a", "--", "/a.mkv", "--print-choice"],
            &["--device", "cast:a", "/a.mkv"],
            &["--device", "cast:a", "--"],
            &["cast:a", "--", "/a.mkv"],
            &[],
        ] {
            assert_eq!(parse(&args(bad)), None, "{bad:?}");
        }
    }
}
