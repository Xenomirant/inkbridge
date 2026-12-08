import UIKit

/// Local ink: the stroke drawn on the iPad the moment the Pencil moves,
/// before the computer's picture of it arrives (a capture, an encode and a
/// network trip later). The core keeps it a short trail behind the tip:
/// each piece stays about as long as the measured latency, until the real
/// stroke is under it, and fades within a few frames; this view draws what
/// the core says, every frame while there is any. A short predicted
/// extension, from the touches iPadOS predicts, runs ahead of the tip.
/// A faint see-through grey, same look and widths as on Android. While
/// the computer's pen is on another tablet the core's trail is empty and
/// the prediction isn't drawn either: the stroke wouldn't land.
final class InkView: UIView {
    /// Grey at the ink's full strength; each piece's own fade on top.
    private static let opacity: CGFloat = 0.35
    private static let grey: CGFloat = 0.5

    private let trail: InkTrail
    private var shown: [InkSegment] = []
    private var frameLink: CADisplayLink?
    private var last: CGPoint?
    private let prediction = CAShapeLayer()

    init(trail: InkTrail) {
        self.trail = trail
        super.init(frame: .zero)
        isUserInteractionEnabled = false
        isOpaque = false
        backgroundColor = .clear
        contentMode = .redraw
        prediction.strokeColor = UIColor(white: Self.grey, alpha: Self.opacity).cgColor
        prediction.fillColor = nil
        prediction.lineCap = .round
        prediction.lineJoin = .round
        layer.addSublayer(prediction)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError("not used") }

    /// 1.5 to 10.5 pixels, as on Android (`PenMath.inkWidth`).
    private func width(_ pressure: CGFloat) -> CGFloat {
        PenMath.inkWidth(pressure: pressure, scale: contentScaleFactor)
    }

    /// The pen touched down.
    func begin(at point: CGPoint) {
        trail.lift()
        trail.penTo(x: Float(point.x), y: Float(point.y), pressure: 0)
        last = point
    }

    /// The pen moved to `point` with `pressure` (0…1).
    func add(_ point: CGPoint, pressure: CGFloat) {
        trail.penTo(x: Float(point.x), y: Float(point.y), pressure: Float(pressure))
        last = point
        refresh()
    }

    /// Where iPadOS expects the pen to be next; replaces the last prediction.
    func predict(_ points: [CGPoint], pressure: CGFloat) {
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        let elsewhere = !points.isEmpty && trail.hidden()
        let path = Self.predictionPath(from: last, through: points, penElsewhere: elsewhere)
        if path != nil {
            prediction.lineWidth = width(pressure)
        }
        prediction.path = path
        CATransaction.commit()
    }

    /// The prediction from the last real point `from` through `points`;
    /// none without them, or while the pen is on another tablet.
    static func predictionPath(from: CGPoint?, through points: [CGPoint], penElsewhere: Bool) -> CGPath? {
        guard let from, !points.isEmpty, !penElsewhere else { return nil }
        let path = CGMutablePath()
        path.move(to: from)
        points.forEach { path.addLine(to: $0) }
        return path
    }

    /// The pen lifted: what is left of the trail fades on its own.
    func end() {
        predict([], pressure: 0)
        trail.lift()
        last = nil
        refresh()
    }

    /// Turns local ink on or off (the user's choice, kept by the core's client).
    func setEnabled(_ enabled: Bool) {
        trail.setEnabled(on: enabled)
        refresh()
    }

    func clear() {
        trail.clear()
        predict([], pressure: 0)
        refresh()
    }

    /// Takes the trail as it is now and redraws; runs every frame while
    /// any ink is left.
    @objc private func refresh() {
        shown = trail.visible()
        setNeedsDisplay()
        if shown.isEmpty {
            frameLink?.invalidate()
            frameLink = nil
        } else if frameLink == nil {
            let link = CADisplayLink(target: self, selector: #selector(refresh))
            link.add(to: .main, forMode: .common)
            frameLink = link
        }
    }

    override func draw(_ rect: CGRect) {
        guard let context = UIGraphicsGetCurrentContext() else { return }
        context.setLineCap(.round)
        // Each piece replaces what is under it, so overlapping pieces of a
        // stroke don't add up to darker spots (as on Android).
        context.setBlendMode(.copy)
        for piece in shown {
            context.setStrokeColor(UIColor(white: Self.grey, alpha: Self.opacity * CGFloat(piece.alpha)).cgColor)
            context.setLineWidth(width(CGFloat(piece.pressure)))
            context.move(to: CGPoint(x: CGFloat(piece.x0), y: CGFloat(piece.y0)))
            context.addLine(to: CGPoint(x: CGFloat(piece.x1), y: CGFloat(piece.y1)))
            context.strokePath()
        }
    }
}
