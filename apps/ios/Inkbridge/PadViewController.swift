import SwiftUI
import UIKit

/// The pad in SwiftUI; one view controller per session.
struct PadView: UIViewControllerRepresentable {
    let session: Session
    @EnvironmentObject var model: AppModel

    func makeUIViewController(context: Context) -> PadViewController {
        PadViewController(session: session, model: model)
    }

    func updateUIViewController(_ controller: PadViewController, context: Context) {}
}

/// The computer's screen with Apple Pencil input on it.
///
/// - Pencil: every coalesced touch becomes a sample (240 Hz on Pencil 2
///   and Pro), with pressure, tilt from altitude/azimuth, and barrel roll on
///   Pencil Pro. Hover (iPads that support it) moves the pointer.
/// - Two fingers scroll; pinching sends the fingers, which the computer
///   turns into its own zoom where it can.
/// - The picture keeps the computer's aspect; pen positions are relative to
///   it, as on Android.
final class PadViewController: UIViewController, UIGestureRecognizerDelegate {
    private let session: Session
    private weak var model: AppModel?
    private let video: VideoRenderer
    private let toolbar = UIStackView()
    private let statusLabel = UILabel()
    private let screenButton = UIButton(type: .system)
    private let keysButton = UIButton(type: .system)
    private lazy var keyInput = KeyInputView(session: session)
    /// The stroke drawn on the iPad at once, until the computer's arrives.
    private let ink = InkView()

    /// The part of the view the computer's region fills (view points).
    private var area = CGRect.zero
    private var regionSize = CGSize(width: 16, height: 9)
    private var lastViewport = CGSize.zero
    private var ticker: Timer?
    private var detailed = false

    /// Pen state: in contact, hovering (pencil near the screen), or away.
    private var inContact = false
    private var hovering = false
    private var outOfRange: DispatchWorkItem?

    init(session: Session, model: AppModel) {
        self.session = session
        self.model = model
        video = VideoRenderer(session: session)
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError("not used") }

    override var prefersStatusBarHidden: Bool { true }
    override var prefersHomeIndicatorAutoHidden: Bool { true }
    override var preferredScreenEdgesDeferringSystemGestures: UIRectEdge { .all }

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = .black
        view.isMultipleTouchEnabled = true
        if session.hasVideo() {
            view.layer.addSublayer(video.layer)
            view.addSubview(ink)
        }
        setUpToolbar()
        view.addSubview(keyInput)

