import UIKit

/// Local ink: the stroke drawn on the iPad the moment the Pencil moves,
/// before the computer's picture of it arrives (a capture, an encode and a
/// network trip later). A short predicted extension, from the touches
/// iPadOS predicts, runs ahead of the tip. The ink is a bridge only: it
/// goes away shortly after the pen lifts, when the real ink is on screen.
/// A faint see-through grey: it shows where the stroke goes without
/// competing with the app's real colours. Same look and widths as on
/// Android.
final class InkView: UIView {
    /// From the core, the same on every client.
    static let fadeAfter = TimeInterval(inkFadeMs()) / 1000
    /// Opaque grey, made see-through for the whole view at once (so
    /// overlapping pieces of a stroke don't add up to darker spots).
    private static let color = UIColor(white: 0.5, alpha: 1).cgColor
    static let opacity: Float = 0.35

    /// The stroke being drawn: one path per width (pressure varies along a
    /// stroke; a path has one width), in a layer per stroke.
    private var stroke: CALayer?
    private var widths: [Int: (CAShapeLayer, CGMutablePath)] = [:]
    private var last: CGPoint?
    private let prediction = CAShapeLayer()
    private var fade: DispatchWorkItem?

    override init(frame: CGRect) {
        super.init(frame: frame)
        isUserInteractionEnabled = false
        backgroundColor = .clear
        layer.opacity = Self.opacity
        style(prediction, width: 1.5)
        layer.addSublayer(prediction)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError("not used") }

    private func style(_ shape: CAShapeLayer, width: CGFloat) {
        shape.strokeColor = Self.color
        shape.fillColor = nil
        shape.lineWidth = width
        shape.lineCap = .round
        shape.lineJoin = .round
    }

    /// The pen touched down.
    func begin(at point: CGPoint) {
        fade?.cancel()
        let strokeLayer = CALayer()
        layer.insertSublayer(strokeLayer, below: prediction)
        stroke = strokeLayer
        widths = [:]
        last = point
    }

    /// The pen moved to `point` with `pressure` (0…1).
    func add(_ point: CGPoint, pressure: CGFloat) {
        guard let from = last, let stroke else { return }
        // 1.5 to 10.5 pixels, as on Android, in half-point steps.
        let points = (1.5 + min(max(pressure, 0), 1) * 9) / max(contentScaleFactor, 1)
        let key = max(1, Int((points * 2).rounded()))
        let entry = widths[key] ?? {
            let shape = CAShapeLayer()
            style(shape, width: CGFloat(key) / 2)
            stroke.addSublayer(shape)
            return (shape, CGMutablePath())
        }()
        entry.1.move(to: from)
        entry.1.addLine(to: point)
        widths[key] = entry
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        entry.0.path = entry.1
        CATransaction.commit()
        last = point
    }

    /// Where iPadOS expects the pen to be next; replaces the last prediction.
    func predict(_ points: [CGPoint], pressure: CGFloat) {
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        if let from = last, !points.isEmpty {
            let path = CGMutablePath()
            path.move(to: from)
            points.forEach { path.addLine(to: $0) }
            prediction.lineWidth = (1.5 + min(max(pressure, 0), 1) * 9) / max(contentScaleFactor, 1)
            prediction.path = path
        } else {
            prediction.path = nil
        }
        CATransaction.commit()
    }

    /// The pen lifted: the ink stays until the real one has arrived.
    func end() {
        predict([], pressure: 0)
        last = nil
        stroke = nil
        let work = DispatchWorkItem { [weak self] in self?.clear() }
        fade = work
        DispatchQueue.main.asyncAfter(deadline: .now() + Self.fadeAfter, execute: work)
    }

    func clear() {
        fade?.cancel()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        layer.sublayers?.filter { $0 !== prediction }.forEach { $0.removeFromSuperlayer() }
        prediction.path = nil
        CATransaction.commit()
    }
}
