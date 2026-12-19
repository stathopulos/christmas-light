import SwiftUI

/// Tab 1: Separate `Color` (non-sticky Hue/Sat wheel + Hue, Saturation, and independent White-Mix
/// sliders) vs `White` (Kelvin temperature presets + Kelvin & White die sliders), plus 12 swatches.
public struct ColorTabView: View {
    @ObservedObject var viewModel: BulbViewModel

    private let kelvinPresets: [(label: String, kelvin: UInt16)] = [
        ("2200K", 2200),
        ("2700K", 2700),
        ("3200K", 3200),
        ("4500K", 4500),
        ("6500K", 6500),
    ]

    public init(viewModel: BulbViewModel) {
        self.viewModel = viewModel
    }

    public var body: some View {
        VStack(spacing: 14) {
            // Color vs White sub-mode switcher
            HStack(spacing: 4) {
                ForEach(ColorSubmode.allCases) { submode in
                    let active = viewModel.colorSubmode == submode
                    Button {
                        BulbHaptics.tap()
                        withAnimation(.easeInOut(duration: 0.16)) {
                            if submode == .color {
                                viewModel.activateColorSubmode()
                            } else {
                                viewModel.activateWhiteSubmode()
                            }
                        }
                    } label: {
                        HStack(spacing: 6) {
                            Image(systemName: submode.symbolName)
                                .font(.system(size: 13, weight: .semibold))
                            Text(submode.title)
                                .font(.system(size: 12, weight: .semibold))
                        }
                        .foregroundStyle(active ? .white : .white.opacity(0.62))
                        .frame(maxWidth: .infinity)
                        .padding(.vertical, 8)
                        .background(
                            RoundedRectangle(cornerRadius: 3, style: .continuous)
                                .fill(active ? BulbTheme.border : Color.clear)
                        )
                    }
                    .buttonStyle(.plain)
                }
            }
            .padding(3)
            .background(
                RoundedRectangle(cornerRadius: 5, style: .continuous)
                    .fill(BulbTheme.surfaceSubtle)
                    .overlay(
                        RoundedRectangle(cornerRadius: 5, style: .continuous)
                            .strokeBorder(BulbTheme.border, lineWidth: 1)
                    )
            )

            if viewModel.colorSubmode == .color {
                colorSubmodeSection
            } else {
                whiteSubmodeSection
            }

            BulbDivider()

            // 12 Curated Festive Swatches (from Rust PALETTE_SWATCHES)
            let columns = Array(repeating: GridItem(.flexible(), spacing: 10), count: 6)
            LazyVGrid(columns: columns, spacing: 12) {
                ForEach(Array(viewModel.paletteSwatches.enumerated()), id: \.offset) { idx, swatch in
                    let isSelected = isSolidColorMatch(swatch)
                    Button {
                        BulbHaptics.tap()
                        viewModel.selectSwatch(swatch, index: idx)
                    } label: {
                        RoundedRectangle(cornerRadius: 4, style: .continuous)
                            .fill(swatch.previewColor)
                            .frame(height: 30)
                            .overlay(
                                RoundedRectangle(cornerRadius: 4, style: .continuous)
                                    .strokeBorder(
                                        isSelected ? Color.white : Color.white.opacity(0.16),
                                        lineWidth: isSelected ? 2 : 1
                                    )
                            )
                            .scaleEffect(isSelected ? 1.05 : 1.0)
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Color \(swatch.hexString)")
                }
            }
            .padding(.top, 2)
        }
    }

    // MARK: - Color Sub-mode (Wheel + Hue, Saturation, Independent White Mix)

    private var colorSubmodeSection: some View {
        let pureHueColor = Color(hue: viewModel.selectedHue, saturation: 1.0, brightness: 1.0)
        return VStack(spacing: 12) {
            HsvColorWheel(
                hue: viewModel.selectedHue,
                saturation: viewModel.selectedSat,
                onSelect: { h, s in
                    viewModel.setColorHS(hue: h, saturation: s, debounced: true)
                }
            )
            .frame(width: 192, height: 192)
            .padding(.vertical, 2)

            // Hue Slider (0°–359°)
            HStack(spacing: 12) {
                Text("H")
                    .font(.system(size: 12, weight: .bold, design: .rounded))
                    .foregroundStyle(.white.opacity(0.65))
                    .frame(width: 22, alignment: .center)

                MatteSlider(
                    value: Binding(
                        get: { viewModel.selectedHue * 360.0 },
                        set: { deg in
                            viewModel.setColorHS(hue: deg / 360.0, saturation: viewModel.selectedSat, debounced: true)
                        }
                    ),
                    in: 0...359,
                    step: 1,
                    trackGradient: LinearGradient(
                        colors: stride(from: 0.0, through: 1.0, by: 1.0 / 6.0).map {
                            Color(hue: $0, saturation: 0.92, brightness: 0.96)
                        },
                        startPoint: .leading,
                        endPoint: .trailing
                    )
                )

                Text("\(Int(viewModel.selectedHue * 360.0) % 360)°")
                    .font(.system(size: 12, weight: .semibold, design: .monospaced))
                    .foregroundStyle(.white.opacity(0.72))
                    .frame(width: 46, alignment: .trailing)
            }

            // Saturation Slider (0%–100%)
            HStack(spacing: 12) {
                Text("S")
                    .font(.system(size: 12, weight: .bold, design: .rounded))
                    .foregroundStyle(.white.opacity(0.65))
                    .frame(width: 22, alignment: .center)

                MatteSlider(
                    value: Binding(
                        get: { viewModel.selectedSat * 100.0 },
                        set: { pct in
                            viewModel.setColorHS(hue: viewModel.selectedHue, saturation: pct / 100.0, debounced: true)
                        }
                    ),
                    in: 0...100,
                    step: 1,
                    trackGradient: LinearGradient(
                        colors: [Color(white: 0.90), pureHueColor],
                        startPoint: .leading,
                        endPoint: .trailing
                    )
                )

                Text("\(Int((viewModel.selectedSat * 100.0).rounded()))%")
                    .font(.system(size: 12, weight: .semibold, design: .monospaced))
                    .foregroundStyle(.white.opacity(0.72))
                    .frame(width: 46, alignment: .trailing)
            }

            // Independent SK6812RGBW White (W) Mix Slider — never moves the Hue/Sat wheel!
            HStack(spacing: 12) {
                Text("W")
                    .font(.system(size: 12, weight: .bold, design: .rounded))
                    .foregroundStyle(Color(red: 0.95, green: 0.88, blue: 0.76))
                    .frame(width: 22, alignment: .center)

                MatteSlider(
                    value: Binding(
                        get: { Double(viewModel.colorWhiteMix) },
                        set: { viewModel.setColorWhiteMix(UInt8($0.rounded()), debounced: true) }
                    ),
                    in: 0...255,
                    step: 1,
                    trackGradient: LinearGradient(
                        colors: [Color(red: 0.16, green: 0.18, blue: 0.23), Color(red: 0.94, green: 0.87, blue: 0.76)],
                        startPoint: .leading,
                        endPoint: .trailing
                    )
                )

                Text("\(Int((Double(viewModel.colorWhiteMix) / 255.0 * 100.0).rounded()))%")
                    .font(.system(size: 12, weight: .semibold, design: .monospaced))
                    .foregroundStyle(.white.opacity(0.72))
                    .frame(width: 46, alignment: .trailing)
            }
        }
    }

    // MARK: - White Sub-mode (Kelvin Presets + Kelvin Slider + White Channel Balance)

    private var whiteSubmodeSection: some View {
        VStack(spacing: 12) {
            HStack(spacing: 6) {
                ForEach(kelvinPresets, id: \.kelvin) { preset in
                    let active = abs(Int(viewModel.selectedKelvin.rounded()) - Int(preset.kelvin)) <= 75
                    Button {
                        BulbHaptics.tap()
                        viewModel.setKelvin(preset.kelvin, debounced: false)
                    } label: {
                        Text(preset.label)
                            .font(.system(size: 11, weight: .semibold, design: .monospaced))
                            .foregroundStyle(active ? .white : .white.opacity(0.66))
                            .frame(maxWidth: .infinity)
                            .padding(.vertical, 8)
                            .background(
                                RoundedRectangle(cornerRadius: 4, style: .continuous)
                                    .fill(active ? BulbTheme.border : BulbTheme.surfaceSubtle)
                            )
                            .overlay(
                                RoundedRectangle(cornerRadius: 4, style: .continuous)
                                    .strokeBorder(active ? Color.white.opacity(0.85) : BulbTheme.border, lineWidth: 1)
                            )
                    }
                    .buttonStyle(.plain)
                }
            }

            // Kelvin Color Temperature Slider (1800K – 6500K)
            HStack(spacing: 12) {
                Image(systemName: "thermometer.medium")
                    .font(.system(size: 15, weight: .semibold))
                    .foregroundStyle(.white.opacity(0.68))
                    .frame(width: 22, alignment: .center)

                MatteSlider(
                    value: Binding(
                        get: { viewModel.selectedKelvin },
                        set: { viewModel.setKelvin(UInt16($0.rounded()), debounced: true) }
                    ),
                    in: 1800...6500,
                    step: 50,
                    trackGradient: LinearGradient(
                        colors: [
                            Color(red: 0.91, green: 0.54, blue: 0.23),
                            Color(red: 0.94, green: 0.81, blue: 0.60),
                            Color(red: 0.91, green: 0.90, blue: 0.87),
                            Color(red: 0.66, green: 0.80, blue: 0.91),
                        ],
                        startPoint: .leading,
                        endPoint: .trailing
                    )
                )

                Text("\(Int(viewModel.selectedKelvin.rounded()))K")
                    .font(.system(size: 12, weight: .semibold, design: .monospaced))
                    .foregroundStyle(.white.opacity(0.72))
                    .frame(width: 46, alignment: .trailing)
            }

            // Dedicated White (W) Die Level Slider
            HStack(spacing: 12) {
                Text("W")
                    .font(.system(size: 12, weight: .bold, design: .rounded))
                    .foregroundStyle(Color(red: 0.95, green: 0.88, blue: 0.76))
                    .frame(width: 22, alignment: .center)

                MatteSlider(
                    value: Binding(
                        get: { Double(viewModel.whiteModeWhiteCh) },
                        set: { viewModel.setWhiteChannel(UInt8($0.rounded()), debounced: true) }
                    ),
                    in: 0...255,
                    step: 1,
                    trackGradient: LinearGradient(
                        colors: [Color(red: 0.16, green: 0.18, blue: 0.23), Color(red: 0.94, green: 0.87, blue: 0.76)],
                        startPoint: .leading,
                        endPoint: .trailing
                    )
                )

                Text("\(Int((Double(viewModel.whiteModeWhiteCh) / 255.0 * 100.0).rounded()))%")
                    .font(.system(size: 12, weight: .semibold, design: .monospaced))
                    .foregroundStyle(.white.opacity(0.72))
                    .frame(width: 46, alignment: .trailing)
            }
        }
    }

    private func isSolidColorMatch(_ swatch: Rgbw) -> Bool {
        if case let .solid(c) = viewModel.state.mode {
            return c == swatch
        }
        return false
    }
}

// MARK: - Circular HSV Color Wheel (Pure H+S, Zero Stickiness)

private struct HsvColorWheel: View {
    let hue: Double
    let saturation: Double
    let onSelect: (Double, Double) -> Void

