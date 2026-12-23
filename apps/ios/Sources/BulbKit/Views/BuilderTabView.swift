import SwiftUI

struct BuilderTabView: View {
    @ObservedObject var viewModel: BulbViewModel
    // Hold the range during a drag so a long step doesn't run away from the thumb.
    @State private var lengthLimit: UInt16 = 100

    var body: some View {
        VStack(spacing: 16) {
            HStack(spacing: 16) {
                ForEach(BuilderSubmode.allCases) { mode in
                    let selected = mode == viewModel.builderSubmode
                    Button {
                        viewModel.builderSubmode = mode
                    } label: {
                        Text(mode.title)
                            .font(.subheadline.weight(.medium))
                            .foregroundStyle(selected ? Color.white : BulbTheme.muted)
                            .frame(minHeight: 44)
                            .overlay(alignment: .bottom) {
                                if selected { Rectangle().frame(height: 2) }
                            }
                    }
                    .buttonStyle(.plain)
                    .accessibilityAddTraits(selected ? .isSelected : [])
                }
                Spacer(minLength: 0)
                Button {
                    if playing { viewModel.togglePower() }
                    else if viewModel.builderSubmode == .sequence { viewModel.applyCustomSequence() }
                    else { viewModel.applyCustomPaint() }
                } label: {
                    Label(playing ? "Stop" : "Play", systemImage: playing ? "stop.fill" : "play.fill")
                        .foregroundStyle(playing ? BulbTheme.accent : .white)
                }
                .buttonStyle(ControlButtonStyle())
            }
            if viewModel.builderSubmode == .sequence { sequence } else { paint }
        }
    }

    private var playing: Bool {
        guard viewModel.state.power, !viewModel.telemetry.isSleeping else { return false }
        switch (viewModel.state.mode, viewModel.builderSubmode) {
        case (.custom(.sequence), .sequence), (.custom(.paint3x3), .paint3x3): return true
        default: return false
        }
    }

    @ViewBuilder
    private var sequence: some View {
        let index = viewModel.selectedStopIndex
        if viewModel.sequenceStops.indices.contains(index) {
            let stop = viewModel.sequenceStops[index]
            HStack {
                Text("\(viewModel.sequenceStops.count) \(viewModel.sequenceStops.count == 1 ? "step" : "steps") · \(viewModel.loopSeconds, specifier: "%.1f") s loop")
                    .foregroundStyle(BulbTheme.muted)
                Spacer()
                Button { viewModel.addSequenceStop() } label: {
                    Label("Add step", systemImage: "plus").frame(minHeight: 44)
                }
                .buttonStyle(.plain)
                .foregroundStyle(BulbTheme.accent)
                .disabled(full)
            }
            .font(.subheadline)
            TimelineView(.animation(minimumInterval: 1.0 / 30, paused: !playing)) { context in
                let head = playing ? viewModel.previewStep(at: context.date) : nil
                LazyVGrid(columns: Array(repeating: GridItem(.flexible(), spacing: 8), count: 4), spacing: 8) {
                    ForEach(viewModel.sequenceStops.indices, id: \.self) { i in
                        pad(i, current: head == i)
                    }
                }
            }
            HStack(spacing: 6) {
                Button { viewModel.moveSequenceStop(by: -1) } label: { Image(systemName: "chevron.left") }
                    .accessibilityLabel("Move step left").disabled(index == 0)
                Button { viewModel.moveSequenceStop(by: 1) } label: { Image(systemName: "chevron.right") }
                    .accessibilityLabel("Move step right").disabled(index + 1 == viewModel.sequenceStops.count)
                Button("Duplicate") { viewModel.duplicateSequenceStop() }.disabled(full)
                Button("Remove") { viewModel.removeSequenceStop(at: index) }.disabled(viewModel.sequenceStops.count == 1)
            }
            .buttonStyle(ControlButtonStyle())
            .minimumScaleFactor(0.75)
            BulbSlider("Step duration", value: Double(stop.durationDs), in: 1...Double(max(lengthLimit, stop.durationDs)),
                       readout: String(format: "%.1f s", Double(stop.durationDs) / 10)) {
                viewModel.updateSelectedStopDuration(ds: UInt16($0))
            }
            .onChange(of: index, initial: true) { lengthLimit = max(100, stop.durationDs) }
            .onChange(of: stop.durationDs) { lengthLimit = max(lengthLimit, stop.durationDs) }
            HStack(spacing: 20) {
                Button("Rest") { viewModel.updateSelectedStopColor(.black) }
                Button("Match all lengths") { viewModel.matchStepLengths() }
                    .disabled(viewModel.sequenceStops.count < 2)
                Spacer()
            }
            .font(.subheadline)
            .buttonStyle(.plain)
            .foregroundStyle(BulbTheme.accent)
            .frame(minHeight: 44)
            ColorEditor(title: "Step \(index + 1) color", color: stop.color, palette: viewModel.paletteSwatches) {
                viewModel.updateSelectedStopColor($0, debounced: $1)
            }
            Divider()
            Options(values: TransitionMode.allCases, selection: viewModel.sequenceTransition, title: \.shortLabel) {
                viewModel.sequenceTransition = $0
                viewModel.applyCustomSequence()
            }
            BulbSlider("Sequence speed", value: Double(viewModel.sequenceSpeed), in: 0...255,
                       readout: String(format: "%.2f×", viewModel.sequenceRate)) {
                viewModel.sequenceSpeed = UInt8($0)
                viewModel.applyCustomSequence(debounced: true)
            }
        }
    }

