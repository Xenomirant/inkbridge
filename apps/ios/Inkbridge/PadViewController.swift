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
/// - Where the computer takes real touch and no pen was near for a second,
///   fingers touch it directly ("Touch" button, on by default).
///   Otherwise two fingers scroll; pinching sends the fingers, which the
///   computer turns into its own zoom where it can.
/// - The picture keeps the computer's aspect; pen positions are relative to
///   it, as on Android.
final class PadViewController: UIViewController {
    private let session: Session
    private weak var model: AppModel?
    private let video: VideoRenderer
    private let toolbar = UIStackView()
    private let statusLabel = UILabel()
    private let screenButton = UIButton(type: .system)
    private let keysButton = UIButton(type: .system)
    private lazy var keyInput = KeyInputView(session: session)
    /// The stroke drawn on the iPad at once, until the computer's arrives.
    private lazy var ink = InkView(trail: InkTrail(session: session, enabled: model?.client?.inkPreview() ?? true))
    private let inkButton = UIButton(type: .system)
    /// Over the pad while the connection is lost: which computer the app
    /// tries again, and Cancel.
    private let reconnectPanel = UIStackView()
    private let reconnectLabel = UILabel()
    private var touchButton = UIButton(type: .system)

    /// Pen and fingers, handled by the core like on every client.
    private lazy var input = PenInput(session: session)
    /// The part of the view the computer's picture fills (view points).
    private var area = CGRect.zero
    private var lastViewport = CGSize.zero
    private var ticker: Timer?
    private var detailed = false

    /// Whether the Pencil touches the screen (for local ink).
    private var inContact = false
    /// Fingers on the screen, with the ids the core sees.
    private var fingers: [ObjectIdentifier: (id: UInt32, touch: UITouch)] = [:]
    private var nextFingerId: UInt32 = 0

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
        setUpReconnectPanel()
        view.addSubview(keyInput)
        input.setFingerTouch(on: model?.client?.fingerTouch() ?? true)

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

    /// The picture where the core puts it (the computer's region,
    /// aspect-fitted and centred); pen positions are relative to it.
    private func layoutArea() {
        let bounds = view.bounds
        // About 5.2 points per millimetre on iPads (132 points per inch).
        input.setView(width: Float(bounds.width), height: Float(bounds.height), unitsPerMm: 5.2)
        let active = input.area()
        let rect = CGRect(
            x: CGFloat(active.x), y: CGFloat(active.y), width: CGFloat(active.width), height: CGFloat(active.height)
        )
        guard rect != area else { return }
        area = rect
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        video.layer.frame = area
        CATransaction.commit()
        ink.frame = view.bounds
    }

    // MARK: Apple Pencil and fingers

