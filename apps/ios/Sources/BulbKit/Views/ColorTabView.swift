import SwiftUI

struct ColorTabView: View {
    @ObservedObject var viewModel: BulbViewModel

    var body: some View {
        let white = viewModel.selectedTab == .white
        let color = white ? viewModel.whiteDraft : viewModel.solidDraft
        ColorEditor(title: LightMode.solid(color: color).label(palette: viewModel.paletteSwatches),
                    color: color, palette: viewModel.paletteSwatches,
                    whiteOnly: white, includeWhite: false) {
            viewModel.setSolidColor($0, debounced: $1)
        }
    }
}

/// One RGBW editor for solids, pattern endpoints, sequence steps and the LED brush.
/// Changing the input method alone never writes to the bulb.
struct ColorEditor: View {
    enum Mode: String { case palette = "Palette", hsv = "HSV", rgbw = "RGBW", white = "White" }
    let title: String
    let color: Rgbw
    let palette: [Rgbw]
    var whiteOnly = false
    var includeWhite = true
    let update: (Rgbw, Bool) -> Void

    @State private var mode = Mode.palette
    @State private var hex = ""
    @FocusState private var editingHex: Bool
    // Keep exact control values when RGB quantization loses a hue or saturation.
    @State private var edit: PickerHSV?
    @Environment(\.dynamicTypeSize) private var typeSize

    var body: some View {
        VStack(spacing: 10) {
            if !whiteOnly {
                HStack {
                    Chip(color: color, shape: Circle()).frame(width: 22, height: 22)
                    Text(title)
                    Spacer()
                    Text(color.driveHex).font(.footnote.monospaced()).foregroundStyle(BulbTheme.muted)
                }
                .font(.subheadline.weight(.medium))
                .frame(minHeight: 36)
                Options(values: includeWhite ? [.palette, .hsv, .rgbw, .white] : [.palette, .hsv, .rgbw],
                        selection: mode, title: \.rawValue) { mode = $0 }
            }
            switch whiteOnly ? Mode.white : mode {
            case .white: temperature
            case .palette:
                VStack(spacing: 8) {
                    Palette(colors: palette.prefix(12), selected: color) { _, c in update(c, false) }
                    Divider()
                    Palette(colors: palette.dropFirst(12), selected: color) { _, c in update(c, false) }
                        .accessibilityElement(children: .contain)
                        .accessibilityLabel("Pastels")
                }
                .tray(cornerRadius: 18, padding: 10)
                .padding(.vertical, 4)
            case .rgbw: channels
            case .hsv: wheel
            }
            channel("White LED", \.w, BulbTheme.accent, raw: mode == .rgbw && !whiteOnly)
        }
        .onChange(of: color, initial: true) { _, next in
            hex = next.driveHex
            if let edit, BulbCoreBridge.pickerColor(edit, white: next.w) != next { self.edit = nil }
        }
        .onChange(of: title) { _, _ in hex = color.driveHex }
    }

    private func channel(_ label: String, _ key: WritableKeyPath<Rgbw, UInt8>, _ tint: Color, raw: Bool = true) -> some View {
        let value = color[keyPath: key]
        let readout = raw ? String(value) : String(format: "%.0f%%", Double(value) * 100 / 255)
        return BulbSlider(label, value: Double(value), in: 0...255, readout: readout,
                          gradient: [tint.opacity(0.15), tint]) { level in
            var next = color
            next[keyPath: key] = UInt8(level)
            update(next, true)
        }
    }

    private var channels: some View {
        VStack(spacing: 8) {
            HStack {
                Text("Hex")
                TextField("#RRGGBBWW", text: $hex)
                    .textFieldStyle(.roundedBorder)
                    .font(.body.monospaced())
                    .autocorrectionDisabled()
                    .focused($editingHex)
                    .onSubmit(applyHex)
                Button("Apply", action: applyHex)
                    .buttonStyle(ControlButtonStyle())
                    .disabled(Rgbw(driveHex: hex) == nil)
            }
            channel("Red", \.r, .red)
            channel("Green", \.g, .green)
            channel("Blue", \.b, .blue)
        }
    }

    private func applyHex() {
        guard let next = Rgbw(driveHex: hex) else { return }
        editingHex = false
        hex = next.driveHex
        update(next, false)
    }

    @ViewBuilder
    private var wheel: some View {
        let hsv = edit ?? BulbCoreBridge.pickerHSV(color)
        BulbSlider("Hue", value: Double(hsv.h), in: 0...359, readout: "\(hsv.h)°",
                   gradient: (0...6).map { Color(hue: Double($0) / 6, saturation: 1, brightness: 1) }) {
            change(hsv, \.h, UInt16($0))
        }
        let saturated = Color(hue: Double(hsv.h) / 360, saturation: 1, brightness: 1)
        BulbSlider("Saturation", level: hsv.s, gradient: [.white, saturated]) { change(hsv, \.s, $0) }
        BulbSlider("Value", level: hsv.v) { change(hsv, \.v, $0) }
    }

    private func change<T>(_ hsv: PickerHSV, _ key: WritableKeyPath<PickerHSV, T>, _ value: T) {
        var next = hsv
        next[keyPath: key] = value
        edit = next
        update(BulbCoreBridge.pickerColor(next, white: color.w), true)
    }

    @ViewBuilder
    private var temperature: some View {
        let columns = Array(repeating: GridItem(.flexible(), spacing: 0), count: typeSize.isAccessibilitySize ? 3 : 5)
        LazyVGrid(columns: columns, spacing: 12) {
            ForEach(BulbTheme.whites, id: \.kelvin) { white in
                let selected = white.kelvin == color.whiteTemperature
                Button {
                    BulbHaptics.tap()
                    update(BulbCoreBridge.kelvinToRgbw(white.kelvin), false)
                } label: {
                    VStack(spacing: 10) {
                        Circle().fill(white.tint).frame(width: 40, height: 40).selectionRing(selected)
                        Text(white.label).font(.footnote.weight(.medium))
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
        .padding(.bottom, 8)
        BulbSlider("Temperature", value: Double(color.whiteTemperature ?? 3000), in: 1800...6500, step: 50,
                   readout: color.whiteTemperature.map { "\($0) K" } ?? "Choose",
                   gradient: BulbTheme.whites.map(\.tint)) {
            update(BulbCoreBridge.kelvinToRgbw(UInt16($0)), true)
        }
    }
}
