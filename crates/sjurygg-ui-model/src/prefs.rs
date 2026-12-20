//! The values of the preferences window (REQ-SET-001, mockup 8 part B). No toolkit here: the GTK and the Qt window
//! use it, and the unit tests need no display. The daemon checks each value again (`SetSetting`, `SetDeviceLimit`);
//! the ranges here only keep the widgets in them.

use std::collections::HashMap;

use sjurygg_dbus::keys;
use sjurygg_dbus::zbus::OwnedVariant;

/// The values of "TV already playing", in the order of the drop-down.
pub const ALREADY_PLAYING: [&str; 3] = ["ask", "append", "replace"];
/// The values of "Transition between images" (REQ-SET-004), in the order of the drop-down.
pub const IMAGE_TRANSITIONS: [&str; 5] = ["none", "fade", "fade_black", "slide", "wipe"];
/// The image time of a new "After N s" choice (REQ-SET-003).
pub const IMAGE_SECONDS_DEFAULT: u32 = 8;
/// The heights of the resolution drop-down. 0 is "No limit".
const HEIGHTS: [u32; 6] = [0, 2160, 1440, 1080, 720, 480];
/// 0.1 Mbit/s in bit/s.
const STEP: u64 = 100_000;

/// The settings of `GetSettings`. A missing key or a value of the wrong type gives the default of the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Values {
    pub open_window: bool,
    /// An index into [`ALREADY_PLAYING`].
    pub already_playing: u32,
    /// 0 means "Manually".
    pub image_seconds: u32,
    /// An index into [`IMAGE_TRANSITIONS`].
    pub image_transition: u32,
    pub cpu_only: bool,
    pub burn_in: bool,
    pub port: u16,
}

impl Default for Values {
    fn default() -> Self {
        Self {
            open_window: false,
            already_playing: 0,
            image_seconds: IMAGE_SECONDS_DEFAULT,
            image_transition: 1,
            cpu_only: false,
            burn_in: false,
            port: 47800,
        }
    }
}

impl Values {
    pub fn from_settings(s: &HashMap<String, OwnedVariant>) -> Self {
        let d = Self::default();
        let get = |k: &str| s.get(k);
        let string = |k: &str| {
            get(k)
                .and_then(|v| <&str>::try_from(v).ok())
                .map(str::to_owned)
        };
        Self {
            open_window: get(keys::OPEN_WINDOW)
                .and_then(|v| bool::try_from(v).ok())
                .unwrap_or(d.open_window),
            already_playing: string(keys::ALREADY_PLAYING)
                .and_then(|m| ALREADY_PLAYING.iter().position(|x| *x == m))
                .and_then(|i| u32::try_from(i).ok())
                .unwrap_or(d.already_playing),
            image_seconds: get(keys::IMAGE_ADVANCE)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|n| *n <= keys::IMAGE_SECONDS_MAX)
                .unwrap_or(d.image_seconds),
            image_transition: string(keys::IMAGE_TRANSITION)
                .and_then(|t| IMAGE_TRANSITIONS.iter().position(|x| *x == t))
                .and_then(|i| u32::try_from(i).ok())
                .unwrap_or(d.image_transition),
            cpu_only: string(keys::GPU).map_or(d.cpu_only, |g| g == "cpu_only"),
            burn_in: get(keys::BURN_IN)
                .and_then(|v| bool::try_from(v).ok())
                .unwrap_or(d.burn_in),
            port: get(keys::PORT)
                .and_then(|v| u16::try_from(v).ok())
                .filter(|p| *p >= keys::PORT_MIN)
                .unwrap_or(d.port),
        }
    }
}

/// The `already_playing` value of drop-down position `i`.
pub fn already_playing(i: u32) -> &'static str {
    usize::try_from(i)
        .ok()
        .and_then(|i| ALREADY_PLAYING.get(i))
        .copied()
        .unwrap_or(ALREADY_PLAYING[0])
}

/// The `image_transition` value of drop-down position `i`.
pub fn image_transition(i: u32) -> &'static str {
    usize::try_from(i)
        .ok()
        .and_then(|i| IMAGE_TRANSITIONS.get(i))
        .copied()
        .unwrap_or("fade")
}

/// The `image_advance` value: "Manually" (`manual`) is 0, else the seconds of the spin button in range.
pub fn image_advance(manual: bool, seconds: f64) -> u32 {
    if manual {
        0
    } else {
        // `as` saturates, and NaN gives 0: then the clamp gives 1.
        (seconds.round() as u32).clamp(1, keys::IMAGE_SECONDS_MAX)
    }
}

