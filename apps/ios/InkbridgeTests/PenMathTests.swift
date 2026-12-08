@testable import Inkbridge
import XCTest

final class PenMathTests: XCTestCase {
    func testPressureSpreadsLightForce() {
        // A quarter of the force is half the pressure.
        XCTAssertEqual(PenMath.pressure(force: 1, maximum: 4), 0.5, accuracy: 1e-6)
        XCTAssertEqual(PenMath.pressure(force: 4, maximum: 4), 1, accuracy: 1e-6)
        XCTAssertEqual(PenMath.pressure(force: 0, maximum: 4), 0, accuracy: 1e-6)
    }

    func testPressureStaysInRange() {
        XCTAssertEqual(PenMath.pressure(force: 9, maximum: 4), 1, accuracy: 1e-6)
        XCTAssertEqual(PenMath.pressure(force: -1, maximum: 4), 0, accuracy: 1e-6)
    }

    func testPressureWithoutForceSensingIsHalf() {
        XCTAssertEqual(PenMath.pressure(force: 0, maximum: 0), 0.5)
    }

    func testInkWidthInPixels() {
        // 1.5 to 10.5 pixels, at two pixels per point.
        XCTAssertEqual(PenMath.inkWidth(pressure: 0, scale: 2), 0.75, accuracy: 1e-9)
        XCTAssertEqual(PenMath.inkWidth(pressure: 1, scale: 2), 5.25, accuracy: 1e-9)
        XCTAssertEqual(PenMath.inkWidth(pressure: 2, scale: 2), 5.25, accuracy: 1e-9)
        // No scale yet (a view off screen): one pixel per point.
        XCTAssertEqual(PenMath.inkWidth(pressure: 0.5, scale: 0), 6, accuracy: 1e-9)
    }
}
