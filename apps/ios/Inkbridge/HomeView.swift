import SwiftUI

/// Paired computers, pairing, and the status of a connection attempt.
struct HomeView: View {
    @EnvironmentObject var model: AppModel
    @State private var scanning = false
    @State private var pasting = false
    @State private var pasted = ""

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                Text("Inkbridge").font(.largeTitle.bold())
                Text("Draw on your computer with this iPad and Apple Pencil.")
                    .foregroundStyle(.secondary)
                if !model.status.isEmpty || model.busy {
                    HStack(spacing: 12) {
                        if model.busy { ProgressView() }
                        Text(model.status).foregroundStyle(.tint)
                        if model.busy {
                            Spacer()
                            Button("Cancel", role: .cancel) { model.cancelConnecting() }
                                .buttonStyle(.bordered)
                        }
                    }
                }
                ForEach(model.hosts, id: \.fingerprint) { host in
                    Button { model.connect(to: host) } label: {
                        VStack(alignment: .leading, spacing: 4) {
                            Text(host.name).font(.title3.weight(.semibold))
                            Text("Used \(Self.ago(host.lastUsedMs)) · tap to connect")
                                .font(.footnote).foregroundStyle(.secondary)
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding()
                        .background(.quaternary, in: RoundedRectangle(cornerRadius: 16))
                    }
                    .buttonStyle(.plain)
                    .disabled(model.busy)
                    .contextMenu {
                        Button("Forget \(host.name)", role: .destructive) { model.forget(host) }
                    }
                }
                Button { scanning = true } label: {
                    Text("Pair with a computer").font(.headline).frame(maxWidth: .infinity).padding()
                }
                .buttonStyle(.borderedProminent)
                .disabled(model.busy)
                Button("Paste a pairing code") { pasting = true }
                    .frame(maxWidth: .infinity)
                Text("With a USB cable, a paired computer connects by itself.")
                    .font(.footnote).foregroundStyle(.secondary).frame(maxWidth: .infinity)
                Text("Core \(coreVersion())").font(.caption2).foregroundStyle(.tertiary).frame(maxWidth: .infinity)
            }
            .padding(32)
            .frame(maxWidth: 560)
            .frame(maxWidth: .infinity)
        }
        .sheet(isPresented: $scanning) {
            ZStack {
                ScannerView { code in
                    scanning = false
                    model.pair(code: code)
                }
                Viewfinder()
            }
            .ignoresSafeArea()
        }
        .alert("Pairing code", isPresented: $pasting) {
            TextField("inkbridge:pair?…", text: $pasted)
            Button("Pair") { model.pair(code: pasted.trimmingCharacters(in: .whitespacesAndNewlines)) }
            Button("Cancel", role: .cancel) {}
        }
        .onAppear { model.refresh(); model.watchUsb() }
    }

    /// "2 days ago" for a time in milliseconds since 1970.
    private static func ago(_ milliseconds: UInt64) -> String {
        Date(timeIntervalSince1970: Double(milliseconds) / 1000).formatted(.relative(presentation: .named))
    }
}