    @State private var isDragging = false

    var body: some View {
        GeometryReader { geo in
            let side = min(geo.size.width, geo.size.height)
            let center = CGPoint(x: side / 2, y: side / 2)
            let radius = side / 2 - 6
            let angle = hue * 2.0 * .pi
            let thumbDist = CGFloat(saturation) * radius
            let thumbPos = CGPoint(
                x: center.x + cos(angle) * thumbDist,
                y: center.y + sin(angle) * thumbDist
            )
            let thumbColor = Color(hue: hue, saturation: saturation, brightness: 1.0)

            ZStack {
                Canvas { ctx, size in
                    let rect = CGRect(
                        x: (size.width - radius * 2) / 2,
                        y: (size.height - radius * 2) / 2,
                        width: radius * 2,
                        height: radius * 2
                    )
                    let wheelCenter = CGPoint(x: rect.midX, y: rect.midY)
                    let circle = Path(ellipseIn: rect)

                    let hues: [Color] = stride(from: 0.0, through: 1.0, by: 1.0 / 12.0).map {
                        Color(hue: $0, saturation: 1.0, brightness: 1.0)
                    }
                    ctx.fill(
                        circle,
                        with: .conicGradient(Gradient(colors: hues), center: wheelCenter)
                    )

                    ctx.fill(
                        circle,
                        with: .radialGradient(
                            Gradient(colors: [
                                Color.white,
                                Color.white.opacity(0.0),
                            ]),
                            center: wheelCenter,
                            startRadius: 0,
                            endRadius: radius
                        )
                    )

                    ctx.stroke(circle, with: .color(.white.opacity(0.12)), lineWidth: 1)
                }

                Circle()
                    .fill(thumbColor)
                    .frame(width: isDragging ? 26 : 22, height: isDragging ? 26 : 22)
                    .overlay(Circle().strokeBorder(.white, lineWidth: 2.5))
                    .shadow(color: .black.opacity(0.32), radius: 2, y: 1)
                    .position(thumbPos)
                    .animation(.easeOut(duration: 0.08), value: isDragging)
            }
            .frame(width: side, height: side)
            .contentShape(Circle())
            .gesture(
                DragGesture(minimumDistance: 0)
                    .onChanged { value in
                        if !isDragging {
                            isDragging = true
                        }
                        let dx = value.location.x - center.x
                        let dy = value.location.y - center.y
                        let dist = min(hypot(dx, dy), radius)
                        var rad = atan2(dy, dx)
                        if rad < 0 { rad += 2.0 * .pi }
                        let nextHue = rad / (2.0 * .pi)
                        let nextSat = Double(dist / radius)
                        onSelect(nextHue, nextSat)
                    }
                    .onEnded { _ in
                        isDragging = false
                    }
            )
        }
    }
}
