//! The Dolphin service menu (REQ-FMI-020, ARCHITECTURE.md §6, AD-7).
//!
//! The daemon writes `sjurygg.desktop` into `$XDG_DATA_HOME/kio/servicemenus/` at start and after each
//! `DevicesChanged`: a temporary file, mode 0700, then a rename over the old file. With no device it deletes the file.
//! KIO reads the file again for each context menu.
//!
//! Device names and IDs come from the network (B3). They reach the file only through [`value`] and [`exec_arg`]: no
//! line break, no control character, and every character that the desktop-entry format or the `Exec` parser reads
//! as syntax is escaped.

use crate::l10n::tr;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use sjurygg_dbus::{Daemon1Proxy, DeviceRow, menu_groups, zbus};

pub const FILE: &str = "sjurygg.desktop";

/// Most devices in the menu. Any LAN host can announce more devices than this (B3). The devices that the user added
/// come first, so the cut removes discovered ones. The others are not in the Dolphin menu; the CLI reaches them.
const MAX_DEVICES: usize = 32;

/// `$XDG_DATA_HOME/kio/servicemenus`, else `$HOME/.local/share/kio/servicemenus`.
pub fn default_dir() -> Option<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    Some(data.join("kio/servicemenus"))
}

/// A desktop-entry string value: control characters removed, `\` escaped. The other characters (`[`, `]`, `=`, `;`,
/// `%`) are plain text in a value.
fn value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            // U+2028 and U+2029 are removed earlier, in `sjurygg_core::device`.
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// One quoted `Exec` argument (desktop-entry specification, "The Exec key"): `"`, `` ` ``, `$` and `\` get a
/// backslash, `%` becomes `%%`. [`value`] is applied after this, as the specification says.
fn exec_arg(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' | '`' | '$' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '%' => out.push_str("%%"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn label(d: &DeviceRow) -> String {
    let detail = d.label_detail(tr);
    if detail.is_empty() {
        d.name.clone()
    } else {
        format!("{} — {detail}", d.name)
    }
}

/// The service menu for `devices` (mockup 2), or `None` with no device. The rows are the groups of [`menu_groups`], cut
/// to [`MAX_DEVICES`]. The action key `_SEPARATOR_` between the groups is a separator line in KIO and has no action group.
///
/// Action keys are a fixed word and a number, never device text. KIO sorts the actions by key, as text: KIO 6.2 and later
/// between two separators, KIO 5 all of them, also `_SEPARATOR_`. So the numbers have two digits, and in the order of the
/// characters `_` is between `A` and `f`.
///
/// The first line `#!/bin/false` makes the file useless as a script, also with mode 0700; KConfig skips it as a
/// comment. `X-KDE-Protocols=file`: the CLI casts local files only.
pub fn render(devices: &[DeviceRow]) -> Option<String> {
    if devices.is_empty() {
        return None;
    }
    let [mut added, mut found] = menu_groups(devices);
    added.truncate(MAX_DEVICES);
    found.truncate(MAX_DEVICES - added.len());
    let mut keys: Vec<String> = (0..added.len()).map(|n| format!("Added{n:02}")).collect();
    if !added.is_empty() && !found.is_empty() {
        keys.push("_SEPARATOR_".into());
    }
    keys.extend((0..found.len()).map(|n| format!("found{n:02}")));
    let mut out = format!(
        "#!/bin/false\n[Desktop Entry]\nType=Service\nMimeType=video/*;audio/*;image/*;inode/directory;\n\
         X-KDE-Protocols=file\nActions={};\nX-KDE-Submenu={}\nX-KDE-Priority=TopLevel\n",
        keys.join(";"),
        value(&tr("Cast to Device"))
    );
    let actions = keys.iter().filter(|k| *k != "_SEPARATOR_");
    for (key, d) in actions.zip(added.into_iter().chain(found)) {
        // `%F`: the CLI takes paths, not URIs. A device that plays answers AskUser: the CLI then starts the dialog of
        // mockup 3 (REQ-CST-021).
        let exec = format!("sjurygg cast --device {} %F", exec_arg(&d.id));
        out.push_str(&format!(
            "\n[Desktop Action {key}]\nName={}\nExec={}\n",
            value(&label(d)),
            value(&exec)
        ));
    }
    Some(out)
}

/// Writes the menu for `devices` into `dir`, or deletes it when there is no device.
pub fn write(dir: &Path, devices: &[DeviceRow]) -> std::io::Result<()> {
    let target = dir.join(FILE);
    let Some(text) = render(devices) else {
        return match std::fs::remove_file(&target) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    };
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{FILE}.tmp"));
    // A file or symbolic link at `tmp` goes first: `create_new` never follows a link.
    match std::fs::remove_file(&tmp) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let r = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(text.as_bytes())?;
        // The exec bit prevents the "untrusted program" dialog. Mode 0700 hides the device names from other users. Set after the create: the umask applies there.
        f.set_permissions(std::fs::Permissions::from_mode(0o700))?;
        drop(f);
        std::fs::rename(&tmp, &target)
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// Writes the menu now and after each `DevicesChanged`. Reads the devices through the daemon's own D-Bus API.
pub async fn run(conn: zbus::Connection, dir: PathBuf) {
    let r = async {
        let p = Daemon1Proxy::new(&conn).await?;
        let mut changed = p.receive_devices_changed().await?;
        loop {
            match p.list_devices().await {
                Ok(rows) => {
                    if let Err(e) = write(&dir, &rows) {
                        tracing::warn!("Dolphin service menu not written: {e}");
                    }
                }
                Err(e) => tracing::warn!("Dolphin service menu: ListDevices failed: {e}"),
            }
            if futures_util::StreamExt::next(&mut changed).await.is_none() {
                return Ok::<_, zbus::Error>(());
            }
        }
    };
    if let Err(e) = r.await {
        tracing::warn!("Dolphin service menu is off: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, name: &str, protocol: &str, playing: bool) -> DeviceRow {
        DeviceRow {
            id: id.into(),
            name: name.into(),
            protocol: protocol.into(),
            addresses: vec![],
            playing,
        }
    }

    const HOSTILE: &[&str] = &[
        "TV\nExec=rm -rf ~",
        "[Desktop Entry]",
        "\r\n[Desktop Action x]\nExec=sh",
        "a;b=c%u%F%%",
        "\"; rm -rf ~; \"",
        "$(touch /tmp/pwned)",
        "`id`",
        "back\\slash\\",
        "\\n\\\" end",
        "bell\u{7}tab\tesc\u{1b}",
        "line\u{2028}sep",
        "--replace",
    ];

    /// Reads a value as the specification says: `\\`, `\n`, `\t`, `\r`, `\s`.
    fn unescape_value(v: &str) -> String {
        let mut out = String::new();
        let mut it = v.chars();
        while let Some(c) = it.next() {
            if c != '\\' {
                out.push(c);
                continue;
            }
            match it.next() {
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('s') => out.push(' '),
                Some(o) => {
                    out.push('\\');
                    out.push(o);
                }
                None => out.push('\\'),
            }
        }
        out
    }

    /// Splits an unescaped `Exec` value into arguments: spaces separate, `"…"` quotes with `\` before
    /// `"` `` ` `` `$` `\`. Field codes stay as they are; `%%` is a literal `%`.
    fn split_exec(e: &str) -> Vec<String> {
        let mut args = Vec::new();
        let mut cur = String::new();
        let mut it = e.chars().peekable();
        let mut quoted = false;
        let mut any = false;
        while let Some(c) = it.next() {
            match c {
                '"' => {
                    quoted = !quoted;
                    any = true;
                }
                '\\' if quoted => cur.extend(it.next()),
                ' ' if !quoted => {
                    if any || !cur.is_empty() {
                        args.push(std::mem::take(&mut cur));
                    }
                    any = false;
                }
                '%' if it.peek() == Some(&'%') => {
                    it.next();
                    cur.push('%');
                }
                c => cur.push(c),
            }
        }
        assert!(!quoted, "open quote in {e:?}");
        if any || !cur.is_empty() {
            args.push(cur);
        }
        args
    }

    /// B3/B4: hostile names and IDs give one entry group, one action group per device, only the known keys, and an
    /// `Exec` whose only device text is the whole ID in one argument.
    #[test]
    fn fmi_020_hostile_names_cannot_break_the_file() {
        let rows: Vec<DeviceRow> = HOSTILE
            .iter()
            .map(|t| row(&format!("cast:{t}"), t, "cast", false))
            .collect();
        let text = render(&rows).unwrap_or_default();
        let mut groups = Vec::new();
        let mut execs = Vec::new();
        let mut names = Vec::new();
        assert!(text.starts_with("#!/bin/false\n"));
        for line in text
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
        {
            if let Some(g) = line.strip_prefix('[') {
                groups.push(g.to_owned());
                continue;
            }
            let (key, v) = line.split_once('=').unwrap_or((line, ""));
            match key {
                "Exec" => execs.push(unescape_value(v)),
                "Name" => names.push(unescape_value(v)),
                "Type" | "MimeType" | "X-KDE-Protocols" | "Actions" | "X-KDE-Submenu"
                | "X-KDE-Priority" => {}
                k => panic!("unexpected key {k:?} in {line:?}"),
            }
        }
        let want: Vec<String> = std::iter::once("Desktop Entry]".to_owned())
            .chain((0..rows.len()).map(|n| format!("Desktop Action found{n:02}]")))
            .collect();
        assert_eq!(groups, want);
        assert_eq!(execs.len(), rows.len());
        // Each ID is in exactly one Exec, whole, in one argument. The rows are sorted, so match by ID.
        let mut ids: Vec<String> = execs
            .iter()
            .map(|e| {
                let args = split_exec(e);
                assert_eq!(args.len(), 5, "{e:?}");
                assert_eq!(
                    [&args[..3], &args[4..]].concat(),
                    ["sjurygg", "cast", "--device", "%F"]
                );
                args[3].clone()
            })
            .collect();
        let mut want: Vec<String> = rows
            .iter()
            .map(|r| r.id.chars().filter(|c| !c.is_control()).collect())
            .collect();
        ids.sort();
        want.sort();
        assert_eq!(ids, want);
        for name in &names {
            assert!(
                !name.contains('\n') && name.contains(" — Google Cast"),
                "{name:?}"
            );
        }
    }

    #[test]
    fn fmi_020_labels_and_empty_list() {
        let text = render(&[
            row("cast:1", "Living Room TV", "cast", true),
            row("fcast:2", "Office monitor", "fcast", false),
            row("manual:3", "172.20.0.9", "unknown", false),
        ])
        .unwrap_or_default();
        assert!(
            text.contains("Actions=Added00;_SEPARATOR_;found00;found01;\n"),
            "{text}"
        );
        assert!(
            text.contains("Name=Living Room TV — Google Cast · playing\n"),
            "{text}"
        );
        assert!(text.contains("Name=Office monitor — FCast\n"), "{text}");
        assert!(text.contains("Name=172.20.0.9\n"), "{text}");
        assert!(
            text.contains("Exec=sjurygg cast --device \"cast:1\" %F\n"),
            "{text}"
        );
        assert_eq!(render(&[]), None);
    }

    /// Rows sorted by name (case-insensitive), then ID. At most 32 rows.
    #[test]
    fn fmi_020_sorted_and_capped() {
        let rows = [
            row("c:2", "b", "cast", false),
            row("c:3", "A", "cast", false),
            row("c:1", "b", "cast", false),
        ];
        let text = render(&rows).unwrap_or_default();
        let order: Vec<&str> = text
            .lines()
            .filter_map(|l| l.strip_prefix("Name="))
            .collect();
        assert_eq!(
            order,
            ["A — Google Cast", "b — Google Cast", "b — Google Cast"]
        );
        let first_b = text.find("c:1").unwrap_or(usize::MAX);
        assert!(first_b < text.find("c:2").unwrap_or(0), "{text}");
        let many: Vec<DeviceRow> = (0..40)
            .map(|n| row(&format!("c:{n}"), &format!("d{n:02}"), "cast", false))
            .collect();
        let text = render(&many).unwrap_or_default();
        assert_eq!(text.matches("[Desktop Action ").count(), 32);
        assert!(text.contains("X-KDE-Protocols=file\n"));
    }

    /// B3: an announced device with the name of an added device does not look like it. The added one is first and
    /// shows its address, and its `Exec` has its ID.
    #[test]
    fn fmi_003_added_device_is_first_and_shows_its_address() {
        let mut added = row("manual:172.20.0.7:46899", "Living Room TV", "fcast", true);
        added.addresses = vec!["172.20.0.7".into()];
        let mut found = row("fcast:Living Room TV", "Living Room TV", "fcast", false);
        found.addresses = vec!["172.20.0.66".into()];
        let text = render(&[found, added]).unwrap_or_default();
        let rows: Vec<&str> = text
            .lines()
            .filter(|l| l.starts_with("Name=") || l.starts_with("Exec="))
            .collect();
        assert_eq!(
            rows,
            [
                "Name=Living Room TV — FCast · 172.20.0.7 · playing",
                "Exec=sjurygg cast --device \"manual:172.20.0.7:46899\" %F",
                "Name=Living Room TV — FCast",
                "Exec=sjurygg cast --device \"fcast:Living Room TV\" %F",
            ]
        );
    }

    /// REQ-FMI-003: a separator only between the two groups. It has no action group and does not count as a device. KIO 5
    /// sorts all keys as text, KIO 6 the keys of each group: the file has this order already.
    #[test]
    fn fmi_003_separator_between_added_and_found_devices() {
        let rows = |added: usize, found: usize| -> Vec<DeviceRow> {
            let row = |id: &str, n: usize| row(&format!("{id}:{n}"), "TV", "cast", false);
            (0..found)
                .map(|n| row("cast", n))
                .chain((0..added).map(|n| row("manual", n)))
                .collect()
        };
        for (added, found, separator) in [
            (1, 2, Some(1)),
            (12, 12, Some(12)),
            (3, 40, Some(3)),
            (2, 0, None),
            (0, 2, None),
            (32, 1, None),
        ] {
            let text = render(&rows(added, found)).unwrap_or_default();
            let line = text.lines().find_map(|l| l.strip_prefix("Actions="));
            let keys: Vec<&str> = line.unwrap_or("").split_terminator(';').collect();
            assert_eq!(
                keys.iter().position(|k| *k == "_SEPARATOR_"),
                separator,
                "{keys:?}"
            );
            assert!(keys.is_sorted(), "{keys:?}");
            let actions: Vec<&str> = text
                .lines()
                .filter_map(|l| l.strip_prefix("[Desktop Action ")?.strip_suffix(']'))
                .collect();
            let named: Vec<&str> = keys.into_iter().filter(|k| *k != "_SEPARATOR_").collect();
            assert_eq!(actions, named);
            assert_eq!(actions.len(), (added + found).min(MAX_DEVICES));
        }
    }

    /// B3: announced devices whose names sort first do not push a device that the user added out of the menu.
    #[test]
    fn fmi_020_cut_keeps_manual_devices() {
        let mut rows: Vec<DeviceRow> = (0..40)
            .map(|n| row(&format!("cast:{n}"), &format!("!{n:02}"), "cast", false))
            .collect();
        rows.push(row("manual:172.20.0.9", "Office", "fcast", false));
        rows.push(row("manual:172.20.0.8", "! Attic", "unknown", false));
        let text = render(&rows).unwrap_or_default();
        let names: Vec<&str> = text
            .lines()
            .filter_map(|l| l.strip_prefix("Name="))
            .collect();
        let mut want = vec!["! Attic".to_owned(), "Office — FCast".to_owned()];
        want.extend((0..30).map(|n| format!("!{n:02} — Google Cast")));
        assert_eq!(names, want);
    }

    /// A symbolic link at the temporary path is not followed; its target stays as it was.
    #[test]
    fn fmi_020_tmp_symlink_is_not_followed() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let menus = dir.path().join("menus");
        std::fs::create_dir(&menus)?;
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "keep")?;
        std::os::unix::fs::symlink(&victim, menus.join(format!(".{FILE}.tmp")))?;
        write(&menus, &[row("cast:1", "TV", "cast", false)])?;
        assert_eq!(std::fs::read_to_string(&victim)?, "keep");
        assert!(
            std::fs::symlink_metadata(menus.join(FILE))?
                .file_type()
                .is_file()
        );
        assert_eq!(
            std::fs::read_dir(&menus)?.count(),
            1,
            "no temporary file left"
        );
        Ok(())
    }

    /// REQ-FMI-020: mode 0700, a rename over the old file, and no file with no device.
    #[test]
    fn fmi_020_write_mode_rename_delete() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let menus = dir.path().join("kio/servicemenus");
        write(&menus, &[row("cast:1", "TV", "cast", false)])?;
        let path = menus.join(FILE);
        let meta = std::fs::metadata(&path)?;
        assert_eq!(meta.permissions().mode() & 0o7777, 0o700);
        let inode = std::os::unix::fs::MetadataExt::ino(&meta);
        write(&menus, &[row("cast:2", "TV 2", "cast", false)])?;
        let meta = std::fs::metadata(&path)?;
        assert_ne!(
            std::os::unix::fs::MetadataExt::ino(&meta),
            inode,
            "a rename"
        );
        assert!(std::fs::read_to_string(&path)?.contains("cast:2"));
        assert_eq!(
            std::fs::read_dir(&menus)?.count(),
            1,
            "no temporary file left"
        );
        write(&menus, &[])?;
        assert!(!path.exists());
        write(&menus, &[])?;
        Ok(())
    }
}

