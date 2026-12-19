import SwiftUI

/// Tab 2: 2x4 visual SF-Symbol + gradient pattern tiles + Speed/Intensity sliders + Primary/Secondary swatch dots.
public struct PatternsTabView: View {
    @ObservedObject var viewModel: BulbViewModel
    @State private var editingSlot: ColorSlot?

    private enum ColorSlot {
        case primary
        case secondary
    }

    public init(viewModel: BulbViewModel) {
        self.viewModel = viewModel
    }

    public var body: some View {
        VStack(spacing: 14) {
            // 2x4 Visual Pattern Tile Grid
            let columns = Array(repeating: GridItem(.flexible(), spacing: 10), count: 4)
            LazyVGrid(columns: columns, spacing: 10) {
                ForEach(BuiltinPattern.animatedCases) { pattern in
                    let isSelected = viewModel.activeBuiltinPattern == pattern
                    Button {
                        BulbHaptics.tap()
                        viewModel.selectBuiltinPattern(pattern)
                    } label: {
                        VStack(spacing: 6) {
                            Image(systemName: pattern.symbolName)
                                .font(.system(size: 18, weight: .semibold))
                                .foregroundStyle(isSelected ? .white : .white.opacity(0.72))

                            Text(pattern.displayName)
                                .font(.system(size: 11, weight: isSelected ? .semibold : .medium))
                                .foregroundStyle(isSelected ? .white : .white.opacity(0.68))
                                .lineLimit(1)

                            Rectangle()
                                .fill(
                                    LinearGradient(
                                        colors: pattern.tileGradient,
                                        startPoint: .leading,
                                        endPoint: .trailing
                                    )
                                )
                                .frame(width: 24, height: 2)
                        }
                        .frame(maxWidth: .infinity)
                        .padding(.vertical, 11)
                        .background(
                            RoundedRectangle(cornerRadius: 5, style: .continuous)
                                .fill(isSelected ? Color(red: 0.165, green: 0.184, blue: 0.227) : Color(red: 0.125, green: 0.141, blue: 0.173))
                        )
                        .overlay(
                            RoundedRectangle(cornerRadius: 5, style: .continuous)
                                .strokeBorder(
                                    isSelected ? Color.white : Color(red: 0.165, green: 0.184, blue: 0.227),
                                    lineWidth: isSelected ? 1.5 : 1
                                )
                        )
                    }
                    .buttonStyle(.plain)
                }
            }

            BulbDivider()

            // Speed & Intensity Sliders + Primary/Secondary Swatch Dots
            let params = viewModel.activePatternParams
            VStack(spacing: 12) {
                // Speed slider (uniform 22pt icon + MatteSlider + 46pt readout)
                HStack(spacing: 12) {
                    Image(systemName: "bolt.fill")
                        .font(.system(size: 14, weight: .semibold))
                        .foregroundStyle(.white.opacity(0.65))
                        .frame(width: 22, alignment: .center)

                    MatteSlider(
                        value: Binding(
                            get: { Double(params.speed) },
                            set: { val in
                                var next = viewModel.activePatternParams
                                next.speed = UInt8(val.rounded())
                                viewModel.updatePatternParams(next, debounced: true)
                            }
                        ),
                        in: 0...255,
                        step: 1
                    )

                    Text("\(Int((Double(params.speed) / 255.0 * 100.0).rounded()))%")
                        .font(.system(size: 12, weight: .semibold, design: .monospaced))
                        .foregroundStyle(.white.opacity(0.72))
                        .frame(width: 46, alignment: .trailing)
                }

                // Intensity slider
                HStack(spacing: 12) {
                    Image(systemName: "sparkles")
                        .font(.system(size: 14, weight: .semibold))
                        .foregroundStyle(.white.opacity(0.65))
                        .frame(width: 22, alignment: .center)

                    MatteSlider(
                        value: Binding(
                            get: { Double(params.intensity) },
                            set: { val in
                                var next = viewModel.activePatternParams
                                next.intensity = UInt8(val.rounded())
                                viewModel.updatePatternParams(next, debounced: true)
                            }
                        ),
                        in: 0...255,
                        step: 1
                    )

                    Text("\(Int((Double(params.intensity) / 255.0 * 100.0).rounded()))%")
                        .font(.system(size: 12, weight: .semibold, design: .monospaced))
                        .foregroundStyle(.white.opacity(0.72))
                        .frame(width: 46, alignment: .trailing)
                }

                BulbDivider()

                // Primary & Secondary Palette Dots
                HStack(spacing: 16) {
                    paletteDotButton(
                        color: params.primary,
                        symbol: "1.circle.fill",
                        isActive: editingSlot == .primary
                    ) {
                        BulbHaptics.tap()
                        withAnimation(.easeInOut(duration: 0.18)) {
                            editingSlot = (editingSlot == .primary) ? nil : .primary
                        }
                    }

                    paletteDotButton(
                        color: params.secondary,
                        symbol: "2.circle.fill",
                        isActive: editingSlot == .secondary
                    ) {
                        BulbHaptics.tap()
                        withAnimation(.easeInOut(duration: 0.18)) {
                            editingSlot = (editingSlot == .secondary) ? nil : .secondary
                        }
                    }

                    Spacer()

                    // Reset active pattern to Rust defaults
                    Button {
                        BulbHaptics.tap()
                        let pat = viewModel.activeBuiltinPattern ?? .fire
                        let defaults = BulbCoreBridge.defaultPatternParams(for: pat)
                        viewModel.updatePatternParams(defaults, debounced: false)
                    } label: {
                        Image(systemName: "arrow.counterclockwise")
                            .font(.system(size: 14, weight: .semibold))
                            .foregroundStyle(.white.opacity(0.72))
                            .frame(width: 32, height: 32)
                            .background(BulbTheme.surfaceSubtle, in: RoundedRectangle(cornerRadius: 4, style: .continuous))
                            .overlay(RoundedRectangle(cornerRadius: 4, style: .continuous).strokeBorder(BulbTheme.border, lineWidth: 1))
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Reset Pattern Defaults")
                }

                // Inline compact swatch drawer when picking Primary or Secondary color
                if let slot = editingSlot {
                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 8) {
                            ForEach(Array(viewModel.paletteSwatches.enumerated()), id: \.offset) { _, swatch in
                                let current = (slot == .primary) ? params.primary : params.secondary
                                let selected = current == swatch
                                Button {
                                    BulbHaptics.tap()
                                    var next = viewModel.activePatternParams
                                    if slot == .primary {
                                        next.primary = swatch
                                    } else {
                                        next.secondary = swatch
                                    }
                                    viewModel.updatePatternParams(next, debounced: false)
                                } label: {
                                    RoundedRectangle(cornerRadius: 4, style: .continuous)
                                        .fill(swatch.previewColor)
                                        .frame(width: 28, height: 26)
                                        .overlay(
                                            RoundedRectangle(cornerRadius: 4, style: .continuous).strokeBorder(
                                                selected ? .white : .white.opacity(0.22),
                                                lineWidth: selected ? 2 : 1
                                            )
                                        )
                                }
                                .buttonStyle(.plain)
                            }
                        }
                        .padding(.vertical, 2)
                    }
                    .transition(.opacity.combined(with: .move(edge: .top)))
                }
            }
            .padding(.top, 2)
        }
    }

    private func paletteDotButton(
        color: Rgbw,
        symbol: String,
        isActive: Bool,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            HStack(spacing: 8) {
                RoundedRectangle(cornerRadius: 3, style: .continuous)
                    .fill(color.previewColor)
                    .frame(width: 22, height: 22)
                    .overlay(
                        RoundedRectangle(cornerRadius: 3, style: .continuous)
                            .strokeBorder(isActive ? .white : .white.opacity(0.32), lineWidth: isActive ? 2 : 1)
                    )
                Image(systemName: symbol)
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(isActive ? .white : .white.opacity(0.55))
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 6)
            .background(
                RoundedRectangle(cornerRadius: 4, style: .continuous)
                    .fill(isActive ? BulbTheme.border : BulbTheme.surfaceSubtle)
            )
        }
        .buttonStyle(.plain)
    }
}
