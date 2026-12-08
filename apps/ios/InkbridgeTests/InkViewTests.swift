@testable import Inkbridge
import XCTest

final class InkViewTests: XCTestCase {
    private let tip = CGPoint(x: 10, y: 10)
    private let ahead = [CGPoint(x: 12, y: 11), CGPoint(x: 14, y: 12)]

    func testThePredictionRunsFromTheTipThroughThePredictedPoints() {
        let path = InkView.predictionPath(from: tip, through: ahead, penElsewhere: false)
        XCTAssertEqual(path?.currentPoint, CGPoint(x: 14, y: 12))
        XCTAssertEqual(path?.boundingBox, CGRect(x: 10, y: 10, width: 4, height: 2))
    }

    func testNoPredictionWhileThePenIsOnAnotherTablet() {
        XCTAssertNil(InkView.predictionPath(from: tip, through: ahead, penElsewhere: true))
    }

    func testNoPredictionWithoutATipOrPoints() {
        XCTAssertNil(InkView.predictionPath(from: nil, through: ahead, penElsewhere: false))
        XCTAssertNil(InkView.predictionPath(from: tip, through: [], penElsewhere: false))
    }
}
