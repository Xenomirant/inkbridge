// Prints every key-down event this process receives, one per line:
// "<key code> <modifiers> <characters>", and every scroll as
// "scroll <modifiers> <vertical delta>", and every change of the held
// modifiers as "flags <modifiers>". Used by the ignored tests
// `macos::tests::keys_reach_an_app` and `pinch_reaches_an_app_as_ctrl_scroll`,
// which post events to this process only.
import AppKit

final class Receiver: NSApplication {
    override func sendEvent(_ event: NSEvent) {
        let flags = event.modifierFlags
        var mods = ""
        if flags.contains(.control) { mods += "ctrl+" }
        if flags.contains(.option) { mods += "alt+" }
        if flags.contains(.shift) { mods += "shift+" }
        if flags.contains(.command) { mods += "cmd+" }
        if mods.isEmpty { mods = "-" }
        if event.type == .keyDown {
            print("\(event.keyCode) \(mods) \(event.characters ?? "")")
            fflush(stdout)
        } else if event.type == .flagsChanged {
            print("flags \(mods)")
            fflush(stdout)
        } else if event.type == .scrollWheel {
            print("scroll \(mods) \(event.scrollingDeltaY)")
            fflush(stdout)
        }
        super.sendEvent(event)
    }
}

let app = Receiver.shared
app.setActivationPolicy(.accessory)
let seconds = Double(CommandLine.arguments.dropFirst().first ?? "5") ?? 5
DispatchQueue.main.asyncAfter(deadline: .now() + seconds) { exit(0) }
DispatchQueue.main.async { print("ready"); fflush(stdout) }
app.run()
