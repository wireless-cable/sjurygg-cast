//! The rows of the device picker (REQ-UI-040). No GTK here, so the unit tests need no display.

use sjurygg_dbus::DeviceRow;

/// One device row: the title is the device name, the subtitle the protocol and the play state (mockup 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: String,
    pub title: String,
    pub subtitle: String,
}

/// The rows of `ListDevices`, in the order of the file-manager menus. `tr` translates.
pub fn rows(devices: &[DeviceRow], tr: impl Fn(&str) -> String) -> Vec<Row> {
    let mut devices: Vec<&DeviceRow> = devices.iter().collect();
    devices.sort_by_cached_key(|d| d.sort_key());
    devices
        .into_iter()
        .map(|d| {
            let playing = d.playing.then(|| tr("playing"));
            let subtitle = d
                .protocol_label()
                .map(str::to_owned)
                .into_iter()
                .chain(playing)
                .collect::<Vec<_>>()
                .join(" · ");
            Row {
                id: d.id.clone(),
                title: d.name.clone(),
                subtitle,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: &str, name: &str, protocol: &str, playing: bool) -> DeviceRow {
        DeviceRow {
            id: id.into(),
            name: name.into(),
            protocol: protocol.into(),
            addresses: vec![],
            playing,
        }
    }

    /// REQ-UI-040: the rows are sorted like the Nautilus menu and labelled as in mockup 1.
    #[test]
    fn ui_040_rows_are_sorted_and_labelled() {
        let devices = [
            device("fcast:office", "Office monitor", "fcast", false),
            device("cast:b", "kitchen speaker", "cast", false),
            device("manual:172.20.0.5", "172.20.0.5", "unknown", true),
            device("cast:a", "Living Room TV", "cast", true),
            device("cast:0", "kitchen speaker", "cast", false),
        ];
        let got = rows(&devices, |s| format!("<{s}>"));
        let want = [
            ("manual:172.20.0.5", "172.20.0.5", "<playing>"),
            ("cast:0", "kitchen speaker", "Google Cast"),
            ("cast:b", "kitchen speaker", "Google Cast"),
            ("cast:a", "Living Room TV", "Google Cast · <playing>"),
            ("fcast:office", "Office monitor", "FCast"),
        ];
        let got: Vec<_> = got
            .iter()
            .map(|r| (r.id.as_str(), r.title.as_str(), r.subtitle.as_str()))
            .collect();
        assert_eq!(got, want);
    }

    #[test]
    fn ui_040_no_devices_no_rows() {
        assert!(rows(&[], str::to_owned).is_empty());
    }
}