    override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent?) {
        handle(touches, event, ended: false)
    }

    override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent?) {
        handle(touches, event, ended: false)
    }

    override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent?) {
        handle(touches, event, ended: true)
    }

    /// Only the given touches are cancelled (a rejected palm, for example):
    /// those fingers are cancelled in the core, without a click; the others
    /// go on.
    override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent?) {
        handle(touches, event, ended: true, cancelled: true)
    }

    private func handle(_ touches: Set<UITouch>, _ event: UIEvent?, ended: Bool, cancelled: Bool = false) {
        if let pencil = touches.first(where: { $0.type == .pencil }) {
            self.pencil(pencil, event, ended: ended)
        }
        let direct = touches.filter { $0.type == .direct }
        guard !direct.isEmpty else { return }
        let now = Self.now()
        for touch in direct {
            let key = ObjectIdentifier(touch)
            if ended {
                let finger = fingers.removeValue(forKey: key)
                if cancelled, let finger { input.fingerCancelled(id: finger.id, tUs: now) }
            } else if fingers[key] == nil {
                fingers[key] = (nextFingerId, touch)
                nextFingerId &+= 1
            }
        }
        let touching = fingers.values.map { finger -> RawFinger in
            let point = finger.touch.location(in: view)
            return RawFinger(id: finger.id, x: Float(point.x), y: Float(point.y))
        }
        input.fingers(touching: touching, tUs: now)
    }

    /// Every coalesced touch (240 Hz on Pencil 2 and Pro) goes to the core.
    private func pencil(_ touch: UITouch, _ event: UIEvent?, ended: Bool) {
        let all = event?.coalescedTouches(for: touch) ?? [touch]
        var events = all.map { raw($0, contact: .contact) }
        if ended, let last = events.popLast() {
            events.append(RawPen(tUs: last.tUs, x: last.x, y: last.y, pressure: 0, tilt: last.tilt,
                                 rotation: last.rotation, contact: .hover, eraser: false, barrelButton: false))
        }
        input.pen(events: events)
        // Lifted: a Pencil with hover reports it within the core's grace; otherwise it is away.
        if ended { input.penAway() }
        drawInk(all, event, touch: touch, ended: ended)
        inContact = !ended
    }

    private func raw(_ touch: UITouch, contact: PenContact) -> RawPen {
        let point = touch.preciseLocation(in: view)
        var roll: Float = 0
        if #available(iOS 17.5, *) {
            roll = Float(touch.rollAngle * 180 / .pi)
        }
        return RawPen(
            tUs: UInt64(touch.timestamp * 1_000_000), x: Float(point.x), y: Float(point.y),
            pressure: Self.pressure(touch),
            tilt: .altitudeAzimuth(altitude: Float(touch.altitudeAngle), azimuth: Float(touch.azimuthAngle(in: view))),
            rotation: roll, contact: contact, eraser: false, barrelButton: false
        )
    }

    /// Local ink for this batch of touches, with iPadOS's prediction of
    /// where the pen goes next.
    private func drawInk(_ touches: [UITouch], _ event: UIEvent?, touch: UITouch, ended: Bool) {
        guard session.hasVideo(), let first = touches.first else { return }
        if !inContact && !ended {
            ink.begin(at: first.preciseLocation(in: ink))
        }
        guard !ended else {
            ink.end()
            return
        }
        for sample in touches {
            ink.add(sample.preciseLocation(in: ink), pressure: CGFloat(Self.pressure(sample)))
        }
        let predicted = event?.predictedTouches(for: touch) ?? []
        ink.predict(predicted.map { $0.preciseLocation(in: ink) },
                    pressure: CGFloat(touches.last.map(Self.pressure) ?? 0.5))
    }

    /// Pressure 0…1 (`PenMath.pressure`).
    static func pressure(_ touch: UITouch) -> Float {
        PenMath.pressure(force: touch.force, maximum: touch.maximumPossibleForce)
    }

    /// The pencil near the screen (iPads with hover): the pointer follows.
    @objc private func hover(_ recognizer: UIHoverGestureRecognizer) {
        guard recognizer.zOffset > 0, !inContact else {
            if recognizer.state == .ended || recognizer.state == .cancelled { input.penAway() }
            return
        }
        switch recognizer.state {
        case .began, .changed:
            let point = recognizer.location(in: view)
            input.pen(events: [RawPen(
                tUs: Self.now(), x: Float(point.x), y: Float(point.y), pressure: 0,
                tilt: .altitudeAzimuth(
                    altitude: Float(recognizer.altitudeAngle), azimuth: Float(recognizer.azimuthAngle(in: view))
                ),
                rotation: 0, contact: .hover, eraser: false, barrelButton: false
            )])
        case .ended, .cancelled:
            input.penAway()
        default:
            break
        }
    }

    private static func now() -> UInt64 {
        UInt64(ProcessInfo.processInfo.systemUptime * 1_000_000)
    }
}

// MARK: Status, displays, connection

extension PadViewController {
    private func tick() {
        guard session.isConnected() else {
            // The app's keeper reconnects and brings a new pad, unless
            // another tablet took the computer over.
            let reason = session.endReason()
            statusLabel.text = PadLine.ended(reason: reason)
            reconnectLabel.text = PadLine.reconnecting(to: session.host().name)
            reconnectPanel.isHidden = reason != nil
            return
        }
        reconnectPanel.isHidden = true
        let host = session.host()
        layoutArea() // follows the computer's region
        screenButton.isHidden = session.displays().count < 2
        keysButton.isHidden = !session.keyboardAvailable()
        touchButton.isHidden = !session.nativeTouch()
        let line = session.hasVideo()
            ? PadLine.status(host: host.name, usb: host.usb, latency: session.latency(), detailed: detailed)
            : PadLine.status(host: host.name, rttUs: session.rttUs())
        statusLabel.text = PadLine.status(line, penElsewhere: session.penElsewhere())
        keyInput.names = session.keyNames()
    }

