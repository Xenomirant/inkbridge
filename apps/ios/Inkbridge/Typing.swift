import Foundation

/// What text typed on the iPad's keyboard becomes on the computer
/// (`KeyInputView`). Pure, so it is tested.
enum Typing: Equatable {
    /// A key, pressed with the modifiers held on the row above the keyboard.
    case key(TabletKey)
    /// Text as text (any language).
    case text(String)

    /// Return is the Enter key. With a modifier held, one character is a
    /// shortcut: its key in lower case. Anything else goes as text.
    static func from(_ typed: String, modifiers: KeyModifiers) -> Typing {
        if typed == "\n" { return .key(.enter) }
        if anyHeld(modifiers), typed.count == 1 { return .key(.char(value: typed.lowercased())) }
        return .text(typed)
    }

    /// Whether any modifier is held.
    static func anyHeld(_ modifiers: KeyModifiers) -> Bool {
        modifiers.shift || modifiers.ctrl || modifiers.alt || modifiers.meta
    }
}
