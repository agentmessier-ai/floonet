import SwiftUI

@main
struct FloonetPanelApp: App {
    init() {
        _ = WakeRelay.shared
    }

    var body: some Scene {
        MenuBarExtra("Floonet", systemImage: "arrow.left.arrow.right") {
            ContentView()
        }
        .menuBarExtraStyle(.window)
    }
}
