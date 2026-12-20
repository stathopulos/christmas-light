import SwiftUI

struct BuilderTabView: View {
    @ObservedObject var viewModel: BulbViewModel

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
                if !playing {
                    Button("Play") {
                        if viewModel.builderSubmode == .sequence { viewModel.applyCustomSequence() }
                        else { viewModel.applyCustomPaint() }
                    }
                    .buttonStyle(ControlButtonStyle())
                }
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
            LazyVGrid(columns: [GridItem(.adaptive(minimum: 44), spacing: 6)], alignment: .leading) {
                ForEach(viewModel.sequenceStops.indices, id: \.self) { i in
                    Button {
                        viewModel.selectedStopIndex = i
                    } label: {
                        Swatch(color: viewModel.sequenceStops[i].color.previewColor, selected: index == i)
                            .frame(width: 44, height: 44)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Step \(i + 1)")
                    .accessibilityAddTraits(index == i ? .isSelected : [])
                }
                if viewModel.sequenceStops.count < BulbHardware.maxCustomStops {
                    Button {
                        viewModel.addSequenceStop()
                    } label: {
                        Image(systemName: "plus")
                            .frame(width: 44, height: 44)
                            .overlay(Circle().strokeBorder(BulbTheme.muted, style: StrokeStyle(dash: [4])))
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Add step")
                }
            }
            HStack {
                ColorWell(title: "Step color", color: stop.color) { viewModel.updateSelectedStopColor($0) }
                    .frame(maxWidth: 156)
                Spacer()
                if viewModel.sequenceStops.count > 1 {
                    Button("Remove step") { viewModel.removeSequenceStop(at: index) }
                        .font(.subheadline)
                        .foregroundStyle(BulbTheme.accent)
                        .buttonStyle(.plain)
                        .frame(minHeight: 44)
                }
            }
            Palette(colors: viewModel.paletteSwatches, selected: stop.color) { _, color in
                viewModel.updateSelectedStopColor(color)
            }
            BulbSlider("Step duration", value: Double(stop.durationDs), in: 1...100,
                       readout: String(format: "%.1f s", Double(stop.durationDs) / 10)) {
                viewModel.updateSelectedStopDuration(ds: UInt16($0))
            }
            Options(values: TransitionMode.allCases, selection: viewModel.sequenceTransition, title: \.shortLabel) {
                viewModel.sequenceTransition = $0
                viewModel.applyCustomSequence()
            }
            BulbSlider("Sequence speed", level: viewModel.sequenceSpeed) {
                viewModel.sequenceSpeed = $0
                viewModel.applyCustomSequence(debounced: true)
            }
        }
    }

    @ViewBuilder
    private var paint: some View {
        HStack(spacing: 20) {
            LazyVGrid(columns: Array(repeating: GridItem(.fixed(48), spacing: 6), count: 3), spacing: 6) {
                ForEach(BulbHardware.rowMajorWireIndices, id: \.self) { index in
                    let color = viewModel.paintLeds[index]
                    let name = BulbHardware.ledDesignators[index]
                    Button {
                        viewModel.paintLed(wireIndex: index)
                    } label: {
                        Text(name.dropFirst(3))
                            .font(.subheadline.weight(.medium))
                            .foregroundStyle(color.previewLuminance > 0.53 ? Color.black : .white)
                            .frame(width: 48, height: 48)
                            .background(color.previewColor, in: RoundedRectangle(cornerRadius: 12))
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(name)
                    .accessibilityValue(color == .black ? "Off" : LightMode.solid(color: color).label(palette: viewModel.paletteSwatches))
                }
            }
            .frame(width: 156)
            VStack(spacing: 6) {
                ColorWell(title: "Brush", color: viewModel.selectedBrush) { viewModel.selectedBrush = $0 }
                Button { viewModel.selectedBrush = .black } label: { Text("Eraser").frame(maxWidth: .infinity) }
                    .buttonStyle(ControlButtonStyle(selected: viewModel.selectedBrush == .black))
                Button { viewModel.fillAllPaint() } label: { Text("Fill all").frame(maxWidth: .infinity) }
                Button { viewModel.clearPaint() } label: { Text("Clear").frame(maxWidth: .infinity) }
            }
            .frame(maxWidth: 120)
            .buttonStyle(ControlButtonStyle())
        }

        Palette(colors: viewModel.paletteSwatches, selected: viewModel.selectedBrush) { _, color in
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
}