/// The heights of the resolution drop-down of a device with the limit `current`. A height from the file that is not
/// in the list comes after the others, so that the drop-down can show it.
pub fn heights(current: u32) -> Vec<u32> {
    let mut h = HEIGHTS.to_vec();
    if !h.contains(&current) && (keys::LIMIT_HEIGHT_MIN..=keys::LIMIT_HEIGHT_MAX).contains(&current)
    {
        h.push(current);
    }
    h
}

/// The bit rate of the spin button (Mbit/s with one decimal, 0 = no limit) in bit/s for `SetDeviceLimit`. The
/// step is 0.1 Mbit/s, the lowest limit of the daemon.
pub fn bitrate(mbit: f64) -> u64 {
    // `as` saturates, and NaN gives 0.
    ((mbit * 10.0).round() as u64 * STEP).min(keys::LIMIT_BITRATE_MAX)
}

/// The spin button value of a bit rate, rounded to 0.1 Mbit/s. A limit above 0 shows as at least 0.1.
pub fn mbit(bitrate: u64) -> f64 {
    match bitrate {
        0 => 0.0,
        b => (b.div_ceil(STEP).max(1)) as f64 / 10.0,
    }
}

/// A number with at most one decimal: "8" or "0.5". The spin button shows the bit rate so in every language.
pub fn decimal_text(v: f64) -> String {
    let v = (v * 10.0).round() / 10.0;
    if v.fract() == 0.0 {
        format!("{v:.0}")
    } else {
        format!("{v:.1}")
    }
}

/// The pseudo key of `SetDeviceLimit` for [`refused_text`].
pub const LIMIT: &str = "limit";

/// The text of a value that the daemon refused (`InvalidArgument`). The detail of the daemon is English, so the
/// window says the range itself, in the language of the user (REQ-L10N-001). `tr` translates.
pub fn refused_text(key: &str, tr: impl Fn(&str) -> String) -> String {
    match key {
        keys::PORT => tr("The port must be between {min} and {max}.")
            .replace("{min}", &keys::PORT_MIN.to_string())
            .replace("{max}", &u16::MAX.to_string()),
        keys::IMAGE_ADVANCE => tr("The time per image must be between {min} and {max} seconds.")
            .replace("{min}", "1")
            .replace("{max}", &keys::IMAGE_SECONDS_MAX.to_string()),
        LIMIT => {
            tr("A limit must be between {low}p and {high}p, and between {min} and {max} Mbit/s.")
                .replace("{low}", &keys::LIMIT_HEIGHT_MIN.to_string())
                .replace("{high}", &keys::LIMIT_HEIGHT_MAX.to_string())
                .replace("{min}", &decimal_text(mbit(keys::LIMIT_BITRATE_MIN)))
                .replace("{max}", &decimal_text(mbit(keys::LIMIT_BITRATE_MAX)))
        }
        _ => tr("sjurygg did not accept this value."),
    }
}

/// The subtitle of a device row: "max 1080p", "max 8 Mbit/s", both, or the text of `none`. `tr` translates.
pub fn limit_text((height, bitrate): (u32, u64), tr: impl Fn(&str) -> String) -> String {
    let mut parts = Vec::new();
    if height != 0 {
        parts.push(tr("max {height}p").replace("{height}", &height.to_string()));
    }
    if bitrate != 0 {
        parts.push(tr("max {rate} Mbit/s").replace("{rate}", &decimal_text(mbit(bitrate))));
    }
    if parts.is_empty() {
        tr("No limit")
    } else {
        parts.join(" · ")
    }
}

/// A manual device (REQ-DSC-010): only these have a Remove button. The daemon gives them the prefix `manual:`.
pub fn is_manual(id: &str) -> bool {
    id.starts_with("manual:")
}

#[cfg(test)]
mod tests {
    use super::*;
    use sjurygg_dbus::zbus::Variant;

