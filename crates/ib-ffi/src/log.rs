//! The core's log, sent to the app's platform log (ADR-0019): `os_log` on
//! the iPad, logcat on Android. Without it, why a tablet doesn't connect is
//! visible only on the computer's side.
//!
//! The core and the crates it uses log through `tracing`; [`set_log_sink`]
//! installs a subscriber that hands each event to the app's [`LogSink`].
//! Connection setup and teardown log, and a summary of the picture's
//! latency every 10 s while frames are shown; never the pen or video paths
//! per sample or frame.

use std::fmt::Write as _;
use std::sync::Arc;

use tracing::field::{Field, Visit};
use tracing_subscriber::Layer;
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::layer::{Context, SubscriberExt as _};

/// How much a log line matters, most first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
}

impl LogLevel {
    fn of(level: tracing::Level) -> Self {
        match level {
            tracing::Level::ERROR => Self::Error,
            tracing::Level::WARN => Self::Warn,
            tracing::Level::INFO => Self::Info,
            _ => Self::Debug,
        }
    }

    fn filter(self) -> LevelFilter {
        match self {
            Self::Error => LevelFilter::ERROR,
            Self::Warn => LevelFilter::WARN,
            Self::Info => LevelFilter::INFO,
            Self::Debug => LevelFilter::DEBUG,
        }
    }
}

/// The app's platform log. Called on the core's threads.
#[uniffi::export(with_foreign)]
pub trait LogSink: Send + Sync {
    /// One line: `target` is where in the core it comes from
    /// (`ib_transport::tcp`), `message` the line with its fields.
    fn log(&self, level: LogLevel, target: String, message: String);
}

/// Sends the core's log lines at `level` and above to `sink`, for the rest
/// of the process; the libraries the core uses only from warnings up.
/// Returns whether it took effect: only the first call does.
#[uniffi::export]
#[must_use]
pub fn set_log_sink(sink: Arc<dyn LogSink>, level: LogLevel) -> bool {
    tracing::subscriber::set_global_default(subscriber(sink, level)).is_ok()
}

/// The core's own crates, logged at the level asked for.
const CORE: [&str; 4] = ["ib_ffi", "ib_transport", "ib_session", "ib_protocol"];

fn subscriber(sink: Arc<dyn LogSink>, level: LogLevel) -> impl tracing::Subscriber + Send + Sync {
    let targets = CORE.iter().fold(
        Targets::new().with_default(LevelFilter::WARN),
        |t, crate_name| t.with_target(*crate_name, level.filter()),
    );
    tracing_subscriber::registry().with(ToSink { sink }.with_filter(targets))
}

/// Hands each event to the app's sink.
struct ToSink {
    sink: Arc<dyn LogSink>,
}

impl<S: tracing::Subscriber> Layer<S> for ToSink {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        let mut line = Line::default();
        event.record(&mut line);
        let meta = event.metadata();
        self.sink.log(
            LogLevel::of(*meta.level()),
            meta.target().to_owned(),
            line.0,
        );
    }
}

/// An event's message, then its other fields as `name=value`.
#[derive(Default)]
struct Line(String);

impl Visit for Line {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let fields = std::mem::take(&mut self.0);
            let _ = write!(self.0, "{value:?}{fields}");
        } else {
            let _ = write!(self.0, " {}={value:?}", field.name());
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            let fields = std::mem::take(&mut self.0);
            let _ = write!(self.0, "{value}{fields}");
        } else {
            let _ = write!(self.0, " {}={value}", field.name());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Kept(Mutex<Vec<(LogLevel, String, String)>>);

    impl LogSink for Kept {
        fn log(&self, level: LogLevel, target: String, message: String) {
            self.0.lock().unwrap().push((level, target, message));
        }
    }

    fn logged(level: LogLevel, emit: impl FnOnce()) -> Vec<(LogLevel, String, String)> {
        let kept = Arc::new(Kept::default());
        tracing::subscriber::with_default(subscriber(kept.clone(), level), emit);
        kept.0.lock().unwrap().clone()
    }

    #[test]
    fn a_line_has_its_level_target_message_and_fields() {
        let lines = logged(LogLevel::Debug, || {
            let addr = "127.0.0.1:27840";
            tracing::debug!(target: "ib_transport::tcp", %addr, tries = 3, "listening");
        });
        assert_eq!(
            lines,
            [(
                LogLevel::Debug,
                "ib_transport::tcp".to_owned(),
                "listening addr=127.0.0.1:27840 tries=3".to_owned()
            )]
        );
    }

    #[test]
    fn lines_below_the_level_are_left_out() {
        let lines = logged(LogLevel::Info, || {
            tracing::debug!(target: "ib_ffi::client", "not this");
            tracing::info!(target: "ib_ffi::client", "this");
        });
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].2, "this");
    }

    /// The libraries under the core (TLS, QUIC) would flood the log.
    #[test]
    fn other_crates_log_only_warnings_and_errors() {
        let lines = logged(LogLevel::Debug, || {
            tracing::debug!(target: "rustls::client", "noise");
            tracing::warn!(target: "quinn::connection", "worth knowing");
        });
        assert_eq!(
            lines,
            [(
                LogLevel::Warn,
                "quinn::connection".to_owned(),
                "worth knowing".to_owned()
            )]
        );
    }
}
