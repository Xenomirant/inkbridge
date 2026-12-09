import SwiftUI

/// The scanner's frame: a square in the middle to aim the QR code into, the
/// rest of the camera picture dimmed, and a line saying what to do. The
/// scanner still reads the whole picture, so a code just outside the frame
/// is found too.
struct Viewfinder: View {
    static let hint = "Point at the QR code on the computer's screen"
    /// The frame's side as a share of the shorter side of the view.
    static let side: CGFloat = 0.62
    /// Each corner mark's arm as a share of the frame's side.
    static let corner: CGFloat = 0.14
    /// How far the frame sits above the centre, as a share of its side.
    static let raise: CGFloat = 0.08

    /// The frame in a view of `size`: a centred square, raised a little
    /// for the hint.
    static func frame(in size: CGSize) -> CGRect {
        let side = min(size.width, size.height) * Self.side
        return CGRect(
            x: (size.width - side) / 2,
            y: (size.height - side) / 2 - side * raise,
            width: side,
            height: side
        )
    }

    var body: some View {
        GeometryReader { geometry in
            let frame = Self.frame(in: geometry.size)
            ZStack(alignment: .topLeading) {
                Path { path in
                    path.addRect(CGRect(origin: .zero, size: geometry.size))
                    path.addRect(frame)
                }
                .fill(Color.black.opacity(0.6), style: FillStyle(eoFill: true))
                Path { path in
                    let arm = frame.width * Self.corner
                    for (edgeX, armX) in [(frame.minX, arm), (frame.maxX, -arm)] {
                        for (edgeY, armY) in [(frame.minY, arm), (frame.maxY, -arm)] {
                            path.move(to: CGPoint(x: edgeX, y: edgeY + armY))
                            path.addLine(to: CGPoint(x: edgeX, y: edgeY))
                            path.addLine(to: CGPoint(x: edgeX + armX, y: edgeY))
                        }
                    }
                }
                .stroke(Color.white, style: StrokeStyle(lineWidth: 4, lineCap: .round))
                Text(Self.hint)
                    .font(.headline)
                    .foregroundStyle(.white)
                    .frame(width: geometry.size.width)
                    .position(x: geometry.size.width / 2, y: frame.maxY + 40)
            }
        }
        .allowsHitTesting(false)
    }
}
