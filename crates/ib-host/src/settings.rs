//! The user's choices, in `settings.json` next to the host's identity
//! (ADR-0016): the app, the background host and `inkbridge-host --set`
//! share them. Flags override them for one terminal run. Starting at login
//! is kept by the OS (the app's autostart, or [`crate::autostart`]).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Advanced: USB without tethering, through `adb reverse`.
    pub adb: bool,
    /// Advanced: several tablets in session at once, each with its own
    /// picture, one pen drawing at a time (ADR-0014). Off: a tablet takes
    /// the computer over from the other.
    pub several_tablets: bool,
    /// How many tablets at once while `several_tablets` is on. Not in the
    /// app's window: set here or with `--set max_tablets=N`.
    pub max_tablets: usize,
    /// Advanced: the video encoder (a GPU, or the CPU) by its id from
    /// `inkbridge-host --list-encoders`; `None` chooses automatically.
    pub encoder: Option<String>,
    /// Advanced (macOS): capture the screen without asking, with the
    /// Screen Recording permission, instead of the display chosen in the
    /// system picker (ADR-0020).
    pub direct_capture: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            adb: false,
            several_tablets: false,
            max_tablets: crate::service::DEFAULT_MAX_TABLETS,
            encoder: None,
            direct_capture: false,
        }
    }
}

/// Where the settings of the host whose files are in `dir` live.
pub fn path_in(dir: &Path) -> PathBuf {
    dir.join("settings.json")
}

/// The user's settings ([`crate::storage::config_dir`]).
pub fn load() -> Settings {
    load_from(&crate::storage::config_dir())
}

/// The settings in `dir`; the defaults for a missing or unreadable file.
pub fn load_from(dir: &Path) -> Settings {
    std::fs::read_to_string(path_in(dir))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

pub fn save(settings: &Settings) -> std::io::Result<()> {
    save_in(&crate::storage::config_dir(), settings)
}

pub fn save_in(dir: &Path, settings: &Settings) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(settings).map_err(std::io::Error::other)?;
    std::fs::create_dir_all(dir)?;
    std::fs::write(path_in(dir), text + "\n")
}

/// `settings` with `key` set from `value`, as `--set key=value` takes it:
/// JSON (`true`, `3`, `null`, `"x"`), or else a plain string. Unknown
/// keys and values of the wrong type are refused.
pub fn with(settings: &Settings, key: &str, value: &str) -> Result<Settings, String> {
    let serde_json::Value::Object(mut map) =
        serde_json::to_value(settings).map_err(|e| e.to_string())?
    else {
        return Err("settings are not an object".into());
    };
    if !map.contains_key(key) {
        let known: Vec<&str> = map.keys().map(String::as_str).collect();
        return Err(format!(
            "unknown setting `{key}`; the settings are {}",
            known.join(", ")
        ));
    }
    let value =
        serde_json::from_str(value).unwrap_or_else(|_| serde_json::Value::String(value.to_owned()));
    map.insert(key.to_owned(), value);
    serde_json::from_value(serde_json::Value::Object(map)).map_err(|e| format!("`{key}`: {e}"))
}

/// What the host starts with, given `settings`; the rest are defaults.
pub fn options(settings: &Settings, runner: crate::Runner) -> crate::service::ServiceOptions {
    crate::service::ServiceOptions {
        adb: settings.adb,
        several_tablets: settings.several_tablets,
        max_tablets: settings.max_tablets,
        encoder: settings.encoder.clone(),
        direct_capture: settings.direct_capture,
        runner,
        ..crate::service::ServiceOptions::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_or_missing_fields_fall_back_to_defaults() {
        let s: Settings = serde_json::from_str(r#"{"future": 1}"#).unwrap();
        assert_eq!(s, Settings::default());
        let s: Settings = serde_json::from_str(r#"{"adb": true}"#).unwrap();
        assert!(s.adb);
    }

    /// Settings saved before "Several tablets at once" leave it off; on, it
    /// allows two tablets unless the file says more.
    #[test]
    fn several_tablets_are_off_until_turned_on() {
        let s: Settings = serde_json::from_str(r#"{"adb": false}"#).unwrap();
        assert!(!s.several_tablets);
        assert_eq!(s.max_tablets, 2);
        let s: Settings =
            serde_json::from_str(r#"{"several_tablets": true, "max_tablets": 3}"#).unwrap();
        assert!(s.several_tablets);
        assert_eq!(s.max_tablets, 3);
    }

    /// `--set` takes JSON or a plain string, and refuses what isn't a setting.
    #[test]
    fn a_setting_is_set_from_text() {
        let s = Settings::default();
        assert!(with(&s, "adb", "true").unwrap().adb);
        assert_eq!(with(&s, "max_tablets", "3").unwrap().max_tablets, 3);
        assert_eq!(
            with(&s, "encoder", "pci-8086-7d67")
                .unwrap()
                .encoder
                .as_deref(),
            Some("pci-8086-7d67")
        );
        let auto = Settings {
            encoder: Some("x".into()),
            ..Settings::default()
        };
        assert_eq!(with(&auto, "encoder", "null").unwrap().encoder, None);
        assert!(with(&s, "adb", "yes").is_err(), "a string isn't a bool");
        let unknown = with(&s, "colour", "blue").unwrap_err();
        assert!(unknown.contains("adb"), "{unknown}");
    }

    /// Settings saved before direct capture existed keep the picker
    /// (ADR-0020); turned on, it reaches the host.
    #[test]
    fn direct_capture_is_off_until_turned_on() {
        let s: Settings = serde_json::from_str(r#"{"adb": false}"#).unwrap();
        assert!(!s.direct_capture);
        let on = with(&s, "direct_capture", "true").unwrap();
        assert!(options(&on, crate::Runner::App).direct_capture);
        assert!(!options(&s, crate::Runner::App).direct_capture);
    }

    #[test]
    fn settings_are_saved_and_loaded_again() {
        let dir = std::env::temp_dir().join(format!("inkbridge-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(load_from(&dir), Settings::default());
        let s = Settings {
            several_tablets: true,
            ..Settings::default()
        };
        save_in(&dir, &s).unwrap();
        assert_eq!(load_from(&dir), s);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
