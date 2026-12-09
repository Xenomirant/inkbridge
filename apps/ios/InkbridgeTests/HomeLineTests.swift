@testable import Inkbridge
import XCTest

final class HomeLineTests: XCTestCase {
    func testConnectingNamesTheComputer() {
        XCTAssertEqual(HomeLine.connecting(to: "Studio", pairing: false), "Connecting to Studio…")
        XCTAssertEqual(HomeLine.connecting(to: "192.168.1.5", pairing: true), "Pairing with 192.168.1.5…")
    }

    func testHintWhileNothingIsPaired() {
        XCTAssertEqual(HomeLine.refreshed("", paired: false, idle: true), HomeLine.pairHint)
        // Why the last try failed gives way to the hint once the list is empty.
        XCTAssertEqual(HomeLine.refreshed("In use by Pad.", paired: false, idle: true), HomeLine.pairHint)
    }

    func testHintGoesOnceSomethingIsPaired() {
        XCTAssertEqual(HomeLine.refreshed(HomeLine.pairHint, paired: true, idle: true), "")
    }

    func testTheTabletCodeSaysWhereToTypeIt() {
        let line = HomeLine.tabletCode("K7Q4-MZP2")
        XCTAssertTrue(line.contains("\n\nK7Q4-MZP2\n\n"), line)
        XCTAssertTrue(line.contains("inkbridge-host --tablet-code K7Q4-MZP2"), line)
    }

    func testOtherLinesStayUntilTheNextTry() {
        XCTAssertEqual(HomeLine.refreshed("In use by Pad.", paired: true, idle: true), "In use by Pad.")
        XCTAssertEqual(HomeLine.refreshed(HomeLine.cablePaused, paired: true, idle: true), HomeLine.cablePaused)
    }

    func testBusyLineIsLeftAlone() {
        // Connecting, or the pad shows: refreshing doesn't touch the line.
        let line = HomeLine.connecting(to: "Studio", pairing: false)
        XCTAssertEqual(HomeLine.refreshed(line, paired: false, idle: false), line)
        XCTAssertEqual(HomeLine.refreshed("", paired: false, idle: false), "")
    }

    func testLeavingOnPurposeShowsCableHint() {
        XCTAssertEqual(HomeLine.afterLeaving(notice: "", cablePaused: true), HomeLine.cablePaused)
    }

    func testLeavingWithCableFreeShowsNothing() {
        XCTAssertEqual(HomeLine.afterLeaving(notice: "", cablePaused: false), "")
    }

    func testTakeOverNoticeWins() {
        let notice = "Pad is using Studio now."
        XCTAssertEqual(HomeLine.afterLeaving(notice: notice, cablePaused: true), notice)
        XCTAssertEqual(HomeLine.afterLeaving(notice: notice, cablePaused: false), notice)
    }

    func testCableHintSurvivesTheRefresh() {
        // leave(saying:onPurpose:) sets the line, then refreshes.
        let left = HomeLine.afterLeaving(notice: "", cablePaused: true)
        XCTAssertEqual(HomeLine.refreshed(left, paired: true, idle: true), HomeLine.cablePaused)
        // The last computer forgotten: pairing is what is left to do.
        XCTAssertEqual(HomeLine.refreshed(left, paired: false, idle: true), HomeLine.pairHint)
    }

    func testCoreErrorsReadAsTheirSentence() {
        let busy = InkbridgeError.Busy(message: "In use by Pad.")
        XCTAssertEqual(AppModel.describe(busy), "In use by Pad.")
        let other = NSError(domain: "test", code: 1, userInfo: [NSLocalizedDescriptionKey: "No route"])
        XCTAssertEqual(AppModel.describe(other), "Connection failed: No route")
    }
}
