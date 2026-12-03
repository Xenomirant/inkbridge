import SwiftUI

@main
struct InkbridgeApp: App {
    @StateObject private var model = AppModel()

    var body: some Scene {
        WindowGroup {
            RootView()
                .environmentObject(model)
                // inkbridge:pair?… links from the Camera app's QR reader.
                .onOpenURL { url in model.pair(code: url.absoluteString) }
        }
    }
}

struct RootView: View {
    @EnvironmentObject var model: AppModel
    @Environment(\.scenePhase) private var phase

    var body: some View {
        Group {
            if let session = model.session {
                PadView(session: session)
                    .ignoresSafeArea()
                    // A reconnect brings a new session: a new pad for it.
                    .id(ObjectIdentifier(session))
                    // The whole screen is the pad: no clock, no home bar.
                    .statusBarHidden(true)
                    .persistentSystemOverlays(.hidden)
            } else {
                HomeView()
            }
        }
        .preferredColorScheme(.dark)
        .onChange(of: phase) { _, now in
            // Only a foreground app can take a USB session.
            if now == .active { model.watchUsb() } else { model.stopWatching() }
        }
    }
}
