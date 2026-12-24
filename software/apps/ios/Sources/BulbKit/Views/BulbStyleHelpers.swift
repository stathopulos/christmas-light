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
    static let tray = Color(red: 26/255, green: 26/255, blue: 29/255)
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
        "Candlelight", "Warm white", "Frost", "Red", "Orange", "Gold",
        "Green", "Mint", "Ice blue", "Indigo", "Magenta", "Pink",
        "Blush", "Peach", "Butter", "Seafoam", "Sky", "Lavender",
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
        case .unknown: return "Newer pattern"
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
    @Namespace private var pill
    @Environment(\.dynamicTypeSize) private var typeSize
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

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
                        .background {
                            if selected {
                                RoundedRectangle(cornerRadius: 12).fill(BulbTheme.selected)
                                    .matchedGeometryEffect(id: "selection", in: pill)
                            }
                        }
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityAddTraits(selected ? .isSelected : [])
            }
        }
        .animation(reduceMotion ? nil : .snappy(duration: 0.28), value: selection)
        .padding(4)
        .background(BulbTheme.raised, in: RoundedRectangle(cornerRadius: 16))
    }
}

/// Softens a bright color slightly and gives it a fine edge, so that it settles
/// against the dark surface around it.
struct Chip<S: InsettableShape>: View {
    let color: Rgbw
    let shape: S

    var body: some View {
        let c = BulbCoreBridge.pickerRGB(color)
        let veil = 0.11 * max(c.r, c.g, c.b)
        shape.fill(Color(red: c.r * 0.86 + veil, green: c.g * 0.86 + veil, blue: c.b * 0.86 + veil))
            .overlay(shape.strokeBorder(.white.opacity(0.18)))
    }
}

extension View {
    /// Groups bright colors on one slightly raised, bordered surface.
    func tray(cornerRadius: CGFloat, padding: CGFloat) -> some View {
        let shape = RoundedRectangle(cornerRadius: cornerRadius)
        return self.padding(padding)
            .background(BulbTheme.tray, in: shape)
            .overlay(shape.strokeBorder(.white.opacity(0.08)))
    }
}

extension View {
    func selectionRing(_ selected: Bool) -> some View {
        overlay {
            if selected { Circle().stroke(.white, lineWidth: 2).padding(-4) }
        }
    }
}

struct Palette: View {
    let colors: ArraySlice<Rgbw>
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
                    Chip(color: color, shape: Circle())
                        .frame(width: 36, height: 36)
                        .selectionRing(color == selected)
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