        let pan = UIPanGestureRecognizer(target: self, action: #selector(twoFingerPan(_:)))
        pan.minimumNumberOfTouches = 2
        pan.maximumNumberOfTouches = 2
        pan.allowedTouchTypes = [NSNumber(value: UITouch.TouchType.direct.rawValue)]
        pan.delegate = self
        view.addGestureRecognizer(pan)
        let pinch = UIPinchGestureRecognizer(target: self, action: #selector(pinch(_:)))
        pinch.allowedTouchTypes = [NSNumber(value: UITouch.TouchType.direct.rawValue)]
        pinch.delegate = self
        view.addGestureRecognizer(pinch)
        view.addGestureRecognizer(UIHoverGestureRecognizer(target: self, action: #selector(hover(_:))))

        if session.hasVideo() { video.start() }
        ticker = Timer.scheduledTimer(withTimeInterval: 0.25, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated { self?.tick() }
        }
    }

    override func viewDidDisappear(_ animated: Bool) {
        super.viewDidDisappear(animated)
        ticker?.invalidate()
        video.stop()
    }

    override func viewDidLayoutSubviews() {
        super.viewDidLayoutSubviews()
        let scale = view.window?.screen.scale ?? UIScreen.main.scale
        let pixels = CGSize(width: view.bounds.width * scale, height: view.bounds.height * scale)
        if pixels != lastViewport {
            lastViewport = pixels
            try? session.sendViewport(width: UInt32(pixels.width), height: UInt32(pixels.height))
        }
        layoutArea()
    }

    /// The computer's region, aspect-fitted into the view.
    private func layoutArea() {
        let bounds = view.bounds
        guard regionSize.width > 0, regionSize.height > 0, bounds.width > 0 else { return }
        let scale = min(bounds.width / regionSize.width, bounds.height / regionSize.height)
        let size = CGSize(width: regionSize.width * scale, height: regionSize.height * scale)
        area = CGRect(x: (bounds.width - size.width) / 2, y: (bounds.height - size.height) / 2,
                      width: size.width, height: size.height)
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        video.layer.frame = area
        CATransaction.commit()
        ink.frame = view.bounds
    }

    // MARK: Status, displays, connection

    private func tick() {
        guard session.isConnected() else {
            statusLabel.text = "Connection lost, reconnecting…"
            model?.connectionLost()
            return
        }
        let host = session.host()
        let region = CGSize(width: CGFloat(host.regionWidth), height: CGFloat(host.regionHeight))
        if region != regionSize, region.width > 0 {
            regionSize = region
            layoutArea()
        }
        screenButton.isHidden = session.displays().count < 2
        keysButton.isHidden = !session.keyboardAvailable()
        let link = host.usb ? "USB" : "Wi-Fi"
        if session.hasVideo() {
            let l = session.latency()
            statusLabel.text = detailed
                ? String(format: "%@ · %@ · screen %.0f ms (p95 %.0f) · encode %.0f · net %.0f · %.0f fps",
                         host.name, link, l.totalMs, l.totalP95Ms, l.encodeMs, l.networkMs, l.fps)
                : String(format: "%@ · %@ · %.0f ms", host.name, link, l.totalMs)
        } else {
            statusLabel.text = String(format: "%@ · %.1f ms", host.name, Double(session.rttUs()) / 1000)
        }
        keyInput.names = session.keyNames()
    }

    private func setUpToolbar() {
        func chip(_ title: String, _ action: @escaping () -> Void) -> UIButton {
            let b = UIButton(type: .system)
            b.setTitle(title, for: .normal)
            b.titleLabel?.font = .preferredFont(forTextStyle: .subheadline)
            b.addAction(UIAction { _ in action() }, for: .touchUpInside)
            return b
        }
        let back = chip("‹ Computers") { [weak self] in self?.model?.leave() }
        screenButton.setTitle("Screen", for: .normal)
        screenButton.showsMenuAsPrimaryAction = true
        screenButton.menu = UIMenu(children: [UIDeferredMenuElement.uncached { [weak self] done in
            done(self?.displayMenu() ?? [])
        }])
        keysButton.setTitle("Keys", for: .normal)
        keysButton.addAction(UIAction { [weak self] _ in self?.toggleKeyboard() }, for: .touchUpInside)
        statusLabel.font = .preferredFont(forTextStyle: .footnote)
        statusLabel.textColor = .secondaryLabel
        statusLabel.isUserInteractionEnabled = true
        statusLabel.addGestureRecognizer(UITapGestureRecognizer(target: self, action: #selector(toggleDetail)))
        for v in [back, screenButton, keysButton, statusLabel] as [UIView] { toolbar.addArrangedSubview(v) }
        toolbar.axis = .horizontal
        toolbar.spacing = 16
        toolbar.layoutMargins = UIEdgeInsets(top: 6, left: 14, bottom: 6, right: 14)
        toolbar.isLayoutMarginsRelativeArrangement = true
        toolbar.backgroundColor = UIColor(white: 0.08, alpha: 0.75)
        toolbar.layer.cornerRadius = 12
        toolbar.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(toolbar)
        NSLayoutConstraint.activate([
            toolbar.topAnchor.constraint(equalTo: view.topAnchor, constant: 8),
            toolbar.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 8),
        ])
    }

    @objc private func toggleDetail() { detailed.toggle() }

    private func displayMenu() -> [UIMenuElement] {
        session.displays().enumerated().map { index, d in
            let title = d.width == 0 ? d.name : "\(d.name) · \(d.width)×\(d.height)"
            return UIAction(title: title, state: d.current ? .on : .off) { [weak self] _ in
                guard let self, !d.current else { return }
                try? self.session.selectDisplay(index: UInt32(index))
            }
        }
    }

    private func toggleKeyboard() {
        if keyInput.isFirstResponder { keyInput.resignFirstResponder() } else { keyInput.becomeFirstResponder() }
    }

    // MARK: Apple Pencil

    override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent?) {
        pencil(touches, event, contact: .contact)
    }

    override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent?) {
        pencil(touches, event, contact: .contact)
    }

    override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent?) {
        pencil(touches, event, contact: .hover)
    }

    override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent?) {
        pencil(touches, event, contact: .hover)
    }

