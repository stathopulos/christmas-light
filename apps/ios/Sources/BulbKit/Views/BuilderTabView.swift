import SwiftUI

/// Tab 3: Custom Pattern Builder with 2-icon submode picker (**Sequence** vs **3x3 Paint**).
public struct BuilderTabView: View {
    @ObservedObject var viewModel: BulbViewModel

    public init(viewModel: BulbViewModel) {
        self.viewModel = viewModel
    }

    public var body: some View {
        VStack(spacing: 14) {
            // 2-Icon Segmented Picker (Sequence vs 3x3 Paint)
            HStack(spacing: 4) {
                ForEach(BuilderSubmode.allCases) { submode in
                    let active = viewModel.builderSubmode == submode
                    Button {
                        BulbHaptics.tap()
                        withAnimation(.easeInOut(duration: 0.16)) {
                            viewModel.builderSubmode = submode
                        }
                        if submode == .sequence {
                            viewModel.applyCustomSequence()
                        } else {
                            viewModel.applyCustomPaint()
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

            if viewModel.builderSubmode == .sequence {
                sequenceBuilder
            } else {
                paint3x3Builder
            }
        }
    }

    // MARK: - Sequence Editor

    private var sequenceBuilder: some View {
        VStack(spacing: 14) {
            // Color-stop pills (+ up to 8, tap to select/recolor, trash to remove)
            VStack(spacing: 12) {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 10) {
                        ForEach(Array(viewModel.sequenceStops.enumerated()), id: \.offset) { idx, stop in
                            let selected = idx == viewModel.selectedStopIndex
                            Button {
                                BulbHaptics.tap()
                                viewModel.selectedStopIndex = idx
                            } label: {
                                ZStack(alignment: .topTrailing) {
                                    RoundedRectangle(cornerRadius: 4, style: .continuous)
                                        .fill(stop.color.previewColor)
                                        .frame(width: 36, height: 36)
                                        .overlay(
                                            RoundedRectangle(cornerRadius: 4, style: .continuous).strokeBorder(
                                                selected ? .white : .white.opacity(0.22),
                                                lineWidth: selected ? 2 : 1
                                            )
                                        )

                                    Text("\(idx + 1)")
                                        .font(.system(size: 9, weight: .bold, design: .monospaced))
                                        .foregroundStyle(.white)
                                        .frame(width: 15, height: 15)
                                        .background(Color.black.opacity(0.72), in: RoundedRectangle(cornerRadius: 3, style: .continuous))
                                        .offset(x: 3, y: -3)
                                }
                                .padding(.vertical, 4)
                            }
                            .buttonStyle(.plain)
                        }

                        if viewModel.sequenceStops.count < BulbHardware.maxCustomStops {
                            Button {
                                BulbHaptics.tap()
                                viewModel.addSequenceStop()
                            } label: {
                                Image(systemName: "plus")
                                    .font(.system(size: 15, weight: .bold))
                                    .foregroundStyle(.white.opacity(0.82))
                                    .frame(width: 36, height: 36)
                                    .background(BulbTheme.surfaceSubtle, in: RoundedRectangle(cornerRadius: 4, style: .continuous))
                                    .overlay(RoundedRectangle(cornerRadius: 4, style: .continuous).strokeBorder(.white.opacity(0.22), style: StrokeStyle(lineWidth: 1, dash: [3])))
                            }
                            .buttonStyle(.plain)
                            .accessibilityLabel("Add Stop")
                        }

                        if viewModel.sequenceStops.count > 1 {
                            Button {
                                BulbHaptics.tap()
                                viewModel.removeSequenceStop(at: viewModel.selectedStopIndex)
                            } label: {
                                Image(systemName: "trash")
                                    .font(.system(size: 14, weight: .semibold))
                                    .foregroundStyle(.red.opacity(0.88))
                                    .frame(width: 34, height: 34)
                                    .background(Color.red.opacity(0.12), in: RoundedRectangle(cornerRadius: 4, style: .continuous))
                            }
                            .buttonStyle(.plain)
                            .accessibilityLabel("Delete Stop")
                        }
                    }
                    .padding(.horizontal, 2)
                }

                // Compact swatch bar to recolor the selected stop
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 8) {
                        ForEach(Array(viewModel.paletteSwatches.enumerated()), id: \.offset) { _, swatch in
                            let current = viewModel.sequenceStops.indices.contains(viewModel.selectedStopIndex)
                                ? viewModel.sequenceStops[viewModel.selectedStopIndex].color
                                : nil
                            let matched = current == swatch
                            Button {
                                BulbHaptics.tap()
                                viewModel.updateSelectedStopColor(swatch)
                            } label: {
                                RoundedRectangle(cornerRadius: 4, style: .continuous)
                                    .fill(swatch.previewColor)
                                    .frame(width: 28, height: 26)
                                    .overlay(
                                        RoundedRectangle(cornerRadius: 4, style: .continuous).strokeBorder(
                                            matched ? .white : .white.opacity(0.2),
                                            lineWidth: matched ? 2 : 1
                                        )
                                    )
                            }
                            .buttonStyle(.plain)
                        }
                    }
                }
            }
            .padding(.vertical, 2)

            BulbDivider()

            // Transition Icon Picker + Duration & Speed Sliders
            VStack(spacing: 12) {
                HStack(spacing: 8) {
                    ForEach(TransitionMode.allCases) { mode in
                        let selected = viewModel.sequenceTransition == mode
                        Button {
                            BulbHaptics.tap()
                            viewModel.sequenceTransition = mode
                            viewModel.applyCustomSequence()
                        } label: {
                            VStack(spacing: 4) {
                                Image(systemName: mode.symbolName)
                                    .font(.system(size: 16, weight: .semibold))
                                Text(mode.shortLabel)
                                    .font(.system(size: 10, weight: .medium))
                            }
                            .foregroundStyle(selected ? .white : .white.opacity(0.68))
                            .frame(maxWidth: .infinity)
                            .padding(.vertical, 8)
                            .background(
                                RoundedRectangle(cornerRadius: 4, style: .continuous)
                                    .fill(selected ? BulbTheme.border : BulbTheme.surfaceSubtle)
                            )
                            .overlay(
                                RoundedRectangle(cornerRadius: 4, style: .continuous)
                                    .strokeBorder(selected ? Color.white.opacity(0.85) : BulbTheme.border, lineWidth: 1)
                            )
                        }
                        .buttonStyle(.plain)
                    }
                }

                // Duration for selected stop (0.2s ... 6.0s)
                let currentDs = viewModel.sequenceStops.indices.contains(viewModel.selectedStopIndex)
                    ? viewModel.sequenceStops[viewModel.selectedStopIndex].durationDs
                    : 16
                HStack(spacing: 12) {
                    Image(systemName: "clock")
                        .font(.system(size: 14, weight: .semibold))
                        .foregroundStyle(.white.opacity(0.65))
                        .frame(width: 22, alignment: .center)

                    MatteSlider(
                        value: Binding(
                            get: { Double(currentDs) },
                            set: { viewModel.updateSelectedStopDuration(ds: UInt16($0.rounded()), debounced: true) }
                        ),
                        in: 2...60,
                        step: 1
                    )

                    Text(String(format: "%.1fs", Double(currentDs) / 10.0))
                        .font(.system(size: 12, weight: .semibold, design: .monospaced))
                        .foregroundStyle(.white.opacity(0.72))
                        .frame(width: 46, alignment: .trailing)
                }

                // Sequence speed
                HStack(spacing: 12) {
                    Image(systemName: "bolt.fill")
                        .font(.system(size: 14, weight: .semibold))
                        .foregroundStyle(.white.opacity(0.65))
                        .frame(width: 22, alignment: .center)

                    MatteSlider(
                        value: Binding(
                            get: { Double(viewModel.sequenceSpeed) },
                            set: {
                                viewModel.sequenceSpeed = UInt8($0.rounded())
                                viewModel.applyCustomSequence(debounced: true)
                            }
                        ),
                        in: 0...255,
                        step: 1
                    )

                    Text("\(Int((Double(viewModel.sequenceSpeed) / 255.0 * 100.0).rounded()))%")
                        .font(.system(size: 12, weight: .semibold, design: .monospaced))
                        .foregroundStyle(.white.opacity(0.72))
                        .frame(width: 46, alignment: .trailing)
                }
            }
        }
    }

