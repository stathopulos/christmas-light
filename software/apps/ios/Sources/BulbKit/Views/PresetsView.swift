import SwiftUI

struct PresetsView: View {
    @ObservedObject var viewModel: BulbViewModel
    @Environment(\.dismiss) private var dismiss
    @State private var saving = false

    var body: some View {
        HStack {
            Text(saving ? "Save to a slot" : "Choose a preset")
                .foregroundStyle(BulbTheme.muted)
            Spacer()
            Button(saving ? "Cancel" : "Save current") { saving.toggle() }
                .frame(minHeight: 44)
        }
        .font(.subheadline.weight(.medium))
        LazyVGrid(columns: [GridItem(.adaptive(minimum: 70), spacing: 10)], spacing: 10) {
            ForEach(viewModel.presets.indices, id: \.self) { index in
                let slot = viewModel.presets[index]
                let unknown = !slot.occupied && viewModel.activeTransportKind != .simulator
                let title = slot.occupied ? slot.mode.label(palette: viewModel.paletteSwatches) : (unknown ? "On bulb" : "Empty")
                let active = viewModel.state.activePreset == UInt8(index)
                Button {
                    if saving {
                        viewModel.savePreset(UInt8(index))
                    } else {
                        viewModel.recallPreset(UInt8(index))
                    }
                    dismiss()
                } label: {
                    VStack(spacing: 8) {
                        if slot.occupied {
                            Circle()
                                .fill(LinearGradient(colors: colors(slot.mode), startPoint: .leading, endPoint: .trailing))
                                .frame(width: 28, height: 28)
                        } else {
                            Image(systemName: saving ? "plus" : (unknown ? "star" : "circle.dashed"))
                                .frame(height: 28)
                                .foregroundStyle(BulbTheme.muted)
                        }
                        Text("\(index + 1)")
                    }
                    .frame(maxWidth: .infinity, minHeight: 84)
                }
                .buttonStyle(ControlButtonStyle(selected: active && !saving))
                .disabled(!saving && !slot.occupied && !unknown)
                .accessibilityLabel("\(saving ? "Save to" : "Preset") \(index + 1), \(title)")
                .accessibilityAddTraits(active ? .isSelected : [])
            }
        }
    }

    private func colors(_ mode: LightMode) -> [Color] {
        switch mode {
        case let .solid(color): return [color.previewColor]
        case let .builtin(pattern, _): return pattern.tileGradient
        case let .custom(.sequence(stops, len, _, _)): return stops.prefix(Int(len)).map(\.color.previewColor)
        case let .custom(.paint3x3(leds, _, _)): return leds.map(\.previewColor)
        case .unknown: return [.gray]
        }
    }
}