    fn map(pairs: &[(&str, Variant<'_>)]) -> HashMap<String, OwnedVariant> {
        pairs
            .iter()
            .filter_map(|(k, v)| Some(((*k).to_owned(), v.try_to_owned().ok()?)))
            .collect()
    }

    #[test]
    fn ut_set_001_values_from_get_settings() {
        assert_eq!(Values::from_settings(&HashMap::new()), Values::default());
        let v = Values::from_settings(&map(&[
            (keys::OPEN_WINDOW, Variant::from(true)),
            (keys::ALREADY_PLAYING, Variant::from("replace")),
            (keys::IMAGE_ADVANCE, Variant::from(0u32)),
            (keys::IMAGE_TRANSITION, Variant::from("slide")),
            (keys::GPU, Variant::from("cpu_only")),
            (keys::BURN_IN, Variant::from(true)),
            (keys::PORT, Variant::from(48000u16)),
        ]));
        assert_eq!(
            v,
            Values {
                open_window: true,
                already_playing: 2,
                image_seconds: 0,
                image_transition: 3,
                cpu_only: true,
                burn_in: true,
                port: 48000,
            }
        );
        // Wrong types and values out of range give the defaults.
        let v = Values::from_settings(&map(&[
            (keys::OPEN_WINDOW, Variant::from("yes")),
            (keys::ALREADY_PLAYING, Variant::from("maybe")),
            (keys::IMAGE_ADVANCE, Variant::from(99_999u32)),
            (keys::IMAGE_TRANSITION, Variant::from("dissolve")),
            (keys::PORT, Variant::from(80u16)),
            (keys::BURN_IN, Variant::from(1u32)),
        ]));
        assert_eq!(v, Values::default());
    }

    #[test]
    fn ut_set_001_widget_values_to_set_setting() {
        assert_eq!(already_playing(0), "ask");
        assert_eq!(already_playing(1), "append");
        assert_eq!(already_playing(2), "replace");
        assert_eq!(already_playing(7), "ask");
        assert_eq!(image_advance(true, 8.0), 0);
        assert_eq!(image_advance(false, 12.4), 12);
        assert_eq!(image_advance(false, 0.0), 1);
        assert_eq!(image_advance(false, 1e9), keys::IMAGE_SECONDS_MAX);
        assert_eq!(image_advance(false, f64::NAN), 1);
    }

    /// REQ-SET-004: the daemon takes each name of the drop-down, and the window starts with the default of the daemon.
    #[test]
    fn ut_set_004_transition_choices() {
        use sjurygg_dbus::{ImageTransition, image_transition_name, parse_image_transition};
        let parsed = IMAGE_TRANSITIONS.map(parse_image_transition);
        assert_eq!(
            parsed,
            [
                Some(ImageTransition::None),
                Some(ImageTransition::Fade),
                Some(ImageTransition::FadeBlack),
                Some(ImageTransition::Slide),
                Some(ImageTransition::Wipe),
            ]
        );
        let default = image_transition_name(ImageTransition::default());
        assert_eq!(
            image_transition(Values::default().image_transition),
            default
        );
        assert_eq!(image_transition(0), "none");
        assert_eq!(image_transition(4), "wipe");
        assert_eq!(image_transition(7), default);
    }

    /// REQ-L10N-001: a refused value gets a text of the window with the range, not the English detail of the daemon.
    #[test]
    fn ut_set_001_refused_text_has_the_range() {
        let tr = |s: &str| s.to_owned();
        assert_eq!(
            refused_text(keys::PORT, tr),
            "The port must be between 1024 and 65535."
        );
        assert_eq!(
            refused_text(keys::IMAGE_ADVANCE, tr),
            "The time per image must be between 1 and 3600 seconds."
        );
        assert_eq!(
            refused_text(LIMIT, tr),
            "A limit must be between 144p and 4320p, and between 0.1 and 1000 Mbit/s."
        );
        assert_eq!(
            refused_text(keys::GPU, tr),
            "sjurygg did not accept this value."
        );
    }

    #[test]
    fn ut_set_001_device_limits() {
        assert_eq!(heights(1080), vec![0, 2160, 1440, 1080, 720, 480]);
        assert_eq!(heights(900), vec![0, 2160, 1440, 1080, 720, 480, 900]);
        assert_eq!(heights(5000).len(), 6, "out of range: not shown");
        assert_eq!(bitrate(0.0), 0);
        assert_eq!(bitrate(8.0), 8_000_000);
        assert_eq!(bitrate(0.5), 500_000);
        assert_eq!(bitrate(0.1), keys::LIMIT_BITRATE_MIN);
        assert_eq!(bitrate(1e12), keys::LIMIT_BITRATE_MAX);
        assert_eq!(bitrate(f64::NAN), 0);
        assert_eq!(mbit(8_000_000), 8.0);
        assert_eq!(mbit(500_000), 0.5);
        assert_eq!(mbit(100_000), 0.1);
        assert_eq!(mbit(150_000), 0.2);
        let tr = |s: &str| s.to_owned();
        assert_eq!(limit_text((0, 0), tr), "No limit");
        assert_eq!(limit_text((1080, 0), tr), "max 1080p");
        assert_eq!(limit_text((720, 8_000_000), tr), "max 720p · max 8 Mbit/s");
        assert_eq!(limit_text((0, 500_000), tr), "max 0.5 Mbit/s");
        assert_eq!(decimal_text(0.0), "0");
        assert_eq!(decimal_text(8.04), "8");
        assert_eq!(decimal_text(0.45), "0.5");
        assert!(is_manual("manual:172.20.140.7"));
        assert!(!is_manual("cast:abc"));
    }
}
