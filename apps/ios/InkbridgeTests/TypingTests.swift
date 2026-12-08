@testable import Inkbridge
import XCTest

final class TypingTests: XCTestCase {
    private let none = KeyModifiers(shift: false, ctrl: false, alt: false, meta: false)
    private let command = KeyModifiers(shift: false, ctrl: false, alt: false, meta: true)

    func testReturnIsEnter() {
        XCTAssertEqual(Typing.from("\n", modifiers: none), .key(.enter))
        XCTAssertEqual(Typing.from("\n", modifiers: command), .key(.enter))
    }

    func testTextGoesAsText() {
        XCTAssertEqual(Typing.from("a", modifiers: none), .text("a"))
        XCTAssertEqual(Typing.from("привет", modifiers: none), .text("привет"))
    }

    func testHeldModifierMakesAShortcut() {
        XCTAssertEqual(Typing.from("C", modifiers: command), .key(.char(value: "c")))
        let shift = KeyModifiers(shift: true, ctrl: false, alt: false, meta: false)
        XCTAssertEqual(Typing.from("é", modifiers: shift), .key(.char(value: "é")))
    }

    func testLongerTextIgnoresModifiers() {
        // A dictation or a paste is text, even with a modifier held.
        XCTAssertEqual(Typing.from("hello", modifiers: command), .text("hello"))
    }

    func testAnyHeld() {
        XCTAssertFalse(Typing.anyHeld(none))
        XCTAssertTrue(Typing.anyHeld(command))
        XCTAssertTrue(Typing.anyHeld(KeyModifiers(shift: false, ctrl: true, alt: false, meta: false)))
        XCTAssertTrue(Typing.anyHeld(KeyModifiers(shift: false, ctrl: false, alt: true, meta: false)))
    }
}
