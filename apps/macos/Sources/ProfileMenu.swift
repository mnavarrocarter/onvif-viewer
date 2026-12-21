import SwiftUI

/// The profile menu of a surface: a popover with one row per profile, a `✓` on the
/// current one, or `No profiles available` (docs/ui-spec/feed-window.md, "Profile menu
/// and profile changes"). A tile's menu has a heading, an explanation and a last
/// entry, `Open in Window`.
struct ProfileMenuButton: View {
    let profiles: [CameraProfile]
    /// The token marked with a `✓`.
    let current: String?
    let tooltip: String
    var heading: String?
    var explanation: String?
    var openInWindow: (() -> Void)?
    let select: (String) -> Void
    @Binding var isOpen: Bool

    var body: some View {
        Button { isOpen.toggle() } label: { Image(systemName: "film.stack") }
            .help(tooltip)
            .accessibilityLabel(tooltip)
            .popover(isPresented: $isOpen, arrowEdge: .top) { content }
    }

    private var content: some View {
        VStack(alignment: .leading, spacing: 4) {
            if let heading { Text(heading).font(.headline) }
            if let explanation {
                Text(explanation)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                    .frame(maxWidth: 240, alignment: .leading)
                    .padding(.bottom, 4)
            }
            if profiles.isEmpty {
                Text("No profiles available").foregroundStyle(.secondary)
            }
            ForEach(profiles, id: \.token) { profile in
                Button {
                    isOpen = false
                    // Choosing the profile already shown does nothing.
                    if profile.token != current { select(profile.token) }
                } label: {
                    HStack {
                        Text(profile.name)
                        Spacer(minLength: 16)
                        if profile.token == current { Text("✓") }
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityAddTraits(profile.token == current ? .isSelected : [])
            }
            if let openInWindow {
                Divider()
                Button {
                    isOpen = false
                    openInWindow()
                } label: {
                    Text("Open in Window").frame(maxWidth: .infinity, alignment: .leading).contentShape(Rectangle())
                }
                .buttonStyle(.plain)
            }
        }
        .padding(12)
        .frame(minWidth: 180)
    }
}
