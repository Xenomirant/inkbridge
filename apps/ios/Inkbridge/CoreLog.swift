import os

/// The core's log lines in the iPad's system log (ADR-0019): Console.app,
/// or `idevicesyslog` on a computer, subsystem org.inkbridge.ipad. They say
/// why a connection failed on the iPad's side. They hold computer names and
/// addresses, never pairing codes or keys, so they are logged as public.
final class CoreLog: LogSink {
    private let logger = Logger(subsystem: "org.inkbridge.ipad", category: "core")

    /// Once, before the core is used: debug lines too in a debug build.
    static func start() {
        #if DEBUG
        _ = setLogSink(sink: CoreLog(), level: .debug)
        #else
        _ = setLogSink(sink: CoreLog(), level: .info)
        #endif
    }

    func log(level: LogLevel, target: String, message: String) {
        switch level {
        case .error:
            logger.error("\(target, privacy: .public): \(message, privacy: .public)")
        case .warn:
            logger.warning("\(target, privacy: .public): \(message, privacy: .public)")
        // Notice, not info or debug: those aren't kept or relayed to a
        // computer unless the device is set up for it.
        case .info, .debug:
            logger.notice("\(target, privacy: .public): \(message, privacy: .public)")
        }
    }
}
