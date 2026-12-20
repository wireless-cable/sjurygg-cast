//! Reads and writes settings.toml (REQ-SET-020). Range-checks the values of `SetSetting`.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use sjurygg_core::settings::{DeviceLimit, Gpu, ImageAdvance, Settings};
use sjurygg_dbus::zbus::{OwnedVariant, Variant};
use sjurygg_dbus::{
    Error, cast_mode_name, image_transition_name, keys, parse_cast_mode, parse_image_transition,
};

/// `$XDG_CONFIG_HOME/sjurygg/settings.toml`, or `$HOME/.config/sjurygg/settings.toml`.
/// The text when [`default_path`] has no folder.
#[cfg(unix)]
pub const NO_HOME: &str = "neither XDG_CONFIG_HOME nor HOME is set";
#[cfg(windows)]
pub const NO_HOME: &str = "APPDATA is not set";

pub fn default_path() -> Option<PathBuf> {
    // Windows: %APPDATA%\sjurygg\settings.toml.
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())?;
    #[cfg(unix)]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("sjurygg").join("settings.toml"))
}

pub struct Store {
    path: PathBuf,
    settings: Settings,
    /// Set when the file did not parse at start. Then the store does not write over the file.
    broken: Option<String>,
}

impl Store {
    /// A missing file gives the defaults. A file that does not parse also gives the defaults, and the store refuses
    /// to write, so that the user's file is not lost.
    pub fn load(path: PathBuf) -> Self {
        let (settings, broken) = match std::fs::read_to_string(&path) {
            Ok(text) => match Settings::from_toml(&text) {
                Ok(s) => (s, None),
                Err(e) => (Settings::default(), Some(e.to_string())),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => (Settings::default(), None),
            Err(e) => (Settings::default(), Some(e.to_string())),
        };
        if let Some(e) = &broken {
            tracing::warn!("settings file not used, defaults apply: {e}");
        }
        let mut settings = settings;
        // The file is the user's: a limit out of the range of `SetDeviceLimit` does not reach the planner.
        settings.limits.retain(|id, l| {
            let ok = limit_ok(l.max_height.unwrap_or(0), l.max_bitrate.unwrap_or(0));
            if !ok {
                tracing::warn!("settings file: the limit of {id} is out of range and is not used");
            }
            ok
        });
        Self {
            path,
            settings,
            broken,
        }
    }

    pub fn get(&self) -> &Settings {
        &self.settings
    }

    /// Changes a copy, writes it, and keeps it only when the write succeeded.
    pub fn update(
        &mut self,
        change: impl FnOnce(&mut Settings) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if let Some(e) = &self.broken {
            return Err(Error::SettingsFile(e.clone()));
        }
        let mut next = self.settings.clone();
        change(&mut next)?;
        let text = next
            .to_toml()
            .map_err(|e| Error::SettingsFile(e.to_string()))?;
        write_atomic(&self.path, &text).map_err(|e| Error::SettingsFile(e.to_string()))?;
        self.settings = next;
        Ok(())
    }

    /// The `a{sv}` of `GetSettings`.
    pub fn to_dbus(&self) -> HashMap<String, OwnedVariant> {
        let s = &self.settings;
        let image = s.image_advance.timer_seconds().unwrap_or(0);
        let gpu = match s.gpu {
            Gpu::Auto => "auto",
            Gpu::CpuOnly => "cpu_only",
        };
        [
            (
                keys::ALREADY_PLAYING,
                Variant::from(cast_mode_name(s.already_playing)),
            ),
            (keys::IMAGE_ADVANCE, Variant::from(image)),
            (
                keys::IMAGE_TRANSITION,
                Variant::from(image_transition_name(s.image_transition)),
            ),
            (keys::PORT, Variant::from(s.port)),
            (keys::OPEN_WINDOW, Variant::from(s.open_window)),
            (keys::GPU, Variant::from(gpu)),
            (keys::BURN_IN, Variant::from(s.burn_in)),
        ]
        .into_iter()
        .filter_map(|(k, v)| Some((k.to_string(), v.try_into_owned().ok()?)))
        .collect()
    }
}

/// Applies one `SetSetting` call. Core does not range-check, so this function does.
pub fn set_key(s: &mut Settings, key: &str, value: &Variant<'_>) -> Result<(), Error> {
    let bad = || Error::InvalidArgument(format!("{key}: value out of range or of the wrong type"));
    match key {
        keys::ALREADY_PLAYING => {
            s.already_playing = str_of(value).and_then(parse_cast_mode).ok_or_else(bad)?;
        }
        keys::IMAGE_ADVANCE => {
            s.image_advance = match u32::try_from(value).map_err(|_| bad())? {
                0 => ImageAdvance::Manual,
                n if n <= keys::IMAGE_SECONDS_MAX => ImageAdvance::AfterSeconds(n),
                _ => return Err(bad()),
            };
        }
        keys::IMAGE_TRANSITION => {
            s.image_transition = str_of(value)
                .and_then(parse_image_transition)
                .ok_or_else(bad)?;
        }
        keys::PORT => {
            let p = u16::try_from(value).map_err(|_| bad())?;
            if p < keys::PORT_MIN {
                return Err(bad());
            }
            s.port = p;
        }
        keys::OPEN_WINDOW => s.open_window = bool::try_from(value).map_err(|_| bad())?,
        keys::BURN_IN => s.burn_in = bool::try_from(value).map_err(|_| bad())?,
        keys::GPU => {
            s.gpu = match str_of(value) {
                Some("auto") => Gpu::Auto,
                Some("cpu_only") => Gpu::CpuOnly,
                _ => return Err(bad()),
            };
        }
        _ => return Err(Error::InvalidArgument(format!("unknown setting {key}"))),
    }
    Ok(())
}

/// Each part is 0 (no limit) or in the range of `SetDeviceLimit`.
fn limit_ok(max_height: u32, max_bitrate: u64) -> bool {
    (max_height == 0 || (keys::LIMIT_HEIGHT_MIN..=keys::LIMIT_HEIGHT_MAX).contains(&max_height))
        && (max_bitrate == 0
            || (keys::LIMIT_BITRATE_MIN..=keys::LIMIT_BITRATE_MAX).contains(&max_bitrate))
}

/// Applies one `SetDeviceLimit` call (REQ-MED-013). Core does not range-check, so this function does.
pub fn set_limit(
    s: &mut Settings,
    id: &str,
    max_height: u32,
    max_bitrate: u64,
) -> Result<(), Error> {
    if !limit_ok(max_height, max_bitrate) {
        return Err(Error::InvalidArgument(
            "max_height or max_bitrate: value out of range".into(),
        ));
    }
    if max_height == 0 && max_bitrate == 0 {
        s.limits.remove(id);
        return Ok(());
    }
    if !s.limits.contains_key(id) && s.limits.len() >= keys::MAX_LIMITS {
        return Err(Error::InvalidArgument(format!(
            "more than {} device limits",
            keys::MAX_LIMITS
        )));
    }
    s.limits.insert(
        id.to_string(),
        DeviceLimit {
            max_height: (max_height != 0).then_some(max_height),
            max_bitrate: (max_bitrate != 0).then_some(max_bitrate),
        },
    );
    Ok(())
}

fn str_of<'a>(v: &'a Variant<'_>) -> Option<&'a str> {
    match v {
        Variant::Str(s) => Some(s.as_str()),
        _ => None,
    }
}

/// Writes a file next to `path`, then renames it over `path`. A crash leaves the old file or the new one. Unix: the
/// folder has mode 0700 and the file 0600, because the file names the manual
/// devices.
fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut new_dir = std::fs::DirBuilder::new();
    let mut new_file = std::fs::OpenOptions::new();
    new_file.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        new_dir.mode(0o700);
        new_file.mode(0o600);
    }
    new_dir.recursive(true).create(dir)?;
    // A folder of an older version has the mode of the umask.
    #[cfg(unix)]
    std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let tmp = path.with_extension("toml.tmp");
    // A temporary file of a crash can have another mode: `create_new` makes a new one.
    let _ = std::fs::remove_file(&tmp);
    let mut f = new_file.open(&tmp)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sjurygg_core::settings::AlreadyPlaying;

    type R = Result<(), Box<dyn std::error::Error>>;

    /// The settings file is 0600 and its folder 0700, also with umask 022 and an old folder of
    /// mode 0755.
    #[cfg(unix)]
    #[test]
    fn settings_file_is_private() -> R {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir()?;
        let dir = home.path().join("sjurygg");
        std::fs::create_dir(&dir)?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))?;
        let path = dir.join("settings.toml");
        write_atomic(&path, "port = 47800\n")?;
        let mode = |p: &Path| std::fs::metadata(p).map(|m| m.permissions().mode() & 0o777);
        assert_eq!(mode(&dir)?, 0o700);
        assert_eq!(mode(&path)?, 0o600);
        assert_eq!(std::fs::read_to_string(&path)?, "port = 47800\n");
        Ok(())
    }

    #[test]
    fn set_key_range_checks() {
        let mut s = Settings::default();
        assert!(set_key(&mut s, keys::PORT, &Variant::from(80u16)).is_err());
        assert!(
            set_key(&mut s, keys::PORT, &Variant::from(48000u32)).is_err(),
            "wrong type"
        );
        assert!(set_key(&mut s, keys::PORT, &Variant::from(1024u16)).is_ok());
        assert_eq!(s.port, 1024);
        assert!(set_key(&mut s, keys::IMAGE_ADVANCE, &Variant::from(3601u32)).is_err());
        assert!(set_key(&mut s, keys::IMAGE_ADVANCE, &Variant::from(0u32)).is_ok());
        assert_eq!(s.image_advance, ImageAdvance::Manual);
        assert!(set_key(&mut s, keys::IMAGE_ADVANCE, &Variant::from(12u32)).is_ok());
        assert_eq!(s.image_advance, ImageAdvance::AfterSeconds(12));
        assert!(set_key(&mut s, keys::ALREADY_PLAYING, &Variant::from("maybe")).is_err());
        assert!(set_key(&mut s, keys::ALREADY_PLAYING, &Variant::from("replace")).is_ok());
        assert_eq!(s.already_playing, AlreadyPlaying::Replace);
        assert!(set_key(&mut s, keys::GPU, &Variant::from("cuda")).is_err());
        assert!(set_key(&mut s, keys::GPU, &Variant::from("cpu_only")).is_ok());
        assert!(set_key(&mut s, keys::BURN_IN, &Variant::from("yes")).is_err());
        assert!(set_key(&mut s, keys::OPEN_WINDOW, &Variant::from(true)).is_ok());
        assert!(matches!(
            set_key(&mut s, "devices", &Variant::from(true)),
            Err(Error::InvalidArgument(_))
        ));
        assert_eq!(s.gpu, Gpu::CpuOnly);
        assert!(s.open_window);
        assert!(!s.burn_in);
    }

    /// REQ-SET-004: the five names pass and come back in `GetSettings`. Another name and another type do not pass.
    #[test]
    fn ut_set_004_image_transition_key() -> R {
        let dir = tempfile::tempdir()?;
        let mut store = Store::load(dir.path().join("settings.toml"));
        let shown = |s: &Store| -> Result<String, Box<dyn std::error::Error>> {
            Ok(String::try_from(
                s.to_dbus()[keys::IMAGE_TRANSITION].try_clone()?,
            )?)
        };
        assert_eq!(shown(&store)?, "fade");
        for name in ["none", "fade", "fade_black", "slide", "wipe"] {
            store.update(|s| set_key(s, keys::IMAGE_TRANSITION, &Variant::from(name)))?;
            assert_eq!(shown(&store)?, name);
        }
        for bad in [
            Variant::from("Fade"),
            Variant::from(""),
            Variant::from(1u32),
        ] {
            assert!(matches!(
                store.update(|s| set_key(s, keys::IMAGE_TRANSITION, &bad)),
                Err(Error::InvalidArgument(_))
            ));
        }
        assert_eq!(shown(&store)?, "wipe", "a refused value changes nothing");
        Ok(())
    }

    /// REQ-MED-013: `SetDeviceLimit` checks the ranges, 0 is no limit, two zeros remove the entry, and the file
    /// keeps the limit.
    #[test]
    fn ut_med_013_set_limit_range_and_file() -> R {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("settings.toml");
        let mut store = Store::load(path.clone());
        for (h, b) in [(100, 0), (4321, 0), (0, 99_999), (0, 1_000_000_001)] {
            assert!(
                matches!(
                    store.update(|s| set_limit(s, "cast:a", h, b)),
                    Err(Error::InvalidArgument(_))
                ),
                "{h} {b}"
            );
        }
        assert!(
            store.get().limits.is_empty(),
            "a refused limit changes nothing"
        );
        store.update(|s| set_limit(s, "cast:a", 1080, 0))?;
        store.update(|s| set_limit(s, "cast:b", 0, 8_000_000))?;
        let back = Store::load(path.clone());
        assert_eq!(
            back.get().limits.get("cast:a"),
            Some(&DeviceLimit {
                max_height: Some(1080),
                max_bitrate: None
            })
        );
        assert_eq!(
            back.get().limits.get("cast:b"),
            Some(&DeviceLimit {
                max_height: None,
                max_bitrate: Some(8_000_000)
            })
        );
        store.update(|s| set_limit(s, "cast:a", 0, 0))?;
        assert!(
            !Store::load(path.clone())
                .get()
                .limits
                .contains_key("cast:a")
        );
        // A limit out of range in the file is dropped on load; a good one stays.
        std::fs::write(
            &path,
            "[limits.\"cast:big\"]\nmax_height = 99999\n[limits.\"cast:ok\"]\nmax_bitrate = 8000000\n",
        )?;
        let loaded = Store::load(path.clone());
        assert!(!loaded.get().limits.contains_key("cast:big"));
        assert!(loaded.get().limits.contains_key("cast:ok"));
        let mut s = Settings::default();
        for n in 0..keys::MAX_LIMITS {
            set_limit(&mut s, &format!("cast:{n}"), 720, 0)?;
        }
        assert!(
            set_limit(&mut s, "cast:new", 720, 0).is_err(),
            "at most MAX_LIMITS"
        );
        assert!(
            set_limit(&mut s, "cast:0", 480, 0).is_ok(),
            "a change is no new entry"
        );
        Ok(())
    }

    #[test]
    fn ut_set_020_store_writes_and_reads_back() -> R {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sjurygg").join("settings.toml");
        let mut store = Store::load(path.clone());
        assert_eq!(store.get(), &Settings::default());
        store.update(|s| set_key(s, keys::PORT, &Variant::from(48001u16)))?;
        assert_eq!(Store::load(path.clone()).get().port, 48001);
        // A refused value changes neither the store nor the file.
        assert!(
            store
                .update(|s| set_key(s, keys::PORT, &Variant::from(1u16)))
                .is_err()
        );
        assert_eq!(store.get().port, 48001);
        assert_eq!(Store::load(path).get().port, 48001);
        assert_eq!(
            std::fs::read_dir(dir.path().join("sjurygg"))?.count(),
            1,
            "no temp file left"
        );
        Ok(())
    }

    #[test]
    fn broken_file_is_not_overwritten() -> R {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "port = \"not a number\"")?;
        let mut store = Store::load(path.clone());
        assert_eq!(store.get(), &Settings::default());
        let r = store.update(|s| set_key(s, keys::PORT, &Variant::from(48001u16)));
        assert!(matches!(r, Err(Error::SettingsFile(_))));
        assert_eq!(std::fs::read_to_string(&path)?, "port = \"not a number\"");
        Ok(())
    }

    #[test]
    fn get_settings_keys() -> R {
        let dir = tempfile::tempdir()?;
        let m = Store::load(dir.path().join("s.toml")).to_dbus();
        assert_eq!(m.len(), 7);
        assert_eq!(
            String::try_from(m[keys::ALREADY_PLAYING].try_clone()?)?,
            "ask"
        );
        assert_eq!(u32::try_from(&m[keys::IMAGE_ADVANCE])?, 8);
        assert_eq!(u16::try_from(&m[keys::PORT])?, 47800);
        Ok(())
    }
}