    private var full: Bool { viewModel.sequenceStops.count >= BulbHardware.maxCustomStops }

    private func pad(_ index: Int, current: Bool) -> some View {
        let stop = viewModel.sequenceStops[index]
        let selected = index == viewModel.selectedStopIndex
        let duration = String(format: "%.1f s", Double(stop.durationDs) / 10)
        return Button {
            viewModel.selectedStopIndex = index
            BulbHaptics.tap()
        } label: {
            VStack(spacing: 4) {
                Chip(color: stop.color, shape: RoundedRectangle(cornerRadius: 5)).frame(height: 16)
                Text("\(index + 1)").font(.subheadline.bold())
                Text(duration).font(.caption).foregroundStyle(BulbTheme.muted)
                Capsule().fill(current ? BulbTheme.accent : Color.clear).frame(width: 24, height: 3)
            }
            .padding(8)
            .background(BulbTheme.raised, in: RoundedRectangle(cornerRadius: 10))
            .overlay {
                if selected { RoundedRectangle(cornerRadius: 10).strokeBorder(.white, lineWidth: 2) }
            }
        }
        .buttonStyle(.plain)
        .accessibilityLabel("Step \(index + 1)")
        .accessibilityValue("\(LightMode.solid(color: stop.color).label(palette: viewModel.paletteSwatches)), \(duration)")
        .accessibilityAddTraits(selected ? .isSelected : [])
    }

    @ViewBuilder
    private var paint: some View {
        ViewThatFits(in: .horizontal) {
            paintTools(cell: 60)
            paintTools(cell: 48)
        }

        ColorEditor(title: "Brush", color: viewModel.selectedBrush, palette: viewModel.paletteSwatches) { color, _ in
            viewModel.selectedBrush = color
        }
        Options(values: PaintMotion.allCases, selection: viewModel.paintMotion, title: \.shortLabel) {
            viewModel.paintMotion = $0
            viewModel.applyCustomPaint()
        }
        if viewModel.paintMotion != .static {
            BulbSlider("Motion speed", level: viewModel.paintSpeed) {
                viewModel.paintSpeed = $0
                viewModel.applyCustomPaint(debounced: true)
            }
        }
    }

    /// The grid matches the LED view in the preview, and the tools line up with its rows.
    private func paintTools(cell: CGFloat) -> some View {
        HStack(spacing: 14) {
            LazyVGrid(columns: Array(repeating: GridItem(.fixed(cell), spacing: 8), count: 3), spacing: 8) {
                ForEach(BulbHardware.rowMajorWireIndices, id: \.self) { index in
                    let color = viewModel.paintLeds[index]
                    let name = BulbHardware.ledDesignators[index]
                    Button {
                        viewModel.paintLed(wireIndex: index)
                    } label: {
                        Text(name.dropFirst(3))
                            .font(.subheadline.weight(.medium))
                            .foregroundStyle(color.previewLuminance > 0.53 ? Color.black : .white)
                            .frame(width: cell, height: cell)
                            .background(Chip(color: color, shape: RoundedRectangle(cornerRadius: 14)))
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(name)
                    .accessibilityValue(color == .black ? "Off" : LightMode.solid(color: color).label(palette: viewModel.paletteSwatches))
                }
            }
            .frame(width: cell * 3 + 16)
            .tray(cornerRadius: 22, padding: 8)
            VStack(spacing: 8) {
                Button { viewModel.selectedBrush = .black } label: { tool("Eraser", height: cell) }
                    .buttonStyle(ControlButtonStyle(selected: viewModel.selectedBrush == .black))
                Button { viewModel.fillAllPaint() } label: { tool("Fill all", height: cell) }
                Button { viewModel.clearPaint() } label: { tool("Clear", height: cell) }
            }
            .buttonStyle(ControlButtonStyle())
        }
    }

    private func tool(_ title: String, height: CGFloat) -> some View {
        Text(title).lineLimit(1).minimumScaleFactor(0.7).frame(maxWidth: .infinity, minHeight: height)
    }
}
