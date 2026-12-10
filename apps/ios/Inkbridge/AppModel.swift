import Foundation
import UIKit

/// The app's state: paired computers, and the live session if any. The
/// core's `Client` does the work (identity, pairing list, connecting by any
/// link, reconnecting, moving onto the USB cable); blocking calls run off
/// the main thread and their results come back here.
@MainActor
final class AppModel: ObservableObject {
    @Published private(set) var hosts: [PairedHost] = []
    @Published var status = ""
    @Published private(set) var busy = false
    /// Set while the pad is shown.
    @Published private(set) var session: Session?

    /// The core's client: paired computers and the app's settings.
    let client: Client?
    private var usbWatch: Task<Void, Never>?
    private var keeper: Task<Void, Never>?
    /// Whether the app is in the foreground (`setActive(_:)`): only then
    /// does it wait for the USB cable.
    private var active = false
    /// The connection being made from the home screen (Cancel stops it).
    private var connecting: Attempt?
    /// The keeper's reconnecting (leaving the pad stops it).
    private var reconnecting: Attempt?

    init() {
        CoreLog.start()
        client = try? Client(dataDir: Self.dataDir.path, deviceName: Self.deviceName)
        if let client { Self.importOldData(into: client) }
        refresh()
    }

    func refresh() {
        hosts = client?.pairedHosts() ?? []
        status = HomeLine.refreshed(status, paired: !hosts.isEmpty, idle: !busy && session == nil)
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
        try? client?.forget(fingerprint: host.fingerprint)
        refresh()
    }

    private func connect(code: String, pair: Bool, label: String) {
        guard let client, !busy, session == nil else { return }
        busy = true
        status = HomeLine.connecting(to: label, pairing: pair)
        stopWatching()
        let screen = Self.screen()
        let attempt = Attempt()
        connecting = attempt
        showTabletCode(of: attempt, under: status)
        Task.detached {
            // Wi-Fi and the USB cable at once; the first to answer is used.
            let result = Result { try client.connect(code: code, pair: pair, screen: screen, attempt: attempt) }
            await MainActor.run {
                // Cancelled: the home screen has moved on.
                guard self.connecting === attempt else {
                    if case .success(let session) = result { Task.detached { session.disconnect() } }
                    return
                }
                self.connecting = nil
                self.busy = false
                switch result {
                case .success(let session): self.show(session)
                case .failure(let error):
                    self.status = Self.describe(error)
                    self.watchUsb()
                }
            }
        }
    }

    /// While `attempt` is the home screen's connection: once the core has a
    /// tablet code (the computer doesn't answer), shows it under `line` for
    /// the user to type on the computer.
    private func showTabletCode(of attempt: Attempt, under line: String) {
        Task { @MainActor in
            while self.connecting === attempt {
                if let code = attempt.tabletCode() {
                    self.status = line + "\n\n" + HomeLine.tabletCode(code)
                    return
                }
                try? await Task.sleep(for: .milliseconds(500))
            }
        }
    }

    /// Cancel while connecting: the core stops trying, and the home screen
    /// is ready again.
    func cancelConnecting() {
        guard let attempt = connecting else { return }
        attempt.cancel()
        connecting = nil
        busy = false
        status = ""
        refresh()
        watchUsb()
    }

    private func show(_ session: Session) {
        stopWatching()
        self.session = session
        status = ""
        refresh()
        keepGoing()
    }

    /// While the pad shows: reconnect if the session drops, and move it
    /// onto the USB cable when the computer answers there. After another
    /// tablet took the computer over, back to the home screen without
    /// reconnecting: taking it back is the user's tap.
    private func keepGoing() {
        keeper?.cancel()
        reconnecting?.cancel()
        guard let client else { return }
        let screen = Self.screen()
        let attempt = Attempt()
        reconnecting = attempt
        keeper = Task.detached {
            while !Task.isCancelled {
                guard let current = await MainActor.run(body: { self.session }) else { return }
                // The core words the home screen's line ("Pad is using Studio now.").
                if let notice = current.takenOverNotice() {
                    await MainActor.run {
                        if self.session === current { self.leave(saying: notice, onPurpose: false) }
                    }
                    return
                }
                guard let better = client.betterSession(
                    current: current, screen: screen, timeoutMs: 1500, attempt: attempt
                ) else {
                    continue
                }
                await MainActor.run {
                    if self.session === current {
                        self.session = better
                        self.status = ""
                        Task.detached { current.disconnect() }
                    } else {
                        Task.detached { better.disconnect() }
                    }
                }
            }
        }
    }

