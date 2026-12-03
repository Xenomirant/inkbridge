import Foundation

/// A computer this iPad has paired with.
struct PairedHost: Codable, Equatable, Identifiable {
    /// The pairing code (addresses, fingerprint, secret) used to reconnect.
    var code: String
    var name: String
    /// The computer's certificate fingerprint: its identity in the list.
    var fingerprint: String
    var lastUsed: Date
    var id: String { fingerprint }
}

/// What the app keeps between runs: this iPad's identity (its certificate
/// and key, which the computer pins) and the paired computers. Files in
/// Application Support, protected until the iPad is first unlocked.
@MainActor
final class Store {
    /// A pairing not used for this long is forgotten (as on Android).
    static let expiry: TimeInterval = 90 * 24 * 60 * 60

    private let dir: URL

    init() {
        let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
        dir = base.appendingPathComponent("Inkbridge", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    }

    private var identityURL: URL { dir.appendingPathComponent("identity.json") }
    private var hostsURL: URL { dir.appendingPathComponent("hosts.json") }

    private struct StoredIdentity: Codable {
        var cert: Data
        var key: Data
    }

    /// This iPad's identity, created on first use.
    func identity() throws -> DeviceIdentity {
        if let data = try? Data(contentsOf: identityURL),
           let stored = try? JSONDecoder().decode(StoredIdentity.self, from: data) {
            return DeviceIdentity(certDer: stored.cert, keyDer: stored.key)
        }
        let fresh = try generateIdentity()
        let data = try JSONEncoder().encode(StoredIdentity(cert: fresh.certDer, key: fresh.keyDer))
        try data.write(to: identityURL, options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
        return fresh
    }

    /// Paired computers, most recently used first; expired ones dropped.
    func hosts(now: Date = Date()) -> [PairedHost] {
        guard let data = try? Data(contentsOf: hostsURL),
              let stored = try? JSONDecoder().decode([PairedHost].self, from: data) else { return [] }
        let current = stored
            .filter { now.timeIntervalSince($0.lastUsed) < Store.expiry }
            .sorted { $0.lastUsed > $1.lastUsed }
        if current != stored { save(current) }
        return current
    }

    /// Adds or refreshes a computer after a successful connection.
    func remember(code: String, name: String) {
        guard let fingerprint = try? parsePairingCode(code: code).hostFingerprint else { return }
        var list = hosts().filter { $0.fingerprint != fingerprint }
        list.insert(PairedHost(code: code, name: name, fingerprint: fingerprint, lastUsed: Date()), at: 0)
        save(list)
    }

    func forget(_ host: PairedHost) {
        save(hosts().filter { $0.fingerprint != host.fingerprint })
    }

    private func save(_ hosts: [PairedHost]) {
        if let data = try? JSONEncoder().encode(hosts) {
            try? data.write(to: hostsURL, options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
        }
    }
}
