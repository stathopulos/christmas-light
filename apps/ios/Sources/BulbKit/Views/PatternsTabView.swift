import SwiftUI

struct PatternsTabView: View {
    @ObservedObject var viewModel: BulbViewModel
    @State private var endpoint: WritableKeyPath<PatternParams, Rgbw>?
    @Environment(\.dynamicTypeSize) private var typeSize

    var body: some View {
        VStack(spacing: 16) {
            let columns = Array(repeating: GridItem(.flexible(), spacing: 8), count: typeSize.isAccessibilitySize ? 2 : 4)
            LazyVGrid(columns: columns, spacing: 8) {
                ForEach(BuiltinPattern.animatedCases) { pattern in
                    let selected = viewModel.activeBuiltinPattern == pattern
                    Button {
                        BulbHaptics.tap()
                        endpoint = nil
                        viewModel.selectBuiltinPattern(pattern)
                    } label: {
                        VStack(spacing: 9) {
                            Image(systemName: pattern.symbolName)
                                .font(.title3)
                                .foregroundStyle(pattern.tint)
                                .frame(height: 24)
                            Text(pattern.displayName)
                                .font(.footnote.weight(.medium))
                                .minimumScaleFactor(0.8)
                                .foregroundStyle(selected ? Color.white : BulbTheme.muted)
                        }
                        .frame(maxWidth: .infinity, minHeight: 74)
                        .background(BulbTheme.raised, in: RoundedRectangle(cornerRadius: 12))
                        .overlay {
                            if selected { RoundedRectangle(cornerRadius: 12).strokeBorder(.white, lineWidth: 1.5) }
                        }
                    }
                    .buttonStyle(.plain)
                    .accessibilityAddTraits(selected ? .isSelected : [])
                }
            }

            if let pattern = viewModel.activeBuiltinPattern, pattern != .solid {
                let params = viewModel.activePatternParams
                VStack(spacing: 8) {
                    BulbSlider("Speed", level: params.speed) { change(\.speed, $0) }
                    BulbSlider(pattern == .christmas ? "Fade sharpness" : "Intensity", level: params.intensity) {
                        change(\.intensity, $0)
                    }
                    HStack(spacing: 8) {
                        if pattern != .rainbow {
                            colorButton("Primary", \.primary)
                            colorButton("Accent", \.secondary)
                        }
                        Spacer(minLength: 0)
                        Button("Reset") {
                            viewModel.updatePatternParams(BulbCoreBridge.defaultPatternParams(for: pattern), debounced: false)
                        }
                        .buttonStyle(.plain)
                        .font(.subheadline)
                        .foregroundStyle(BulbTheme.accent)
                        .frame(minHeight: 44)
                    }
                    if let endpoint, pattern != .rainbow {
                        Divider()
                        ColorEditor(title: endpoint == \.primary ? "Primary" : "Accent",
                                    color: params[keyPath: endpoint], palette: viewModel.paletteSwatches) { color, debounce in
                            var next = viewModel.activePatternParams
                            next[keyPath: endpoint] = color
                            viewModel.updatePatternParams(next, debounced: debounce)
                        }
                    }
                }
            }
        }
    }

    private func colorButton(_ title: String, _ key: WritableKeyPath<PatternParams, Rgbw>) -> some View {
        Button {
            endpoint = endpoint == key ? nil : key
        } label: {
            HStack {
                Chip(color: viewModel.activePatternParams[keyPath: key].previewColor, shape: Circle())
                    .frame(width: 20, height: 20)
                Text(title).minimumScaleFactor(0.8)
            }
        }
        .buttonStyle(ControlButtonStyle(selected: endpoint == key))
    }

    private func change<Value>(_ key: WritableKeyPath<PatternParams, Value>, _ value: Value) {
        var params = viewModel.activePatternParams
        params[keyPath: key] = value
        viewModel.updatePatternParams(params)
    }
}

private extension BuiltinPattern {
    var tint: Color {
        switch self {
        case .solid: return .white
        case .fire: return .orange
        case .candle: return BulbTheme.accent
        case .breathe: return Color(red: 0.7, green: 0.68, blue: 0.98)
        case .twinkle: return .yellow
        case .rainbow: return Color(red: 1, green: 0.6, blue: 0.77)
        case .aurora: return .mint
        case .christmas: return Color(red: 0.6, green: 0.86, blue: 0.58)
        case .snowfall: return Color(red: 0.67, green: 0.82, blue: 1)
        }
    }
}
