import SwiftUI

#if os(iOS)
import UIKit
#endif

enum BulbHaptics {
    @MainActor
    static func tap() {
        #if os(iOS)
        UIImpactFeedbackGenerator(style: .light).impactOccurred()
        #endif
    }
}

enum BulbTheme {
    static let surface = Color(red: 17/255, green: 17/255, blue: 19/255)
    static let raised = Color(white: 0.145)
    static let selected = Color(white: 0.24)
    static let muted = Color(white: 0.69)
    static let accent = Color(red: 1, green: 0.86, blue: 0.67)

    static let whites: [(kelvin: UInt16, label: String, tint: Color)] = [
        (2200, "Amber", Color(red: 1, green: 0.71, blue: 0.34)),
        (2800, "Warm", Color(red: 1, green: 0.85, blue: 0.62)),
        (3200, "Soft", Color(red: 1, green: 0.95, blue: 0.85)),
        (4500, "Natural", Color(red: 0.95, green: 0.96, blue: 1)),
        (6500, "Cool", Color(red: 0.75, green: 0.87, blue: 1)),
    ]
    static let names = [
        "Candlelight", "Warm white", "Frost", "Red", "Amber", "Gold",
        "Green", "Mint", "Ice blue", "Indigo", "Magenta", "Pink",
    ]
}

extension LightMode {
    func label(palette: [Rgbw]) -> String {
        switch self {
        case let .solid(color):
            if color == .black { return "Off" }
            if let k = color.whiteTemperature {
                switch k {
                case ...2400: return "Amber white"
                case ..<3100: return "Warm white"
                case ..<4000: return "Soft white"
                case ..<5500: return "Natural white"
                default: return "Cool white"
                }
            }
            if let i = palette.firstIndex(of: color) { return BulbTheme.names[i] }
            return "Custom color"
        case let .builtin(pattern, _): return pattern.displayName
        case .custom(.sequence): return "Sequence"
        case .custom(.paint3x3): return "Painted LEDs"
        }
    }
}

struct ControlButtonStyle: ButtonStyle {
    var selected = false

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.subheadline.weight(.medium))
            .padding(.horizontal, 14)
            .frame(minHeight: 44)
            .background(selected ? BulbTheme.selected : BulbTheme.raised, in: RoundedRectangle(cornerRadius: 12))
            .overlay {
                if selected { RoundedRectangle(cornerRadius: 12).strokeBorder(.white, lineWidth: 1.5) }
            }
            .opacity(configuration.isPressed ? 0.65 : 1)
    }
}

struct Options<Value: Hashable>: View {
    let values: [Value]
    let selection: Value?
    let title: (Value) -> String
    let choose: (Value) -> Void
    @Environment(\.dynamicTypeSize) private var typeSize

    var body: some View {
        let count = typeSize >= .accessibility3 ? 1 : (typeSize.isAccessibilitySize ? 2 : values.count)
        LazyVGrid(columns: Array(repeating: GridItem(.flexible(), spacing: 0), count: count), spacing: 2) {
            ForEach(values, id: \.self) { value in
                let selected = selection == value
                Button {
                    BulbHaptics.tap()
                    choose(value)
                } label: {
                    Text(title(value))
                        .font(.subheadline.weight(.medium))
                        .minimumScaleFactor(0.78)
                        .foregroundStyle(selected ? Color.white : BulbTheme.muted)
                        .frame(maxWidth: .infinity, minHeight: 40)
                        .background(selected ? BulbTheme.selected : Color.clear, in: RoundedRectangle(cornerRadius: 12))
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityAddTraits(selected ? .isSelected : [])
            }
        }
        .padding(4)
        .background(BulbTheme.raised, in: RoundedRectangle(cornerRadius: 16))
    }
}

struct Swatch: View {
    let color: Color
    let selected: Bool
    var size: CGFloat = 36

    var body: some View {
        Circle().fill(color)
            .frame(width: size, height: size)
            .overlay {
                if selected { Circle().stroke(.white, lineWidth: 2).padding(-4) }
            }
    }
}

struct Palette: View {
    let colors: [Rgbw]
    let selected: Rgbw?
    let choose: (Int, Rgbw) -> Void

    var body: some View {
        LazyVGrid(columns: Array(repeating: GridItem(.flexible(), spacing: 1), count: 6), spacing: 6) {
            ForEach(colors.indices, id: \.self) { index in
                let color = colors[index]
                Button {
                    BulbHaptics.tap()
                    choose(index, color)
                } label: {
                    Swatch(color: color.previewColor, selected: color == selected)
                        .frame(maxWidth: .infinity, minHeight: 44)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel(BulbTheme.names[index])
                .accessibilityAddTraits(color == selected ? .isSelected : [])
            }
        }
    }
}

struct ColorWell: View {
    let title: String
    let color: Rgbw
    let choose: (Rgbw) -> Void
    @Environment(\.self) private var environment

    var body: some View {
        ColorPicker(title, selection: Binding(
            get: { color.previewColor },
            set: { next in
                let rgb = next.resolve(in: environment)
                func byte(_ component: Float) -> UInt8 {
                    UInt8((min(1, max(0, component)) * 255).rounded())
                }
                choose(Rgbw(r: byte(rgb.red), g: byte(rgb.green), b: byte(rgb.blue)))
            }
        ), supportsOpacity: false)
        .font(.subheadline)
        .frame(minHeight: 44)
        .padding(.horizontal, 10)
        .background(BulbTheme.raised, in: RoundedRectangle(cornerRadius: 12))
    }
}