    private func pencil(_ touches: Set<UITouch>, _ event: UIEvent?, contact: PenContact) {
        guard let touch = touches.first(where: { $0.type == .pencil }) else { return }
        outOfRange?.cancel()
        let all = event?.coalescedTouches(for: touch) ?? [touch]
        var samples = all.map { sample($0, contact: .contact) }
        if contact != .contact, var last = samples.last {
            last.contact = contact
            last.pressure = 0
            samples[samples.count - 1] = last
        }
        try? session.sendPen(samples: samples)
        drawInk(all, event, touch: touch, contact: contact)
        // Touching down and lifting also go on the reliable control stream.
        let touching = contact == .contact
        if touching != inContact, let edge = touching ? samples.first : samples.last {
            inContact = touching
            try? session.sendTransition(sample: edge)
        }
        hovering = !touching
        if !touching { scheduleOutOfRange(after: samples.last) }
    }

    /// Local ink for this batch of touches, with iPadOS's prediction of
    /// where the pen goes next.
    private func drawInk(_ touches: [UITouch], _ event: UIEvent?, touch: UITouch, contact: PenContact) {
        guard session.hasVideo(), let first = touches.first else { return }
        if !inContact && contact == .contact {
            ink.begin(at: first.preciseLocation(in: ink))
        }
        guard contact == .contact else {
            ink.end()
            return
        }
        for t in touches {
            ink.add(t.preciseLocation(in: ink), pressure: CGFloat(Self.pressure(t)))
        }
        let predicted = event?.predictedTouches(for: touch) ?? []
        ink.predict(predicted.map { $0.preciseLocation(in: ink) },
                    pressure: CGFloat(touches.last.map(Self.pressure) ?? 0.5))
    }

    /// Pressure 0…1. Writing uses little of the Pencil's force range
    /// (about a tenth to a half of the maximum), so the square root spreads
    /// it over the scale, as a pressure curve in a drawing app would.
    static func pressure(_ touch: UITouch) -> Float {
        guard touch.maximumPossibleForce > 0 else { return 0.5 }
        return Float(min(max(touch.force / touch.maximumPossibleForce, 0), 1)).squareRoot()
    }

