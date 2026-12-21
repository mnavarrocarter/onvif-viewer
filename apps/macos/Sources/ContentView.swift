import SwiftUI

/// The empty main window. Camera features arrive in later changes; for now it
/// only reports that the core library is linked and compatible.
struct ContentView: View {
    var body: some View {
        VStack {
            Spacer()
            if CoreInfo.abiMatches {
                Text("Core \(CoreInfo.version) (ABI \(CoreInfo.abiVersion))")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            } else {
                Text("The core library does not match this app (ABI \(CoreInfo.abiVersion), expected \(CoreInfo.headerAbiVersion)).")
                    .foregroundStyle(.red)
            }
        }
        .padding()
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }
}
