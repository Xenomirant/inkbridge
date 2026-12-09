//! The tray app's own choices, in `settings.json` next to the host's
//! identity. Autostart is kept by the OS (the autostart plugin), not here.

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
    /// window: edited here.
    pub max_tablets: usize,
    /// Advanced: the video encoder (a GPU, or the CPU) by its id from
    /// `inkbridge-host --list-encoders`; `None` chooses automatically.
    pub encoder: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            adb: false,
            several_tablets: false,
            max_tablets: ib_host::service::DEFAULT_MAX_TABLETS,
            encoder: None,
        }
    }
}

fn path() -> std::path::PathBuf {
    ib_host::storage::config_dir().join("settings.json")
}

pub fn load() -> Settings {
    std::fs::read_to_string(path())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

pub fn save(settings: &Settings) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(settings).map_err(std::io::Error::other)?;
    std::fs::write(path(), text)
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
}
