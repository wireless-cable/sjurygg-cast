//! The rows of the device picker (REQ-UI-040). No GTK here, so the unit tests need no display.

use sjurygg_dbus::{DeviceRow, menu_groups};

/// One device row: the title is the device name, the subtitle [`DeviceRow::label_detail`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: String,
    pub title: String,
    pub subtitle: String,
}

/// The rows of `ListDevices` in the two groups of [`menu_groups`]: added, found. `tr` translates.
pub fn rows(devices: &[DeviceRow], tr: impl Fn(&str) -> String) -> [Vec<Row>; 2] {
    let row = |d: &DeviceRow| Row {
        id: d.id.clone(),
        title: d.name.clone(),
        subtitle: d.label_detail(&tr),
    };
    menu_groups(devices).map(|g| g.into_iter().map(row).collect())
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
        let [added, found] = rows(&devices, |s| format!("<{s}>"));
        assert_eq!((added.len(), found.len()), (1, 4));
        let got = [added, found].concat();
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

    /// An announced device with the name of an added device: the added one is in the first group, so it gets the first
    /// focus, and shows its address.
    #[test]
    fn ui_040_added_device_is_first_and_shows_its_address() {
        let mut added = device("manual:172.20.0.7:46899", "Living Room TV", "fcast", true);
        added.addresses = vec!["172.20.0.7".into()];
        let mut found = device("fcast:Living Room TV", "Living Room TV", "fcast", false);
        found.addresses = vec!["172.20.0.66".into()];
        let got = rows(&[found, added], str::to_owned);
        let got = got.each_ref().map(|g| {
            g.iter()
                .map(|r| (r.id.as_str(), r.subtitle.as_str()))
                .collect::<Vec<_>>()
        });
        assert_eq!(
            got,
            [
                [("manual:172.20.0.7:46899", "FCast · 172.20.0.7 · playing")],
                [("fcast:Living Room TV", "FCast")],
            ]
        );
    }

    #[test]
    fn ui_040_no_devices_no_rows() {
        assert_eq!(rows(&[], str::to_owned), [vec![], vec![]]);
    }
}