/// The task on a private bus: the file follows `AddDevice` and `RemoveDevice`.
#[cfg(all(test, feature = "it"))]
mod it {
    use std::time::Duration;

    use super::*;
    use crate::dbus_api::{Shared, it::private_bus, serve};

    #[tokio::test(flavor = "multi_thread")]
    async fn it_fmi_020_menu_follows_the_devices() -> Result<(), Box<dyn std::error::Error>> {
        let bus = private_bus()?;
        let dir = tempfile::tempdir()?;
        let shared = Shared::new(crate::settings::Store::load(
            dir.path().join("settings.toml"),
        ));
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let conn = serve(
            zbus::connection::Builder::address(bus.address.as_str()),
            shared,
            tx,
        )
        .await?;
        let menus = dir.path().join("kio/servicemenus");
        tokio::spawn(run(conn, menus.clone()));
        let client = zbus::connection::Builder::address(bus.address.as_str())
            .build()
            .await?;
        let p = Daemon1Proxy::new(&client).await?;
        let path = menus.join(FILE);
        let until = |want: bool| {
            let path = path.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while path.exists() != want {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                })
                .await
            }
        };
        let id = p.add_device("172.20.140.7:8009").await?;
        until(true).await?;
        assert!(std::fs::read_to_string(&path)?.contains(&format!("--device \"{id}\" %F")));
        p.remove_device(&id).await?;
        until(false).await?;
        Ok(())
    }
}