    private func setUpToolbar() {
        func chip(_ title: String, _ action: @escaping () -> Void) -> UIButton {
            let button = UIButton(type: .system)
            button.setTitle(title, for: .normal)
            button.titleLabel?.font = .preferredFont(forTextStyle: .subheadline)
            button.addAction(UIAction { _ in action() }, for: .touchUpInside)
            return button
        }
        let back = chip("‹ Computers") { [weak self] in self?.model?.leave() }
        screenButton.setTitle("Screen", for: .normal)
        screenButton.showsMenuAsPrimaryAction = true
        screenButton.menu = UIMenu(children: [UIDeferredMenuElement.uncached { [weak self] done in
            done(self?.displayMenu() ?? [])
        }])
        // Local ink over the picture: the short grey trail behind the tip.
        inkButton.setTitle("Ink", for: .normal)
        inkButton.titleLabel?.font = .preferredFont(forTextStyle: .subheadline)
        inkButton.isHidden = !session.hasVideo()
        showInkChoice()
        inkButton.addAction(UIAction { [weak self] _ in self?.toggleInk() }, for: .touchUpInside)
        // One-finger touch while no pen is near: shown where the computer takes real touch.
        touchButton = chip("Touch") { [weak self] in self?.showTouchChoice(toggle: true) }
        touchButton.isHidden = !session.nativeTouch()
        showTouchChoice()
        keysButton.setTitle("Keys", for: .normal)
        keysButton.addAction(UIAction { [weak self] _ in self?.toggleKeyboard() }, for: .touchUpInside)
        statusLabel.font = .preferredFont(forTextStyle: .footnote)
        statusLabel.textColor = .secondaryLabel
        statusLabel.isUserInteractionEnabled = true
        statusLabel.addGestureRecognizer(UITapGestureRecognizer(target: self, action: #selector(toggleDetail)))
        for item in [back, inkButton, touchButton, screenButton, keysButton, statusLabel] as [UIView] {
            toolbar.addArrangedSubview(item)
        }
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
            toolbar.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 8)
        ])
    }

    private func setUpReconnectPanel() {
        reconnectLabel.font = .preferredFont(forTextStyle: .headline)
        reconnectLabel.textColor = .label
        reconnectLabel.numberOfLines = 0
        reconnectLabel.textAlignment = .center
        let spinner = UIActivityIndicatorView(style: .medium)
        spinner.startAnimating()
        var config = UIButton.Configuration.bordered()
        config.title = "Cancel"
        // Stops reconnecting and goes back to the computers.
        let cancel = UIButton(configuration: config, primaryAction: UIAction { [weak self] _ in self?.model?.leave() })
        for item in [spinner, reconnectLabel, cancel] as [UIView] {
            reconnectPanel.addArrangedSubview(item)
        }
        reconnectPanel.axis = .vertical
        reconnectPanel.alignment = .center
        reconnectPanel.spacing = 14
        reconnectPanel.layoutMargins = UIEdgeInsets(top: 20, left: 24, bottom: 20, right: 24)
        reconnectPanel.isLayoutMarginsRelativeArrangement = true
        reconnectPanel.backgroundColor = UIColor(white: 0.08, alpha: 0.85)
        reconnectPanel.layer.cornerRadius = 16
        reconnectPanel.isHidden = true
        reconnectPanel.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(reconnectPanel)
        NSLayoutConstraint.activate([
            reconnectPanel.centerXAnchor.constraint(equalTo: view.centerXAnchor),
            reconnectPanel.centerYAnchor.constraint(equalTo: view.centerYAnchor),
            reconnectPanel.widthAnchor.constraint(lessThanOrEqualTo: view.widthAnchor, multiplier: 0.8)
        ])
    }

    @objc private func toggleDetail() { detailed.toggle() }

    private func toggleInk() {
        guard let client = model?.client else { return }
        let enabled = !client.inkPreview()
        try? client.setInkPreview(on: enabled)
        ink.setEnabled(enabled)
        showInkChoice()
    }

    /// The Ink button is tinted while local ink is on (as Android's chips).
    private func showInkChoice() {
        let enabled = model?.client?.inkPreview() ?? true
        inkButton.tintColor = enabled ? view.tintColor : .secondaryLabel
    }

    /// Toggles one-finger touch if `toggle`; the Touch button is tinted while it is on.
    private func showTouchChoice(toggle: Bool = false) {
        guard let client = model?.client else { return }
        if toggle {
            try? client.setFingerTouch(on: !client.fingerTouch())
            input.setFingerTouch(on: client.fingerTouch()) // what was saved
        }
        let enabled = client.fingerTouch()
        touchButton.tintColor = enabled ? view.tintColor : .secondaryLabel
    }

    private func displayMenu() -> [UIMenuElement] {
        session.displays().enumerated().map { index, display in
            UIAction(title: PadLine.title(of: display), state: display.current ? .on : .off) { [weak self] _ in
                // The display shown too: the computer restarts a missing picture.
                guard let self else { return }
                try? self.session.selectDisplay(index: UInt32(index))
            }
        }
    }

    private func toggleKeyboard() {
        if keyInput.isFirstResponder { keyInput.resignFirstResponder() } else { keyInput.becomeFirstResponder() }
    }
}
