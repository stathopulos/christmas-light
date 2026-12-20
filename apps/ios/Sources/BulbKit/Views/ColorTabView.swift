import SwiftUI

struct ColorTabView: View {
    @ObservedObject var viewModel: BulbViewModel
    @Environment(\.dynamicTypeSize) private var typeSize

    var body: some View {
        VStack(spacing: 8) {
            if viewModel.selectedTab == .white {
                whites.padding(.bottom, 10)
                BulbSlider("Temperature", value: viewModel.selectedKelvin, in: 1800...6500, step: 50,
                           readout: String(format: "%.0f K", viewModel.selectedKelvin),
                           gradient: BulbTheme.whites.map(\.tint)) {
                    viewModel.setKelvin(UInt16($0))
                }
                BulbSlider("White LED", level: viewModel.whiteModeWhiteCh) { viewModel.setWhiteChannel($0) }
            } else {
                Palette(colors: viewModel.paletteSwatches, selected: solid) { index, color in
                    viewModel.selectSwatch(color, index: index)
                }
                .padding(.bottom, 8)
                let degrees = (viewModel.selectedHue * 360).rounded().truncatingRemainder(dividingBy: 360)
                BulbSlider("Hue", value: degrees, in: 0...359, readout: String(format: "%.0f°", degrees),
                           gradient: (0...6).map { Color(hue: Double($0) / 6, saturation: 1, brightness: 1) }) {
                    viewModel.setColorHS(hue: $0 / 360, saturation: viewModel.selectedSat)
                }
                let saturated = Color(hue: viewModel.selectedHue, saturation: 1, brightness: 1)
                BulbSlider("Saturation", level: UInt8((viewModel.selectedSat * 255).rounded()),
                           gradient: [.white, saturated]) {
                    viewModel.setColorHS(hue: viewModel.selectedHue, saturation: Double($0) / 255)
                }
                BulbSlider("White LED", level: viewModel.colorWhiteMix) { viewModel.setWhiteChannel($0) }
            }
        }
    }

    private var solid: Rgbw? {
        if case let .solid(color) = viewModel.state.mode { return color }
        return nil
    }

    private var whites: some View {
        let columns = Array(repeating: GridItem(.flexible(), spacing: 0), count: typeSize.isAccessibilitySize ? 3 : 5)
        return LazyVGrid(columns: columns, spacing: 12) {
            ForEach(BulbTheme.whites, id: \.kelvin) { white in
                let selected = white.kelvin == solid?.whiteTemperature
                Button {
                    BulbHaptics.tap()
                    viewModel.setKelvin(white.kelvin, debounced: false)
                } label: {
                    VStack(spacing: 10) {
                        Swatch(color: white.tint, selected: selected, size: 40)
                        Text(white.label)
                            .font(.footnote.weight(.medium))
                            .foregroundStyle(selected ? Color.white : BulbTheme.muted)
                            .minimumScaleFactor(0.8)
                    }
                    .frame(maxWidth: .infinity)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityValue("\(Int(white.kelvin)) kelvin")
                .accessibilityAddTraits(selected ? .isSelected : [])
            }
        }
        .padding(.horizontal, -6)
    }
}
