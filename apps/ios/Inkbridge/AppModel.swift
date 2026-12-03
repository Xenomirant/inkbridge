import Foundation
import UIKit

/// The app's state: paired computers, and the live session if any.
/// Blocking core calls (connecting, waiting for USB) run off the main
/// thread; results come back here.
@MainActor
final class AppModel: ObservableObject {
    @Published private(set) var hosts: [PairedHost] = []
    @Published var status = ""
    @Published private(set) var busy = false
    /// Set while the pad is shown.
    @Published private(set) var session: Session?

    private let store = Store()
    /// The code of the current session, to connect again if it drops.
    private var code: String?
    private var usbWatch: Task<Void, Never>?
    private var reconnecting: Task<Void, Never>?

    init() {
        refresh()
    }

    func refresh() {
        hosts = store.hosts()
        if !busy && session == nil {
            status = hosts.isEmpty ? "Start Inkbridge on your computer and scan its QR code." : ""
        }
    }

    // MARK: Pairing and connecting

    /// A scanned or pasted pairing code, or an `inkbridge:` link.
    func pair(code: String) {
        guard let info = try? parsePairingCode(code: code) else {
            status = "That isn't an Inkbridge pairing code."
            return
        }
        connect(code: code, pair: true, label: info.addresses.first ?? "the computer")
    }

    func connect(to host: PairedHost) {
        connect(code: host.code, pair: false, label: host.name)
    }

    func forget(_ host: PairedHost) {
        store.forget(host)
        refresh()
    }

    private func connect(code: String, pair: Bool, label: String) {
        guard !busy, session == nil else { return }
        busy = true
        status = pair ? "Pairing with \(label)…" : "Connecting to \(label)…"
        let name = Self.deviceName
        let screen = Self.screen()
        guard let identity = try? store.identity() else {
            fail("This iPad couldn't create its identity.")
            return
        }
        stopWatching()
        // Wi-Fi and the USB cable at once: the first to answer is used
        // (some Wi-Fi networks keep devices apart; a cable always works).
        let race = Race()
        Task.detached {
            let result = Result { try Session.connect(code: code, identity: identity, deviceName: name, pair: pair, screen: screen) }
            await self.finish(race, result, code: code)
        }
        Task.detached {
            let result = Result {
                try Session.acceptUsbmux(code: code, identity: identity, deviceName: name, pair: pair, timeoutMs: 8000, screen: screen)
            }
            await self.finish(race, result, code: code)
        }
    }

    /// Two attempts at one connection: the first success wins; a failure
    /// counts only once both have failed.
    private final class Race {
        var done = false
        var failures = 0
    }

    private func finish(_ race: Race, _ result: Result<Session, Error>, code: String) {
        switch result {
        case .success(let s):
            if race.done {
                Task.detached { s.disconnect() }
                return
            }
            race.done = true
            busy = false
            connected(s, code: code)
        case .failure(let e):
            race.failures += 1
            if race.failures == 2 && !race.done {
                race.done = true
                busy = false
                fail(Self.describe(e))
                watchUsb()
            }
        }
    }

    private func connected(_ session: Session, code: String) {
        stopWatching()
        store.remember(code: code, name: session.host().name)
        self.code = code
        self.session = session
        status = ""
        refresh()
        preferUsb()
    }

    private var upgrade: Task<Void, Never>?

    /// On Wi-Fi, keep listening for the USB cable: the computer dials an
    /// iPad on the cable, and the session moves there (steadier, and no
    /// Wi-Fi jitter). The computer ends the Wi-Fi session when the new one
    /// starts.
    private func preferUsb() {
        upgrade?.cancel()
        guard let current = session, !current.host().usb, let code,
              let identity = try? store.identity() else { return }
        let name = Self.deviceName
        let screen = Self.screen()
        upgrade = Task.detached {
            while !Task.isCancelled {
                guard let usb = try? Session.acceptUsbmux(code: code, identity: identity, deviceName: name, pair: false, timeoutMs: 2000, screen: screen) else {
                    if await MainActor.run(body: { self.session !== current }) { return }
                    continue
                }
                await MainActor.run {
                    self.upgrade = nil
                    if self.session === current {
                        self.session = usb
                        Task.detached { current.disconnect() }
                    } else {
                        Task.detached { usb.disconnect() }
                    }
                }
                return
            }
        }
    }

    private func fail(_ message: String) {
        busy = false
        status = message
        refresh()
        status = message
    }

    /// Back to the home screen; the session ends.
    func leave() {
        reconnecting?.cancel()
        reconnecting = nil
        upgrade?.cancel()
        upgrade = nil
        if let s = session {
            Task.detached { s.disconnect() }
        }
        session = nil
        code = nil
        refresh()
        watchUsb()
    }

    /// The connection dropped: keep trying to get it back while the app
    /// is in front, over USB or Wi-Fi, whichever comes first.
    func connectionLost() {
        guard let code, let old = session, reconnecting == nil else { return }
        status = "Connection lost, reconnecting…"
        let identity = try? store.identity()
        let name = Self.deviceName
        let screen = Self.screen()
        reconnecting = Task.detached {
            while !Task.isCancelled {
                if let identity,
                   let fresh = (try? Session.acceptUsbmux(code: code, identity: identity, deviceName: name, pair: false, timeoutMs: 1000, screen: screen))
                    ?? (try? Session.connect(code: code, identity: identity, deviceName: name, pair: false, screen: screen)) {
                    await MainActor.run {
                        self.reconnecting = nil
                        if self.session === old {
                            old.disconnect()
                            self.session = fresh
                            self.status = ""
                            self.preferUsb()
                        } else {
                            fresh.disconnect()
                        }
                    }
                    return
                }
                try? await Task.sleep(for: .seconds(1))
            }
        }
    }

    // MARK: USB

    /// While the home screen shows, waits for a paired computer to dial in
    /// over the USB cable (usbmuxd), taking turns between them.
    func watchUsb() {
        guard usbWatch == nil, session == nil, !hosts.isEmpty,
              let identity = try? store.identity() else { return }
        let codes = hosts.map(\.code)
        let name = Self.deviceName
        let screen = Self.screen()
        usbWatch = Task.detached {
            var turn = 0
            while !Task.isCancelled {
                let code = codes[turn % codes.count]
                turn += 1
                guard let s = try? Session.acceptUsbmux(code: code, identity: identity, deviceName: name, pair: false, timeoutMs: 2000, screen: screen) else {
                    continue
                }
                await MainActor.run {
                    self.usbWatch = nil
                    if self.session == nil && !self.busy {
                        self.connected(s, code: code)
                    } else {
                        s.disconnect()
                    }
                }
                return
            }
        }
    }

    func stopWatching() {
        usbWatch?.cancel()
        usbWatch = nil
    }

    // MARK: This iPad

    nonisolated static var deviceName: String {
        MainActor.assumeIsolated { UIDevice.current.name }
    }

    /// The screen in pixels. The decoder limit is left to the computer
    /// (0): iPad hardware decoders take more than any iPad screen.
    nonisolated static func screen() -> ClientScreen {
        let bounds = MainActor.assumeIsolated { UIScreen.main.nativeBounds }
        return ClientScreen(width: UInt32(bounds.width), height: UInt32(bounds.height), decodeLong: 0, decodeShort: 0)
    }

    nonisolated static func describe(_ error: Error) -> String {
        if let e = error as? InkbridgeError {
            return "\(e)"
        }
        return "Connection failed: \(error.localizedDescription)"
    }
}
