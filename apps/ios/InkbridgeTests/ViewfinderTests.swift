import XCTest
@testable import Inkbridge

final class ViewfinderTests: XCTestCase {
    func testTheFrameIsASquareInTheMiddleOnEitherOrientation() {
        for size in [CGSize(width: 1180, height: 820), CGSize(width: 820, height: 1180)] {
            let frame = Viewfinder.frame(in: size)
            XCTAssertEqual(frame.width, 820 * Viewfinder.side, accuracy: 0.01)
            XCTAssertEqual(frame.width, frame.height)
            XCTAssertEqual(frame.midX, size.width / 2, accuracy: 0.01)
            // Raised a little above the centre, inside the view, with room below for the hint.
            XCTAssertGreaterThan(frame.minY, 0)
            XCTAssertLessThan(frame.midY, size.height / 2)
            XCTAssertGreaterThan(size.height - frame.maxY, frame.height * 0.2)
        }
    }
}
