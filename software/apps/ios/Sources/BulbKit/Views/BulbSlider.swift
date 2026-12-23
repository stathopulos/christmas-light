import SwiftUI

/// A labeled slider with a native accessibility representation. Use a gradient
/// for color controls and a filled track for scalar values.
struct BulbSlider: View {
    let title: String
    let value: Double
    let range: ClosedRange<Double>
    let step: Double
    let readout: String
    let gradient: [Color]
    let primary: Bool
    let update: (Double) -> Void
    @Environment(\.dynamicTypeSize) private var typeSize

    init(_ title: String, value: Double, in range: ClosedRange<Double>, step: Double = 1,
         readout: String, gradient: [Color] = [], primary: Bool = false, update: @escaping (Double) -> Void) {
        self.title = title
        self.value = value
        self.range = range
        self.step = step
        self.readout = readout
        self.gradient = gradient
        self.primary = primary
        self.update = update
    }

    init(_ title: String, level: UInt8, gradient: [Color] = [], primary: Bool = false, update: @escaping (UInt8) -> Void) {
        self.init(title, value: Double(level), in: 0...255,
                  readout: "\(Int((Double(level) * 100 / 255).rounded()))%", gradient: gradient, primary: primary) {
            update(UInt8($0.rounded()))
        }
    }

    var body: some View {
        VStack(spacing: 0) {
            let layout = typeSize.isAccessibilitySize
                ? AnyLayout(VStackLayout(alignment: .leading, spacing: 4))
                : AnyLayout(HStackLayout(spacing: 6))
            layout {
                if primary && !typeSize.isAccessibilitySize { Image(systemName: "sun.max") }
                Text(title)
                if !typeSize.isAccessibilitySize { Spacer() }
                Text(readout)
                    .monospacedDigit()
                    .foregroundStyle(primary ? Color.white : BulbTheme.muted)
            }
            .font(primary ? .body.weight(.medium) : .subheadline.weight(.medium))
            .frame(maxWidth: .infinity, alignment: .leading)
            .minimumScaleFactor(0.8)

            GeometryReader { geo in
                let thumb: CGFloat = 26
                let span = range.upperBound - range.lowerBound
                let travel = max(geo.size.width - thumb, 1)
                let progress = min(1, max(0, (value - range.lowerBound) / span))
                let x = travel * progress
                let adjust = { (position: CGFloat) in
                    let fraction = min(1, max(0, (position - thumb / 2) / travel))
                    let next = range.lowerBound + (fraction * span / step).rounded() * step
                    if next != value { update(min(range.upperBound, next)) }
                }
                ZStack(alignment: .leading) {
                    if gradient.isEmpty {
                        Capsule().fill(Color(white: 0.23))
                        Capsule().fill(.white).frame(width: x + thumb / 2)
                    } else {
                        Capsule().fill(LinearGradient(colors: gradient, startPoint: .leading, endPoint: .trailing))
                    }
                }
                .frame(height: primary || !gradient.isEmpty ? 14 : 10)
                .overlay(alignment: .leading) {
                    Circle().fill(.white).frame(width: thumb, height: thumb)
                        .shadow(color: .black.opacity(0.28), radius: 2, y: 1)
                        .offset(x: x)
                }
                .frame(height: 44)
                .contentShape(Rectangle())
                .onTapGesture { adjust($0.x) }
                // Let a vertical swipe starting on the track scroll the controls.
                .simultaneousGesture(DragGesture(minimumDistance: 16).onChanged { gesture in
                    guard abs(gesture.translation.width) > abs(gesture.translation.height) else { return }
                    adjust(gesture.location.x)
                })
            }
            .frame(height: 44)
        }
        .accessibilityRepresentation {
            Slider(value: Binding(get: { value }, set: update), in: range, step: step) {
                Text(title)
            }
            .accessibilityValue(readout)
        }
    }
}
