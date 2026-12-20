//! The model of `settings.toml` (REQ-SET-020). The daemon reads and writes the file; this crate only parses.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// What a cast to a device that plays a sjurygg queue does (REQ-SET-002, REQ-CST-021).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlreadyPlaying {
    #[default]
    Ask,
    Append,
    Replace,
}

/// When an image in the queue gives way to the next item (REQ-SET-003, REQ-CST-022).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageAdvance {
    Manual,
    AfterSeconds(u32),
}

impl Default for ImageAdvance {
    fn default() -> Self {
        Self::AfterSeconds(8)
    }
}

impl ImageAdvance {
    /// Seconds until the next item, or `None` when only the user advances.
    pub fn timer_seconds(self) -> Option<u32> {
        match self {
            Self::Manual => None,
            Self::AfterSeconds(n) => Some(n),
        }
    }
}

/// The transition between two images of a slideshow (REQ-SET-004, REQ-CST-023).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageTransition {
    None,
    #[default]
    Fade,
    FadeBlack,
    Slide,
    Wipe,
}

/// Encoder choice (REQ-MED-012). `Auto` tries VAAPI and NVENC, then falls back to the CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gpu {
    #[default]
    Auto,
    CpuOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    Cast,
    Fcast,
}

/// A device added by address or FCast link (REQ-DSC-010, REQ-DSC-011).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualDevice {
    /// IP address or host name.
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<Protocol>,
    /// Pinned FCast certificate fingerprint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fcast_fingerprint: Option<String>,
    /// The receiver's name from an FCast link. Untrusted text: the daemon sanitises it before a client sees it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Quality limit of one device (REQ-MED-013). `None` means no limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DeviceLimit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_height: Option<u32>,
    /// Bits per second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bitrate: Option<u64>,
}

/// All settings. Missing keys take their defaults; unknown keys are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub already_playing: AlreadyPlaying,
    pub image_advance: ImageAdvance,
    pub image_transition: ImageTransition,
    /// HTTP server port (REQ-NET-005).
    pub port: u16,
    /// "Open player window when casting" (REQ-UI-002).
    pub open_window: bool,
    pub gpu: Gpu,
    /// "Burn in picture subtitles" (REQ-MED-022).
    pub burn_in: bool,
    pub devices: Vec<ManualDevice>,
    /// Limits by device ID. The daemon chooses the ID.
    pub limits: BTreeMap<String, DeviceLimit>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            already_playing: AlreadyPlaying::default(),
            image_advance: ImageAdvance::default(),
            image_transition: ImageTransition::default(),
            port: 47800,
            open_window: false,
            gpu: Gpu::default(),
            burn_in: false,
            devices: Vec::new(),
            limits: BTreeMap::new(),
        }
    }
}

impl Settings {
    pub fn from_toml(text: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(text)
    }

    pub fn to_toml(&self) -> Result<String, toml::ser::Error> {
        toml::to_string(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ut_set_002_already_playing_default_ask() {
        assert_eq!(Settings::default().already_playing, AlreadyPlaying::Ask);
        let s = Settings::from_toml("already_playing = \"replace\"");
        assert_eq!(
            s.map(|s| s.already_playing).ok(),
            Some(AlreadyPlaying::Replace)
        );
    }

    #[test]
    fn ut_set_003_image_advance_default_8_seconds() {
        assert_eq!(Settings::default().image_advance.timer_seconds(), Some(8));
        assert_eq!(ImageAdvance::Manual.timer_seconds(), None);
        let s = Settings::from_toml("image_advance = \"manual\"");
        assert_eq!(s.map(|s| s.image_advance).ok(), Some(ImageAdvance::Manual));
        let s = Settings::from_toml("image_advance = { after_seconds = 3 }");
        assert_eq!(
            s.map(|s| s.image_advance).ok(),
            Some(ImageAdvance::AfterSeconds(3))
        );
    }

    /// A file without the key gives Fade. An unknown name is an error, as for the other settings with names.
    #[test]
    fn ut_set_004_image_transition_default_fade() -> Result<(), toml::de::Error> {
        let s = Settings::from_toml("image_advance = \"manual\"")?;
        assert_eq!(s.image_transition, ImageTransition::Fade);
        for (name, want) in [
            ("none", ImageTransition::None),
            ("fade", ImageTransition::Fade),
            ("fade_black", ImageTransition::FadeBlack),
            ("slide", ImageTransition::Slide),
            ("wipe", ImageTransition::Wipe),
        ] {
            let s = Settings::from_toml(&format!("image_transition = \"{name}\""))?;
            assert_eq!(s.image_transition, want);
        }
        assert!(Settings::from_toml("image_transition = \"dissolve\"").is_err());
        Ok(())
    }

    #[test]
    fn ut_net_005_default_port() {
        assert_eq!(Settings::default().port, 47800);
    }

    #[test]
    fn ut_set_020_defaults_from_empty_file() {
        let s = Settings::from_toml("").ok();
        assert_eq!(s, Some(Settings::default()));
        let d = Settings::default();
        assert!(!d.open_window);
        assert!(!d.burn_in);
        assert_eq!(d.gpu, Gpu::Auto);
    }

    #[test]
    fn ut_set_020_toml_round_trip() -> Result<(), Box<dyn std::error::Error>> {
        let mut s = Settings {
            already_playing: AlreadyPlaying::Append,
            image_advance: ImageAdvance::AfterSeconds(12),
            image_transition: ImageTransition::Wipe,
            port: 48000,
            open_window: true,
            gpu: Gpu::CpuOnly,
            burn_in: true,
            ..Settings::default()
        };
        s.devices.push(ManualDevice {
            address: "172.20.140.7".into(),
            port: Some(46899),
            protocol: Some(Protocol::Fcast),
            fcast_fingerprint: Some("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAE=".into()),
            name: Some("Desk".into()),
        });
        s.devices.push(ManualDevice {
            address: "tv.lan".into(),
            port: None,
            protocol: None,
            fcast_fingerprint: None,
            name: None,
        });
        s.limits.insert(
            "Living Room TV".into(),
            DeviceLimit {
                max_height: Some(1080),
                max_bitrate: Some(20_000_000),
            },
        );
        let text = s.to_toml()?;
        assert_eq!(Settings::from_toml(&text)?, s);
        Ok(())
    }

    #[test]
    fn ut_set_020_unknown_keys_tolerated() {
        let s = Settings::from_toml(
            "port = 47801\nfuture_key = 1\n[limits.tv]\nmax_height = 720\nfuture = true\n[[devices]]\naddress = \"x\"\nnew = 2\n",
        );
        let s = s.ok();
        assert_eq!(s.as_ref().map(|s| s.port), Some(47801));
        assert_eq!(
            s.as_ref()
                .and_then(|s| s.limits.get("tv"))
                .and_then(|l| l.max_height),
            Some(720)
        );
        assert_eq!(s.map(|s| s.devices.len()), Some(1));
    }

    /// A settings file from before the `name` key still loads, and `name` reads back.
    #[test]
    fn ut_set_020_manual_device_name_is_optional() -> Result<(), toml::de::Error> {
        let old = Settings::from_toml("[[devices]]\naddress = \"172.20.0.7\"\nport = 46899\n")?;
        assert_eq!(old.devices[0].name, None);
        let new = Settings::from_toml("[[devices]]\naddress = \"172.20.0.7\"\nname = \"Desk\"\n")?;
        assert_eq!(new.devices[0].name.as_deref(), Some("Desk"));
        Ok(())
    }
}
