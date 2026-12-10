@testable import Inkbridge
import XCTest

final class PadLineTests: XCTestCase {
    private let latency = LatencyReport(
        encodeMs: 4.4, networkMs: 2.6, totalMs: 17.6, totalP95Ms: 24.2, fps: 59.9, rttMs: 3, bitrateMbps: 20,
        encoder: nil
    )

    func testShortStatusHasLinkAndLatency() {
        XCTAssertEqual(PadLine.status(host: "Studio", usb: false, latency: latency, detailed: false),
                       "Studio · Wi-Fi · 18 ms")
        XCTAssertEqual(PadLine.status(host: "Studio", usb: true, latency: latency, detailed: false),
                       "Studio · USB · 18 ms")
    }

    func testDetailedStatusHasTheStages() {
        XCTAssertEqual(
            PadLine.status(host: "Studio", usb: true, latency: latency, detailed: true),
            "Studio · USB · screen 18 ms (p95 24) · encode 4 · net 3 · 60 fps"
        )
    }

    func testTheDetailedStatusNamesAnEncoderTheCoreNames() {
        var software = latency
        software.encoder = "software encoder"
        XCTAssertEqual(PadLine.status(host: "Studio", usb: false, latency: software, detailed: false),
                       "Studio · Wi-Fi · 18 ms", "the short status never names the encoder")
        XCTAssertEqual(
            PadLine.status(host: "Studio", usb: true, latency: software, detailed: true),
            "Studio · USB · screen 18 ms (p95 24) · encode 4 · net 3 · 60 fps · software encoder"
        )
        XCTAssertEqual(PadLine.status("Studio · USB · 18 ms", encoder: " "), "Studio · USB · 18 ms")
    }

    func testPenOnlyStatusHasTheRoundTrip() {
        XCTAssertEqual(PadLine.status(host: "Studio", rttUs: 1_260), "Studio · 1.3 ms")
        XCTAssertEqual(PadLine.status(host: "Studio", rttUs: 0), "Studio · 0.0 ms")
    }

    func testTheStatusSaysWhenThePenIsOnAnotherTablet() {
        XCTAssertEqual(PadLine.status("Studio · Wi-Fi · 18 ms", penElsewhere: true),
                       "Studio · Wi-Fi · 18 ms · pen on another tablet")
        XCTAssertEqual(PadLine.status("Studio · Wi-Fi · 18 ms", penElsewhere: false), "Studio · Wi-Fi · 18 ms")
    }

    func testEndedShowsTheCoresReason() {
        XCTAssertEqual(PadLine.ended(reason: "Pad is using Studio now."), "Pad is using Studio now.")
        XCTAssertEqual(PadLine.ended(reason: nil), "Connection lost")
    }

    func testReconnectingNamesTheComputer() {
        XCTAssertEqual(PadLine.reconnecting(to: "Studio"), "Connection lost. Reconnecting to Studio…")
    }

    func testDisplayTitleHasSizeWhenKnown() {
        let sized = HostDisplay(name: "Built-in", width: 2560, height: 1600, current: true)
        XCTAssertEqual(PadLine.title(of: sized), "Built-in · 2560×1600")
        let unsized = HostDisplay(name: "Extra screen", width: 0, height: 0, current: false)
        XCTAssertEqual(PadLine.title(of: unsized), "Extra screen")
    }
}