    private func sample(_ touch: UITouch, contact: PenContact) -> StylusSample {
        let at = touch.preciseLocation(in: view)
        let tilt = pencilTilt(altitude: Float(touch.altitudeAngle), azimuth: Float(touch.azimuthAngle(in: view)))
        var roll: Float = 0
        if #available(iOS 17.5, *) {
            roll = Float(touch.rollAngle * 180 / .pi)
        }
        return StylusSample(
            tUs: UInt64(touch.timestamp * 1_000_000),
            x: normalised(at.x, area.minX, area.width),
            y: normalised(at.y, area.minY, area.height),
            pressure: contact == .contact ? Self.pressure(touch) : 0,
            tiltX: tilt.x, tiltY: tilt.y, rotation: roll,
            contact: contact, eraser: false, barrelButton: false
        )
    }

    private func normalised(_ v: CGFloat, _ origin: CGFloat, _ size: CGFloat) -> Float {
        size > 0 ? Float(min(max((v - origin) / size, 0), 1)) : 0
    }

    /// The pencil near the screen (iPads with hover): the pointer follows.
    @objc private func hover(_ r: UIHoverGestureRecognizer) {
        guard r.zOffset > 0 || hovering, !inContact else { return }
        let at = r.location(in: view)
        let tilt = pencilTilt(altitude: Float(r.altitudeAngle), azimuth: Float(r.azimuthAngle(in: view)))
        let s = StylusSample(
            tUs: UInt64(ProcessInfo.processInfo.systemUptime * 1_000_000),
            x: normalised(at.x, area.minX, area.width), y: normalised(at.y, area.minY, area.height),
            pressure: 0, tiltX: tilt.x, tiltY: tilt.y, rotation: 0,
            contact: .hover, eraser: false, barrelButton: false
        )
        switch r.state {
        case .began, .changed:
            outOfRange?.cancel()
            hovering = true
            try? session.sendPen(samples: [s])
        case .ended, .cancelled:
            scheduleOutOfRange(after: s)
        default:
            break
        }
    }

    /// The pencil left: after a moment (it may be touching down), tell the
    /// computer it is out of range.
    private func scheduleOutOfRange(after last: StylusSample?) {
        guard var s = last else { return }
        outOfRange?.cancel()
        let work = DispatchWorkItem { [weak self] in
            guard let self, !self.inContact else { return }
            s.contact = .outOfRange
            s.pressure = 0
            self.hovering = false
            try? self.session.sendTransition(sample: s)
        }
        outOfRange = work
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.15, execute: work)
    }

    // MARK: Fingers

    func gestureRecognizer(_ g: UIGestureRecognizer, shouldReceive touch: UITouch) -> Bool {
        touch.type == .direct
    }

    private var lastPan = CGPoint.zero

    @objc private func twoFingerPan(_ g: UIPanGestureRecognizer) {
        guard area.width > 0 else { return }
        let at = g.location(in: view)
        let t = UInt64(ProcessInfo.processInfo.systemUptime * 1_000_000)
        let x = normalised(at.x, area.minX, area.width), y = normalised(at.y, area.minY, area.height)
        switch g.state {
        case .began:
            lastPan = at
        case .changed:
            let dx = Float((at.x - lastPan.x) / area.width), dy = Float((at.y - lastPan.y) / area.height)
            lastPan = at
            try? session.sendScroll(x: x, y: y, dx: dx, dy: dy, tUs: t, end: false)
        case .ended, .cancelled, .failed:
            try? session.sendScroll(x: x, y: y, dx: 0, dy: 0, tUs: t, end: true)
        default:
            break
        }
    }

    @objc private func pinch(_ g: UIPinchGestureRecognizer) {
        guard g.numberOfTouches >= 2 || g.state == .ended || g.state == .cancelled else { return }
        let phase: FingerPhase
        switch g.state {
        case .began: phase = .down
        case .changed: phase = .move
        case .ended: phase = .up
        default: phase = .cancel
        }
        var fingers: [Finger] = []
        for i in 0..<min(g.numberOfTouches, 2) {
            let p = g.location(ofTouch: i, in: view)
            fingers.append(Finger(id: UInt8(i), x: normalised(p.x, area.minX, area.width),
                                  y: normalised(p.y, area.minY, area.height), phase: phase))
        }
        if fingers.isEmpty, let last = lastFingers {
            fingers = last.map { Finger(id: $0.id, x: $0.x, y: $0.y, phase: phase) }
        }
        lastFingers = phase == .move || phase == .down ? fingers : nil
        if !fingers.isEmpty { try? session.sendTouch(fingers: fingers) }
    }

    private var lastFingers: [Finger]?
}
