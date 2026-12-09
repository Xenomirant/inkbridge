import Foundation

/// The home screen's line under the title (`AppModel.status`): what the
/// app is doing, or why the last session ended. Pure, so it is tested.
enum HomeLine {
    /// While no computer is paired.
    static let pairHint = "Start Inkbridge on your computer and scan its QR code."
    /// While the cable waits for a tap (`Client.pauseCable`).
    static let cablePaused = "Tap a computer to connect again."

    /// While a connection is being made to `label` (a computer's name or
    /// address).
    static func connecting(to label: String, pairing: Bool) -> String {
        pairing ? "Pairing with \(label)…" : "Connecting to \(label)…"
    }

    /// Under `connecting(to:pairing:)` when the computer hasn't answered for
    /// a few seconds (ADR-0017): its firewall may keep this tablet out, but
    /// the computer can reach the tablet once its user types `code` there.
    static func tabletCode(_ code: String) -> String {
        "No answer from the computer yet: its firewall may block this tablet.\n"
            + "On the computer, enter this code in Inkbridge's pairing window:\n\n\(code)\n\n"
            + "(or run: inkbridge-host --tablet-code \(code))"
    }

    /// The line after the list of paired computers is read again. It
    /// changes only while `idle` (no attempt, no pad): the pairing hint
    /// while none is paired, gone once one is. Other lines stay until the
    /// next try.
    static func refreshed(_ line: String, paired: Bool, idle: Bool) -> String {
        guard idle else { return line }
        if !paired { return pairHint }
        return line == pairHint ? "" : line
    }

    /// The line after leaving the pad: the `notice` (another tablet took
    /// the computer over), or else the cable's hint while it is paused.
    static func afterLeaving(notice: String, cablePaused paused: Bool) -> String {
        notice.isEmpty && paused ? cablePaused : notice
    }
}
