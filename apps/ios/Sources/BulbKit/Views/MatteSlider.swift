import SwiftUI

/// Classic matte iOS-style tactile slider (thin rounded track + solid matte white circular thumb,
/// no Liquid Glass transparency/refraction). Supports either a solid fill tint or a full-track gradient.
public struct MatteSlider: View {
    @Binding var value: Double
    let range: ClosedRange<Double>
    let step: Double?
    let tint: Color
    let trackGradient: LinearGradient?

    @State private var isDragging = false

    public init(
        value: Binding<Double>,
        in range: ClosedRange<Double>,
        step: Double? = nil,
        tint: Color = Color(white: 0.90),
        trackGradient: LinearGradient? = nil
    ) {
        self._value = value
        self.range = range
        self.step = step
        self.tint = tint
        self.trackGradient = trackGradient
    }

    public var body: some View {
        GeometryReader { geo in
            let thumbSize: CGFloat = 22
            let width = max(geo.size.width, thumbSize)
            let travel = max(width - thumbSize, 1)
            let span = max(range.upperBound - range.lowerBound, 1e-6)
            let norm = min(max((value - range.lowerBound) / span, 0), 1)
            let thumbCenterX = thumbSize * 0.5 + norm * travel
            let midY = geo.size.height * 0.5

            ZStack(alignment: .leading) {
                if let gradient = trackGradient {
                    Capsule()
                        .fill(gradient)
                        .frame(height: 5)
                } else {
                    Capsule()
                        .fill(Color.white.opacity(0.16))
                        .frame(height: 4)

                    Capsule()
                        .fill(tint)
                        .frame(width: max(4, thumbCenterX), height: 4)
                }

                Circle()
                    .fill(Color.white)
                    .frame(width: thumbSize, height: thumbSize)
                    .shadow(color: .black.opacity(0.32), radius: 2, y: 1)
                    .scaleEffect(isDragging ? 1.06 : 1.0)
                    .position(x: thumbCenterX, y: midY)
                    .animation(.easeOut(duration: 0.08), value: isDragging)
            }
            .frame(height: geo.size.height)
            .contentShape(Rectangle())
            .gesture(
                DragGesture(minimumDistance: 0)
                    .onChanged { gesture in
                        if !isDragging {
                            isDragging = true
                        }
                        let rawNorm = (gesture.location.x - thumbSize * 0.5) / travel
                        let clamped = min(max(rawNorm, 0), 1)
                        var next = range.lowerBound + clamped * span
                        if let step, step > 0 {
                            next = (next / step).rounded() * step
                            next = min(max(next, range.lowerBound), range.upperBound)
                        }
                        if next != value {
                            value = next
                        }
                    }
                    .onEnded { _ in
                        isDragging = false
                    }
            )
        }
        .frame(height: 30)
    }
}
