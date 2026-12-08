import CoreGraphics

/// The Pencil's numbers: pressure from force, and local ink's width.
/// Pure, so it is tested.
enum PenMath {
    /// Pressure 0…1 from a touch's force. Writing uses little of the
    /// Pencil's force range (about a tenth to a half of the maximum), so
    /// the square root spreads it over the scale, as a pressure curve in a
    /// drawing app would. Without a maximum (no force sensing) it is 0.5.
    static func pressure(force: CGFloat, maximum: CGFloat) -> Float {
        guard maximum > 0 else { return 0.5 }
        return Float(min(max(force / maximum, 0), 1)).squareRoot()
    }

    /// Local ink's line width in points at `scale` pixels per point: 1.5
    /// to 10.5 pixels, as on Android.
    static func inkWidth(pressure: CGFloat, scale: CGFloat) -> CGFloat {
        (1.5 + min(max(pressure, 0), 1) * 9) / max(scale, 1)
    }
}
