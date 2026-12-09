//! The host's log file, `inkbridge.log` next to its identity, for the
//! runners without a terminal: the app and the background host.

use std::path::Path;

/// Past this size the log moves to `inkbridge.log.1` when the host starts
/// (one old log is kept); below it, each run appends.
pub const LIMIT: u64 = 4 * 1024 * 1024;

/// The log's file name in the config folder.
pub const NAME: &str = "inkbridge.log";

/// Opens the log in `dir` for appending: a second start (which then finds
/// the running host and exits) must not wipe the running one's log.
pub fn open(dir: &Path, limit: u64) -> std::io::Result<std::fs::File> {
    let path = dir.join(NAME);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > limit) {
        // Windows refuses while the running host has it open: append then.
        let _ = std::fs::rename(&path, dir.join("inkbridge.log.1"));
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
}

/// Sends `tracing` to the log in the user's config folder (`RUST_LOG`
/// filters, `info` by default), and panics there too.
pub fn init() {
    let dir = crate::storage::config_dir();
    let _ = std::fs::create_dir_all(&dir);
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    match open(&dir, LIMIT) {
        Ok(file) => tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
            .init(),
        Err(_) => tracing_subscriber::fmt().with_env_filter(filter).init(),
    }
    // A panic's message goes to stderr, which nobody reads here.
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("Inkbridge panicked: {info}");
        default(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Starting again appends to the log; a long log moves aside.
    #[test]
    fn the_log_is_appended_to_and_moves_aside_when_long() {
        let dir = std::env::temp_dir().join(format!("inkbridge-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join(NAME);
        std::fs::write(&log, "first run\n").unwrap();
        let mut file = open(&dir, 100).unwrap();
        std::io::Write::write_all(&mut file, b"second run\n").unwrap();
        drop(file);
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "first run\nsecond run\n"
        );
        assert!(!dir.join("inkbridge.log.1").exists());

        let big = "x".repeat(101);
        std::fs::write(&log, &big).unwrap();
        drop(open(&dir, 100).unwrap());
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "");
        assert_eq!(
            std::fs::read_to_string(dir.join("inkbridge.log.1")).unwrap(),
            big
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