    // MARK: - 3x3 Paint Editor (True Physical Serpentine Mapping)

    private var paint3x3Builder: some View {
        VStack(spacing: 14) {
            VStack(spacing: 12) {
                // Interactive 3x3 LED grid in true physical orientation (y=0..2, x=0..2)
                VStack(spacing: 10) {
                    ForEach(0..<3, id: \.self) { y in
                        HStack(spacing: 10) {
                            ForEach(0..<3, id: \.self) { x in
                                let wireIdx = BulbHardware.xyToIndex(x: x, y: y) ?? 0
                                let color = viewModel.paintLeds[wireIdx]
                                let des = BulbHardware.indexToDesignator(wireIdx) ?? "LED"
                                let isDark = (color.r == 0 && color.g == 0 && color.b == 0 && color.w == 0)

                                Button {
                                    BulbHaptics.tap()
                                    viewModel.paintLed(wireIndex: wireIdx)
                                } label: {
                                    ZStack {
                                        RoundedRectangle(cornerRadius: 4, style: .continuous)
                                            .fill(isDark ? Color(red: 0.11, green: 0.13, blue: 0.16) : color.previewColor)
                                            .frame(width: 60, height: 60)
                                            .overlay(
                                                RoundedRectangle(cornerRadius: 4, style: .continuous)
                                                    .strokeBorder(
                                                        wireIdx == BulbHardware.centerLedIndex
                                                            ? Color.white.opacity(0.45)
                                                            : Color(red: 0.22, green: 0.25, blue: 0.30),
                                                        lineWidth: wireIdx == BulbHardware.centerLedIndex ? 1.5 : 1
                                                    )
                                            )

                                        Text(des.replacingOccurrences(of: "LED", with: ""))
                                            .font(.system(size: 12, weight: .bold, design: .monospaced))
                                            .foregroundStyle(
                                                isDark
                                                    ? Color.white.opacity(0.45)
                                                    : (color.previewLuminance > 0.58 ? Color.black.opacity(0.75) : Color.white)
                                            )
                                    }
                                }
                                .buttonStyle(.plain)
                                .accessibilityLabel("\(des) at \(x),\(y)")
                            }
                        }
                    }
                }

                // Brush Swatch Bar + Fill-All & Clear Icons
                HStack(spacing: 10) {
                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 8) {
                            // Eraser / Black brush
                            brushCircle(color: .black, isEraser: true)

                            ForEach(Array(viewModel.paletteSwatches.enumerated()), id: \.offset) { _, swatch in
                                brushCircle(color: swatch, isEraser: false)
                            }
                        }
                        .padding(.vertical, 2)
                    }

                    Button {
                        BulbHaptics.tap()
                        viewModel.fillAllPaint()
                    } label: {
                        Image(systemName: "paintbrush.fill")
                            .font(.system(size: 14, weight: .semibold))
                            .foregroundStyle(.white)
                            .frame(width: 34, height: 34)
                            .background(BulbTheme.surfaceSubtle, in: RoundedRectangle(cornerRadius: 4, style: .continuous))
                            .overlay(RoundedRectangle(cornerRadius: 4, style: .continuous).strokeBorder(BulbTheme.border, lineWidth: 1))
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Fill All LEDs")

                    Button {
                        BulbHaptics.tap()
                        viewModel.clearPaint()
                    } label: {
                        Image(systemName: "trash")
                            .font(.system(size: 14, weight: .semibold))
                            .foregroundStyle(.red.opacity(0.9))
                            .frame(width: 34, height: 34)
                            .background(Color.red.opacity(0.12), in: RoundedRectangle(cornerRadius: 4, style: .continuous))
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Clear All LEDs")
                }
            }
            .padding(.vertical, 2)

            BulbDivider()

            // Motion Icon Picker + Speed Slider
            VStack(spacing: 12) {
                HStack(spacing: 8) {
                    ForEach(PaintMotion.allCases) { motion in
                        let selected = viewModel.paintMotion == motion
                        Button {
                            BulbHaptics.tap()
                            viewModel.paintMotion = motion
                            viewModel.applyCustomPaint()
                        } label: {
                            VStack(spacing: 4) {
                                Image(systemName: motion.symbolName)
                                    .font(.system(size: 16, weight: .semibold))
                                Text(motion.shortLabel)
                                    .font(.system(size: 10, weight: .medium))
                            }
                            .foregroundStyle(selected ? .white : .white.opacity(0.68))
                            .frame(maxWidth: .infinity)
                            .padding(.vertical, 8)
                            .background(
                                RoundedRectangle(cornerRadius: 4, style: .continuous)
                                    .fill(selected ? BulbTheme.border : BulbTheme.surfaceSubtle)
                            )
                            .overlay(
                                RoundedRectangle(cornerRadius: 4, style: .continuous)
                                    .strokeBorder(selected ? Color.white.opacity(0.85) : BulbTheme.border, lineWidth: 1)
                            )
                        }
                        .buttonStyle(.plain)
                    }
                }

                if viewModel.paintMotion != .static {
                    HStack(spacing: 12) {
                        Image(systemName: "bolt.fill")
                            .font(.system(size: 14, weight: .semibold))
                            .foregroundStyle(.white.opacity(0.65))
                            .frame(width: 22, alignment: .center)

                        MatteSlider(
                            value: Binding(
                                get: { Double(viewModel.paintSpeed) },
                                set: {
                                    viewModel.paintSpeed = UInt8($0.rounded())
                                    viewModel.applyCustomPaint(debounced: true)
                                }
                            ),
                            in: 0...255,
                            step: 1
                        )

                        Text("\(Int((Double(viewModel.paintSpeed) / 255.0 * 100.0).rounded()))%")
                            .font(.system(size: 12, weight: .semibold, design: .monospaced))
                            .foregroundStyle(.white.opacity(0.72))
                            .frame(width: 46, alignment: .trailing)
                    }
                }
            }
        }
    }

    private func brushCircle(color: Rgbw, isEraser: Bool) -> some View {
        let selected = viewModel.selectedBrush == color
        return Button {
            BulbHaptics.tap()
            viewModel.selectedBrush = color
        } label: {
            ZStack {
                RoundedRectangle(cornerRadius: 4, style: .continuous)
                    .fill(isEraser ? Color.black : color.previewColor)
                    .frame(width: 28, height: 26)
                    .overlay(
                        RoundedRectangle(cornerRadius: 4, style: .continuous).strokeBorder(
                            selected ? .white : .white.opacity(0.24),
                            lineWidth: selected ? 2 : 1
                        )
                    )
                if isEraser {
                    Image(systemName: "xmark")
                        .font(.system(size: 10, weight: .bold))
                        .foregroundStyle(.white.opacity(0.7))
                }
            }
        }
        .buttonStyle(.plain)
    }
}
