import SwiftUI

/// Tap the diffuser to inspect the nine LEDs in physical board order.
struct BulbHeroCanvas: View {
    @ObservedObject var viewModel: BulbViewModel

    var body: some View {
        Button {
            BulbHaptics.tap()
            viewModel.showLedInspector.toggle()
        } label: {
            VStack(spacing: 0) {
                TimelineView(.animation(minimumInterval: 1 / 30, paused: !viewModel.animatesPreview)) { _ in
                    let light = viewModel.renderFrame().map(Emission.init)
                    let board = viewModel.showLedInspector
                    Canvas { context, size in
                        let scale = min(size.width, size.height) / 320
                        context.translateBy(x: size.width / 2, y: size.height / 2)
                        context.scaleBy(x: scale, y: scale)
                        if board {
                            drawBoard(in: &context, lights: light)
                        } else {
                            drawBulb(in: &context, lights: light)
                        }
                    }
                }
                HStack(spacing: 8) {
                    Text(status)
                    Image(systemName: viewModel.showLedInspector ? "lightbulb" : "square.grid.3x3")
                }
                .font(.footnote.weight(.medium))
                .foregroundStyle(BulbTheme.muted)
                .frame(minHeight: 28)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(viewModel.showLedInspector ? "Show bulb" : "Show 3 by 3 LEDs")
        .accessibilityValue(status)
        .opacity(viewModel.readyForCommands ? 1 : 0.4)
        .disabled(!viewModel.readyForCommands)
    }

    private var status: String {
        if !viewModel.readyForCommands { return viewModel.transportLabel }
        if viewModel.telemetry.isSleeping { return "Sleeping" }
        if !viewModel.state.power { return "Off" }
        return viewModel.state.mode.label(palette: viewModel.paletteSwatches)
    }

    /// The pattern engine has already gamma-corrected PWM. Restore perceptual
    /// brightness separately from hue so saturated colors survive dimming.
    private struct Emission: Equatable {
        let rgb: SIMD3<Double>
        let level: Double

        init(_ pixel: Rgbw) {
            let c = BulbCoreBridge.rgbwToPreviewColor(pixel)
            let peak = max(c.r, c.g, c.b)
            rgb = peak == 0 ? .zero : SIMD3(c.r, c.g, c.b) / peak
            level = pow(peak, 1 / 2.2)
        }

        init(_ lights: [Emission]) {
            let total = lights.reduce(0) { $0 + $1.level }
            rgb = total == 0 ? .zero : lights.reduce(.zero) { $0 + $1.rgb * $1.level } / total
            level = total / Double(BulbHardware.ledCount)
        }

        var hue: Color { Color(red: rgb.x, green: rgb.y, blue: rgb.z) }

        func diffuse(_ amount: Double) -> Color {
            let mixed = SIMD3<Double>(30, 34, 43) / 255 * (1 - amount) + rgb * amount
            return Color(red: mixed.x, green: mixed.y, blue: mixed.z)
        }
    }

    private func drawBoard(in ctx: inout GraphicsContext, lights: [Emission]) {
        for (idx, light) in lights.enumerated() {
            let (x, y) = BulbHardware.ledCoords[idx]
            let center = CGPoint(x: (x - 1) * 84, y: (y - 1) * 84)
            let rect = CGRect(x: center.x - 37, y: center.y - 37, width: 74, height: 74)
            ctx.fill(Path(roundedRect: rect, cornerRadius: 16), with: .color(light.diffuse(light.level)))
            let luminance = (light.rgb.x * 0.3 + light.rgb.y * 0.6 + light.rgb.z * 0.1) * light.level
            let label = Text(BulbHardware.ledDesignators[idx].dropFirst(3))
                .font(.system(size: 16, weight: .medium))
                .foregroundColor(luminance > 0.53 ? .black : .white)
            ctx.draw(label, at: center)
        }
    }

    private func drawBulb(in ctx: inout GraphicsContext, lights: [Emission]) {
        let glow = Emission(lights)
        let level = glow.level
        let hue = glow.hue

        func radial(_ ctx: inout GraphicsContext, _ x: CGFloat, _ y: CGFloat, _ radius: CGFloat,
                    _ colors: [Gradient.Stop], aspect: CGFloat = 1) {
            var layer = ctx
            layer.translateBy(x: x, y: y)
            layer.scaleBy(x: 1, y: aspect)
            let bounds = CGRect(x: -radius, y: -radius, width: radius * 2, height: radius * 2)
            layer.fill(Path(bounds), with: .radialGradient(Gradient(stops: colors), center: .zero,
                                                          startRadius: 0, endRadius: radius))
        }

        radial(&ctx, 0, 118, 150, [
            .init(color: hue.opacity(level * 0.31), location: 0),
            .init(color: hue.opacity(level * 0.10), location: 0.5),
            .init(color: hue.opacity(0), location: 1),
        ], aspect: 0.19)
        radial(&ctx, 0, -7, 152, [
            .init(color: hue.opacity(level * 0.75), location: 0),
            .init(color: hue.opacity(level * 0.39), location: 0.4),
            .init(color: hue.opacity(level * 0.105), location: 0.69),
            .init(color: hue.opacity(0), location: 1),
        ])
        radial(&ctx, 0, 121, 82, [
            .init(color: .black.opacity(0.93), location: 0),
            .init(color: .black.opacity(0.60), location: 0.55),
            .init(color: .black.opacity(0), location: 1),
        ], aspect: 0.13)

        let glass = Path { path in
            path.move(to: CGPoint(x: 0, y: -133))
            path.addCurve(to: CGPoint(x: 68, y: 2), control1: CGPoint(x: 20, y: -133), control2: CGPoint(x: 68, y: -48))
            path.addCurve(to: CGPoint(x: 39, y: 73), control1: CGPoint(x: 68, y: 46), control2: CGPoint(x: 39, y: 53))
            path.addLine(to: CGPoint(x: -39, y: 73))
            path.addCurve(to: CGPoint(x: -68, y: 2), control1: CGPoint(x: -39, y: 53), control2: CGPoint(x: -68, y: 46))
            path.addCurve(to: CGPoint(x: 0, y: -133), control1: CGPoint(x: -68, y: -48), control2: CGPoint(x: -20, y: -133))
        }
        ctx.fill(glass, with: .color(glow.diffuse(1 - pow(1 - level, 2))))
        ctx.stroke(glass, with: .color(level > 0 ? hue.opacity(level * 0.8) : .white.opacity(0.16)), lineWidth: 1.5)
        var clipped = ctx
        clipped.clip(to: glass)
        if lights.contains(where: { $0 != lights.first }) {
            for (idx, light) in lights.enumerated() {
                let (x, y) = BulbHardware.ledCoords[idx]
                radial(&clipped, CGFloat(x - 1) * 46, CGFloat(y - 1) * 58 - 20, 90, [
                    .init(color: light.hue.opacity(light.level * 0.95), location: 0),
                    .init(color: light.hue.opacity(light.level * 0.45), location: 0.5),
                    .init(color: light.hue.opacity(0), location: 1),
                ])
            }
        }
        radial(&clipped, -3, -6, 78, [
            .init(color: .white.opacity(0.06 + level * 0.94), location: 0),
            .init(color: .white.opacity(0.015 + level * 0.44), location: 0.62),
            .init(color: .white.opacity(0), location: 0.96),
        ], aspect: 1.56)
        clipped.fill(glass, with: .linearGradient(
            Gradient(colors: [.black.opacity(0), .black.opacity(0.32)]),
            startPoint: CGPoint(x: 0, y: 52), endPoint: CGPoint(x: 0, y: 74)
        ))
        let reflection = Path { path in
            path.move(to: CGPoint(x: -18, y: -96))
            path.addCurve(to: CGPoint(x: -48, y: -16), control1: CGPoint(x: -40, y: -59), control2: CGPoint(x: -55, y: -19))
            path.addCurve(to: CGPoint(x: -18, y: -96), control1: CGPoint(x: -42, y: -12), control2: CGPoint(x: -38, y: -52))
        }
        clipped.fill(reflection, with: .color(.white.opacity(level > 0 ? 0.16 : 0.07)))

        ctx.fill(Path(roundedRect: CGRect(x: -38, y: 67, width: 76, height: 55), cornerRadius: 10),
                 with: .color(Color(white: 0.04)))
        let metal = Gradient(stops: [
            .init(color: Color(white: 0.14), location: 0),
            .init(color: Color(white: 0.27), location: 0.17),
            .init(color: Color(white: 0.38), location: 0.32),
            .init(color: Color(white: 0.23), location: 0.53),
            .init(color: Color(white: 0.11), location: 0.86),
            .init(color: Color(white: 0.27), location: 1),
        ])
        let ribs: [(CGFloat, CGFloat, CGFloat)] = [(66,44,14), (81,40,9), (91,40,9), (101,40,9), (111,37,8)]
        for (y, half, height) in ribs {
            let rib = Path(roundedRect: CGRect(x: -half, y: y, width: 2 * half, height: height), cornerRadius: 4)
            ctx.fill(rib, with: .linearGradient(metal, startPoint: CGPoint(x: -44, y: 0), endPoint: CGPoint(x: 44, y: 0)))
            let ridge = Gradient(stops: [
                .init(color: hue.opacity(level * 0.44), location: 0),
                .init(color: .clear, location: 0.24),
                .init(color: .black.opacity(0.60), location: 1),
            ])
            ctx.fill(rib, with: .linearGradient(ridge, startPoint: CGPoint(x: 0, y: y), endPoint: CGPoint(x: 0, y: y + height)))
        }
    }
}