    /// Back to the home screen, which shows `notice`; the session ends, and
    /// so does any reconnecting (the pad's Cancel). Runs on the main actor,
    /// also when the keeper calls it while the app is in the background:
    /// then the USB wait starts only once the app is back in the foreground
    /// (`setActive(_:)`).
    ///
    /// Left `onPurpose` (the pad's Computers or Cancel), the computer on the
    /// cable doesn't open the pad again until the user taps it
    /// (`Client.pauseCable`). A take-over is not on purpose: the cable gets
    /// the computer back once it is free.
    func leave(saying notice: String = "", onPurpose: Bool = true) {
        if onPurpose { client?.pauseCable() }
        keeper?.cancel()
        keeper = nil
        reconnecting?.cancel()
        reconnecting = nil
        if let session {
            Task.detached { session.disconnect() }
        }
        session = nil
        status = HomeLine.afterLeaving(notice: notice, cablePaused: client?.cablePaused() == true)
        refresh()
        watchUsb()
    }

    // MARK: USB

    /// The scene came to the foreground (`true`) or left it: only a
    /// foreground app can take a USB session.
    func setActive(_ now: Bool) {
        active = now
        if now { watchUsb() } else { stopWatching() }
    }

    /// While the home screen shows in the foreground, waits for a paired
    /// computer to connect over the USB cable (it dials the iPad through
    /// usbmuxd).
    func watchUsb() {
        guard let client, active, usbWatch == nil, session == nil, !hosts.isEmpty else { return }
        let screen = Self.screen()
        usbWatch = Task.detached {
            while !Task.isCancelled {
                guard let found = client.waitUsb(screen: screen, timeoutMs: 2000) else { continue }
                await MainActor.run {
                    self.usbWatch = nil
                    if self.session == nil && !self.busy {
                        self.show(found)
                    } else {
                        found.disconnect()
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

    private static var dataDir: URL {
        FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("Inkbridge", isDirectory: true)
    }

    nonisolated static var deviceName: String {
        MainActor.assumeIsolated { UIDevice.current.name }
    }

    /// The screen in pixels. The decoder limit is left to the computer
    /// (0): iPad hardware decoders take more than any iPad screen.
    nonisolated static func screen() -> ClientScreen {
        let bounds = MainActor.assumeIsolated { UIScreen.main.nativeBounds }
        return ClientScreen(width: UInt32(bounds.width), height: UInt32(bounds.height), decodeLong: 0, decodeShort: 0)
    }

    /// The core's errors carry a sentence for the user (its own
    /// description would print the case and its field).
    nonisolated static func describe(_ error: Error) -> String {
        guard let known = error as? InkbridgeError else {
            return "Connection failed: \(error.localizedDescription)"
        }
        switch known {
        case .InvalidCode(let message), .Unreachable(let message), .Rejected(let message),
             .Busy(let message), .Incompatible(let message), .Transport(let message),
             .Storage(let message), .Cancelled(let message):
            return message
        }
    }

    /// Versions before the core kept the data hold the identity and paired
    /// computers in their own files: hand them to the core once, so the
    /// computer still knows this iPad.
    private static func importOldData(into client: Client) {
        let identityURL = dataDir.appendingPathComponent("identity.json")
        let hostsURL = dataDir.appendingPathComponent("hosts.json")
        struct OldIdentity: Codable { var cert: Data; var key: Data }
        struct OldHost: Codable { var code: String; var name: String; var lastUsed: Date }
        if let data = try? Data(contentsOf: identityURL),
           let old = try? JSONDecoder().decode(OldIdentity.self, from: data),
           (try? client.importIdentity(identity: DeviceIdentity(certDer: old.cert, keyDer: old.key))) != nil {
            try? FileManager.default.removeItem(at: identityURL)
        }
        if let data = try? Data(contentsOf: hostsURL),
           let old = try? JSONDecoder().decode([OldHost].self, from: data) {
            for host in old {
                let lastUsedMs = UInt64(host.lastUsed.timeIntervalSince1970 * 1000)
                try? client.importHost(code: host.code, name: host.name, lastUsedMs: lastUsedMs)
            }
            try? FileManager.default.removeItem(at: hostsURL)
        }
    }
}
