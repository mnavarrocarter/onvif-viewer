import SwiftUI

/// The sidebar's rows: All Cameras, then one per camera in library order.
struct SidebarView: View {
    @ObservedObject var grid: GridModel
    let cameras: [Camera]
    let activateAll: () -> Void
    let activate: (Camera) -> Void

    enum Row: Hashable {
        case all
        case camera(UInt64)
    }

    private var selection: Binding<Row?> {
        Binding(
            get: {
                switch grid.page {
                case .grid: return .all
                case .expanded(let id): return .camera(id)
                }
            },
            set: { row in
                switch row {
                case .all: activateAll()
                case .camera(let id): if let camera = cameras.first(where: { $0.id == id }) { activate(camera) }
                case nil: break
                }
            })
    }

    var body: some View {
        List(selection: selection) {
            Label("All Cameras", systemImage: "square.grid.2x2")
                .tag(Row.all)
                .contentShape(Rectangle())
                .onTapGesture { activateAll() }
            ForEach(cameras) { camera in
                CameraRow(camera: camera, indicator: grid.indicator(for: camera))
                    .tag(Row.camera(camera.id))
                    .contentShape(Rectangle())
                    .onTapGesture { activate(camera) }
            }
        }
        .listStyle(.sidebar)
        .accessibilityLabel("Cameras")
    }
}

private struct CameraRow: View {
    let camera: Camera
    let indicator: StatusIndicator

    var body: some View {
        HStack(spacing: 8) {
            Text(CameraTitle.title(for: camera))
                .lineLimit(1)
                .truncationMode(.tail)
            Spacer(minLength: 4)
            Circle()
                .fill(indicator.color)
                .frame(width: 8, height: 8)
                .accessibilityLabel(indicator.label)
        }
        .help(CameraTitle.help(for: camera) ?? camera.name)
        .accessibilityElement(children: .combine)
    }
}
