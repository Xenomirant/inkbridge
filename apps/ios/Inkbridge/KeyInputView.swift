import UIKit

/// Types on the computer with the iPad's keyboard (on-screen or a Magic
/// Keyboard). Text goes as text (any language), Backspace and Return as
/// keys. A row above the keyboard has the keys it lacks; the modifiers on
/// it stay pressed for the next key, as on Android. Labels use the
/// computer's names for its keys (⌘ ⌃ ⌥ ⇧ on a Mac).
final class KeyInputView: UIView, UIKeyInput {
    private let session: Session
    private var modifiers = KeyModifiers(shift: false, ctrl: false, alt: false, meta: false)
    private var modifierButtons: [String: UIButton] = [:]

    var names = KeyNames(meta: "Win", ctrl: "Ctrl", alt: "Alt", shift: "Shift") {
        didSet {
            guard names != oldValue else { return }
            let labels = [("meta", names.meta), ("ctrl", names.ctrl), ("alt", names.alt), ("shift", names.shift)]
            for (role, label) in labels {
                modifierButtons[role]?.setTitle(label, for: .normal)
            }
        }
    }

    init(session: Session) {
        self.session = session
        super.init(frame: CGRect(x: 0, y: 0, width: 1, height: 1))
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError("not used") }

    override var canBecomeFirstResponder: Bool { true }

    // Plain text, as typed: no corrections, no smart punctuation.
    var autocorrectionType: UITextAutocorrectionType = .no
    var autocapitalizationType: UITextAutocapitalizationType = .none
    var spellCheckingType: UITextSpellCheckingType = .no
    var smartQuotesType: UITextSmartQuotesType = .no
    var smartDashesType: UITextSmartDashesType = .no
    var smartInsertDeleteType: UITextSmartInsertDeleteType = .no

    var hasText: Bool { true }

    func insertText(_ text: String) {
        if text == "\n" {
            press(.enter)
        } else if anyModifier, text.count == 1 {
            // A shortcut: the key with the modifiers held.
            press(.char(value: text.lowercased()))
        } else {
            try? session.typeText(text: text)
        }
    }

    func deleteBackward() { press(.backspace) }

    private var anyModifier: Bool { modifiers.shift || modifiers.ctrl || modifiers.alt || modifiers.meta }

    private func press(_ key: TabletKey) {
        try? session.pressKey(key: key, modifiers: modifiers)
        releaseModifiers()
    }

    private func releaseModifiers() {
        guard anyModifier else { return }
        modifiers = KeyModifiers(shift: false, ctrl: false, alt: false, meta: false)
        modifierButtons.values.forEach { $0.isSelected = false }
    }

    // MARK: The row of extra keys

    override var inputAccessoryView: UIView? { row }

    private lazy var row: UIView = {
        let stack = UIStackView()
        stack.axis = .horizontal
        stack.spacing = 6
        stack.distribution = .fillProportionally
        func key(_ title: String, _ key: TabletKey) -> UIButton {
            button(title) { [weak self] _ in self?.press(key) }
        }
        func modifier(_ role: String, _ title: String, _ toggle: @escaping (inout KeyModifiers) -> Void) -> UIButton {
            let chip = button(title) { [weak self] pressed in
                guard let self else { return }
                toggle(&self.modifiers)
                pressed.isSelected.toggle()
            }
            modifierButtons[role] = chip
            return chip
        }
        // Tap: the key alone (Start; Spotlight on a Mac). The modifier
        // stays pressed for a shortcut when held.
        let meta = key(names.meta, .meta)
        meta.addGestureRecognizer(UILongPressGestureRecognizer(target: self, action: #selector(holdMeta(_:))))
        modifierButtons["meta"] = meta
        for item in [
            key("Esc", .escape), key("Tab", .tab), meta,
            modifier("ctrl", names.ctrl) { $0.ctrl.toggle() },
            modifier("alt", names.alt) { $0.alt.toggle() },
            modifier("shift", names.shift) { $0.shift.toggle() },
            key("←", .left), key("↑", .up), key("↓", .down), key("→", .right),
            key("Del", .delete), key("⏎", .enter),
            button("✕") { [weak self] _ in _ = self?.resignFirstResponder() }
        ] {
            stack.addArrangedSubview(item)
        }
        let container = UIInputView(frame: CGRect(x: 0, y: 0, width: 0, height: 48), inputViewStyle: .keyboard)
        stack.translatesAutoresizingMaskIntoConstraints = false
        container.addSubview(stack)
        NSLayoutConstraint.activate([
            stack.centerXAnchor.constraint(equalTo: container.centerXAnchor),
            stack.centerYAnchor.constraint(equalTo: container.centerYAnchor)
        ])
        return container
    }()

    @objc private func holdMeta(_ gesture: UILongPressGestureRecognizer) {
        guard gesture.state == .began else { return }
        modifiers.meta.toggle()
        modifierButtons["meta"]?.isSelected = modifiers.meta
    }

    private func button(_ title: String, _ action: @escaping (UIButton) -> Void) -> UIButton {
        var config = UIButton.Configuration.gray()
        config.title = title
        config.contentInsets = NSDirectionalEdgeInsets(top: 6, leading: 12, bottom: 6, trailing: 12)
        let control = UIButton(configuration: config)
        control.changesSelectionAsPrimaryAction = false
        control.addAction(UIAction { [weak control] _ in
            if let control { action(control) }
        }, for: .touchUpInside)
        return control
    }
}
