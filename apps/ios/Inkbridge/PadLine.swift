import Foundation

/// The pad's texts: the status in the toolbar, the reconnect panel and
/// the display menu. Pure, so it is tested.
enum PadLine {
    /// The toolbar's status with video: the computer, the link and the
    /// end-to-end latency. `detailed` (a tap) adds the stages, and the
    /// core's encoder note when the picture doesn't come from the
    /// computer's usual encoder; the short form never names the encoder.
    static func status(host: String, usb: Bool, latency: LatencyReport, detailed: Bool) -> String {
        let link = usb ? "USB" : "Wi-Fi"
        guard detailed else {
            return String(format: "%@ · %@ · %.0f ms", host, link, latency.totalMs)
        }
        let line = String(
            format: "%@ · %@ · screen %.0f ms (p95 %.0f) · encode %.0f · net %.0f · %.0f fps",
            host, link, latency.totalMs, latency.totalP95Ms, latency.encodeMs, latency.networkMs, latency.fps
        )
        return status(line, encoder: latency.encoder)
    }

    /// A status line with the core's note on the computer's video encoder
    /// (`LatencyReport.encoder`), when it names one: the software encoder
    /// or another hardware encoder than the usual one.
    static func status(_ line: String, encoder: String?) -> String {
        guard let encoder, !encoder.trimmingCharacters(in: .whitespaces).isEmpty else { return line }
        return "\(line) · \(encoder)"
    }

    /// The toolbar's status without video (a pen-only session): the
    /// computer and the round trip.
    static func status(host: String, rttUs: UInt64) -> String {
        String(format: "%@ · %.1f ms", host, Double(rttUs) / 1000)
    }

    /// A status line with a short hint while the computer's pen is on
    /// another tablet (several tablets in session): this tablet's strokes
    /// don't land until its pen takes the pen back.
    static func status(_ line: String, penElsewhere: Bool) -> String {
        penElsewhere ? "\(line) · pen on another tablet" : line
    }

    /// The toolbar's status once the session is over: the core's reason
    /// (another tablet took the computer over), if it gave one.
    static func ended(reason: String?) -> String {
        reason ?? "Connection lost"
    }

    /// The reconnect panel's line.
    static func reconnecting(to host: String) -> String {
        "Connection lost. Reconnecting to \(host)…"
    }

    /// A display in the Screen menu, with its size when the computer
    /// gave one.
    static func title(of display: HostDisplay) -> String {
        display.width == 0 ? display.name : "\(display.name) · \(display.width)×\(display.height)"
    }
}
