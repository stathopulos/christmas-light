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
                GeometryReader { geo in
                    // The glow fades out in the extra space around the lamp.
                    // The bulb and the LED grid stay inside its frame.
                    let size = CGSize(width: geo.size.width + 48, height: geo.size.height * 1.5)
                    lamp.frame(width: size.width, height: size.height)
                        .position(x: geo.size.width / 2, y: geo.size.height / 2)
                }
                .allowsHitTesting(false)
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

    private var lamp: some View {
        TimelineView(.animation(minimumInterval: 1 / 30, paused: !viewModel.animatesPreview)) { _ in
            let lights = viewModel.renderFrame().map { Light($0, brightness: viewModel.state.brightness, white: isWhite) }
            let board = viewModel.showLedInspector
            Canvas { context, size in
                let scale = min(size.width / 300, size.height / 435)
                context.translateBy(x: size.width / 2, y: size.height / 2)
                context.scaleBy(x: scale, y: scale)
                if board {
                    drawBoard(in: context, lights: lights)
                } else {
                    drawBulb(in: context, lights: lights, reach: size.width / scale / 2)
                }
            }
        }
    }

    private var status: String {
        if !viewModel.readyForCommands { return viewModel.transportLabel }
        if viewModel.telemetry.isSleeping { return "Sleeping" }
        if !viewModel.state.power { return "Off" }
        return viewModel.state.mode.label(palette: viewModel.paletteSwatches)
    }

    private var isWhite: Bool {
        if case let .solid(color) = viewModel.state.mode { return color.whiteTemperature != nil }
        return false
    }

    // MARK: - Light

    private static let gamma = 2.2
    /// The unlit white shell in a dark room.
    private static let shell = SIMD3(0.27, 0.28, 0.305)
    /// What an unlit LED looks like in the grid.
    private static let unlit = SIMD3<Double>(30, 34, 43) / 255

    /// A display hue with its brightest channel at 1, kept apart from perceptual
    /// brightness so that dimmed colors stay saturated instead of going muddy.
    private struct Light: Equatable {
        let hue: SIMD3<Double>
        let level: Double

        private init(rgb: SIMD3<Double>, level: Double) {
            let peak = rgb.max()
            hue = peak > 0 ? rgb / peak : .zero
            self.level = level
        }

        /// Undo the brightness already applied by the pattern engine, so that a dimmed
        /// pixel converts to the same color as its swatch.
        init(_ pixel: Rgbw, brightness: UInt8, white: Bool) {
            // Identify flashes ignore the brightness setting.
            let peak = Double(max(pixel.r, pixel.g, pixel.b, pixel.w))
            // The engine's brightness table follows a 2.8 curve.
            let scale = max(pow(Double(brightness) / 255, 2.8) * 255, peak, 1)
            let full = { (c: UInt8) in UInt8((Double(c) * 255 / scale).rounded()) }
            let color = Rgbw(r: full(pixel.r), g: full(pixel.g), b: full(pixel.b), w: full(pixel.w))
            let rgb = color.previewRGB(white: white)
            self.init(rgb: rgb, level: pow(rgb.max() * scale / 255, 1 / gamma))
        }

        /// Add up light the way the diffuser does. Averaging display values instead
        /// would turn neighboring red and green LEDs olive rather than yellow.
        init(mixing lights: [Light], weight: (Int) -> Double = { _ in 1 }) {
            var sum = SIMD3<Double>.zero
            var total = 0.0
            for (i, light) in lights.enumerated() {
                let w = weight(i)
                total += w
                let drive = light.hue * light.level
                sum += SIMD3(pow(drive.x, gamma), pow(drive.y, gamma), pow(drive.z, gamma)) * w
            }
            sum /= total
            let rgb = SIMD3(pow(sum.x, 1 / gamma), pow(sum.y, 1 / gamma), pow(sum.z, 1 / gamma))
            self.init(rgb: rgb, level: rgb.max())
        }

        /// The shell where this light shines through it. The shell's own gray fades
        /// out first, or dimmed colors would look dusty.
        var onShell: Color {
            let dark = 1 - level
            return color(mix(shell * dark, hue, 1 - dark * dark))
        }
    }

    private static func mix(_ a: SIMD3<Double>, _ b: SIMD3<Double>, _ t: Double) -> SIMD3<Double> {
        a + (b - a) * t
    }

    private static func color(_ rgb: SIMD3<Double>) -> Color {
        Color(red: rgb.x, green: rgb.y, blue: rgb.z)
    }

    // MARK: - LED grid

    private func drawBoard(in ctx: GraphicsContext, lights: [Light]) {
        for (idx, light) in lights.enumerated() {
            let (x, y) = BulbHardware.ledCoords[idx]
            let center = CGPoint(x: (x - 1) * 84, y: (y - 1) * 84)
            let rect = CGRect(x: center.x - 37, y: center.y - 37, width: 74, height: 74)
            let rgb = Self.mix(Self.unlit, light.hue, light.level)
            ctx.fill(Path(roundedRect: rect, cornerRadius: 16), with: .color(Self.color(rgb)))
            let bright = rgb.x * 0.3 + rgb.y * 0.6 + rgb.z * 0.1 > 0.53
            let label = Text(BulbHardware.ledDesignators[idx].dropFirst(3))
                .font(.system(size: 16, weight: .medium))
                .foregroundColor(bright ? .black : .white)
            ctx.draw(label, at: center)
        }
    }

    // MARK: - Bulb

    /// A blunt tip, full shoulders and sides that run straight into the socket.
    private static let glass = Path { path in
        path.move(to: CGPoint(x: 0, y: -140))
        path.addCurve(to: CGPoint(x: 66, y: 4), control1: CGPoint(x: 25, y: -140), control2: CGPoint(x: 66, y: -62))
        path.addCurve(to: CGPoint(x: 40, y: 76), control1: CGPoint(x: 66, y: 40), control2: CGPoint(x: 50, y: 58))
        path.addLine(to: CGPoint(x: -40, y: 76))
        path.addCurve(to: CGPoint(x: -66, y: 4), control1: CGPoint(x: -50, y: 58), control2: CGPoint(x: -66, y: 40))
        path.addCurve(to: CGPoint(x: 0, y: -140), control1: CGPoint(x: -66, y: -62), control2: CGPoint(x: -25, y: -140))
        path.closeSubpath()
    }

    /// `reach` is the distance from the center to the side of the canvas.
    private func drawBulb(in ctx: GraphicsContext, lights: [Light], reach: CGFloat) {
        let glow = Light(mixing: lights)
        let level = glow.level
        let lit = level > 0
        let hue = Self.color(glow.hue)
        let shade = { (at: Double, alpha: Double) in Gradient.Stop(color: .black.opacity(alpha), location: at) }

        // Light on the air and the ground, then the shadow under the base.
        if lit {
            radial(ctx, y: -14, radius: min(186, reach), color: hue, alpha: 0.52 * level)
            radial(ctx, y: 124, radius: 150, aspect: 0.17, color: hue, alpha: 0.30 * level)
        }
        radial(ctx, y: 123, radius: 66, aspect: 0.13, color: .black, alpha: 0.85)

        ctx.fill(Self.glass, with: .color(glow.onShell))
        var clipped = ctx
        clipped.clip(to: Self.glass)
        if lights.contains(where: { $0 != lights[0] }) {
            drawMixedLight(in: clipped, lights: lights)
        }
        if lit {
            let core = Self.color(Self.mix(glow.hue, .one, 0.66))
            radial(clipped, y: 0, radius: 84, aspect: 1.6, color: core, alpha: 0.92 * level)
        }
        // The shell turns away from the viewer at both sides and above the socket.
        let depth = lit ? 0.55 : 1
        let sides = [(0, 0.30), (0.10, 0.13), (0.26, 0.03), (0.42, 0), (0.62, 0), (0.80, 0.05), (0.92, 0.17), (1, 0.36)]
        clipped.fill(Self.glass, with: .linearGradient(
            Gradient(stops: sides.map { shade($0, $1 * depth) }),
            startPoint: CGPoint(x: -66, y: 0), endPoint: CGPoint(x: 66, y: 0)
        ))
        let neck = [(0, 0), (0.4, 0.08), (0.75, 0.42), (1, 1)]
        clipped.fill(Self.glass, with: .linearGradient(
            Gradient(stops: neck.map { shade($0, $1 * (lit ? 0.30 : 0.45)) }),
            startPoint: CGPoint(x: 0, y: 14), endPoint: CGPoint(x: 0, y: 76)
        ))
        // A soft sheen along the left shoulder, feathered by stacking strokes.
        let shoulder = Path { path in
            path.move(to: CGPoint(x: -22, y: -104))
            path.addCurve(to: CGPoint(x: -50, y: -12), control1: CGPoint(x: -36, y: -82), control2: CGPoint(x: -49, y: -46))
        }
        for (width, alpha) in [(20.0, 0.035), (14, 0.045), (9, 0.05), (4, 0.05)] {
            let sheen = Gradient(stops: [
                .init(color: .white.opacity(0), location: 0),
                .init(color: .white.opacity(alpha * (lit ? 1.5 : 1)), location: 0.35),
                .init(color: .white.opacity(0), location: 1),
            ])
            clipped.stroke(shoulder, with: .linearGradient(
                sheen, startPoint: CGPoint(x: -22, y: -110), endPoint: CGPoint(x: -50, y: -6)
            ), style: StrokeStyle(lineWidth: width, lineCap: .round))
        }
        let rim = lit ? Self.color(Self.mix(glow.hue, .one, 0.45)).opacity(0.05 + 0.35 * level) : .white.opacity(0.14)
        ctx.stroke(Self.glass, with: .color(rim), lineWidth: 1)
        drawSocket(in: ctx, glow: glow)
    }

    /// Let each LED tint its part of the shell and fade into its neighbors.
    /// Narrow strips with vertical gradients cover the shell in any LED order.
    private func drawMixedLight(in ctx: GraphicsContext, lights: [Light]) {
        let strip = 4.0
        let spread = 0.55
        for x in stride(from: -68.0, to: 68, by: strip) {
            let stops = (0...6).map { i in
                let at = Double(i) / 6
                let (gx, gy) = ((x + strip / 2) / 44, (216 * at - 122) / 66)
                let light = Light(mixing: lights) { led in
                    let spot = BulbHardware.ledCoords[led]
                    let (dx, dy) = (Double(spot.x) - 1 - gx, Double(spot.y) - 1 - gy)
                    return exp(-(dx * dx + dy * dy) / (2 * spread * spread))
                }
                return Gradient.Stop(color: light.onShell, location: at)
            }
            // Overlap slightly so no seam shows between strips.
            ctx.fill(Path(CGRect(x: x, y: -142, width: strip + 0.6, height: 222)), with: .linearGradient(
                Gradient(stops: stops), startPoint: CGPoint(x: 0, y: -140), endPoint: CGPoint(x: 0, y: 76)
            ))
        }
    }

    /// Screw threads under a collar, both catching a little of the light above.
    private func drawSocket(in ctx: GraphicsContext, glow: Light) {
        let top = 86.0, pitch = 9.5, turns = 4
        let reflect = { (lit: Double, unlit: Double) in
            glow.level > 0 ? Self.color(glow.hue).opacity(lit * glow.level) : Color.white.opacity(unlit)
        }
        let metal = GraphicsContext.Shading.linearGradient(Gradient(stops: [
            .init(color: Color(red: 0.106, green: 0.106, blue: 0.118), location: 0),
            .init(color: Color(red: 0.235, green: 0.235, blue: 0.255), location: 0.14),
            .init(color: Color(red: 0.408, green: 0.408, blue: 0.435), location: 0.30),
            .init(color: Color(red: 0.290, green: 0.290, blue: 0.314), location: 0.44),
            .init(color: Color(red: 0.165, green: 0.165, blue: 0.180), location: 0.72),
            .init(color: Color(red: 0.110, green: 0.110, blue: 0.122), location: 0.92),
            .init(color: Color(red: 0.216, green: 0.216, blue: 0.231), location: 1),
        ]), startPoint: CGPoint(x: -44, y: 0), endPoint: CGPoint(x: 44, y: 0))

        let barrel = Path { path in
            path.move(to: CGPoint(x: -37, y: top))
            for i in 0..<turns {
                let y = top + Double(i) * pitch
                path.addCurve(to: CGPoint(x: -37, y: y + pitch), control1: CGPoint(x: -41.5, y: y + 1),
                              control2: CGPoint(x: -41.5, y: y + pitch - 2.5))
            }
            path.addLine(to: CGPoint(x: -31, y: 128))
            path.addQuadCurve(to: CGPoint(x: -27, y: 130), control: CGPoint(x: -30, y: 130))
            path.addLine(to: CGPoint(x: 27, y: 130))
            path.addQuadCurve(to: CGPoint(x: 31, y: 128), control: CGPoint(x: 30, y: 130))
            path.addLine(to: CGPoint(x: 37, y: top + Double(turns) * pitch))
            for i in (0..<turns).reversed() {
                let y = top + Double(i) * pitch
                path.addCurve(to: CGPoint(x: 37, y: y), control1: CGPoint(x: 41.5, y: y + pitch - 2.5),
                              control2: CGPoint(x: 41.5, y: y + 1))
            }
            path.closeSubpath()
        }
        ctx.fill(barrel, with: metal)
        var threads = ctx
        threads.clip(to: barrel)
        for i in 0...turns {
            let y = top + Double(i) * pitch - 1
            for (offset, width, color) in [(-1.5, 2.6, Color.black.opacity(0.55)), (1, 1.1, reflect(0.5, 0.10))] {
                threads.stroke(Path { path in
                    path.move(to: CGPoint(x: -44, y: y + offset))
                    path.addQuadCurve(to: CGPoint(x: 44, y: y + offset), control: CGPoint(x: 0, y: y + offset + 7))
                }, with: .color(color), lineWidth: width)
            }
        }

        let collar = Path { path in
            path.move(to: CGPoint(x: -43, y: 71))
            path.addQuadCurve(to: CGPoint(x: 43, y: 71), control: CGPoint(x: 0, y: 77))
            path.addQuadCurve(to: CGPoint(x: 46, y: 75), control: CGPoint(x: 46, y: 71.5))
            path.addLine(to: CGPoint(x: 45, y: 83))
            path.addQuadCurve(to: CGPoint(x: 41, y: 87), control: CGPoint(x: 44.5, y: 86.5))
            path.addQuadCurve(to: CGPoint(x: -41, y: 87), control: CGPoint(x: 0, y: 92))
            path.addQuadCurve(to: CGPoint(x: -45, y: 83), control: CGPoint(x: -44.5, y: 86.5))
            path.addLine(to: CGPoint(x: -46, y: 75))
            path.addQuadCurve(to: CGPoint(x: -43, y: 71), control: CGPoint(x: -46, y: 71.5))
            path.closeSubpath()
        }
        ctx.fill(collar, with: metal)
        ctx.fill(collar, with: .linearGradient(Gradient(stops: [
            .init(color: reflect(0.6, 0.14), location: 0),
            .init(color: reflect(0.05, 0.02), location: 0.4),
            .init(color: .black.opacity(0.45), location: 1),
        ]), startPoint: CGPoint(x: 0, y: 71), endPoint: CGPoint(x: 0, y: 91)))
    }

    /// A glow with an eased falloff, so no edge shows where it ends.
    private func radial(_ ctx: GraphicsContext, y: CGFloat, radius: CGFloat, aspect: CGFloat = 1,
                        color: Color, alpha: Double) {
        var layer = ctx
        layer.translateBy(x: 0, y: y)
        layer.scaleBy(x: 1, y: aspect)
        let falloff = (0...8).map { i in
            let at = Double(i) / 8
            return Gradient.Stop(color: color.opacity(alpha * pow(1 - at * at, 2.6)), location: at)
        }
        let bounds = CGRect(x: -radius, y: -radius, width: radius * 2, height: radius * 2)
        layer.fill(Path(bounds), with: .radialGradient(Gradient(stops: falloff), center: .zero,
                                                      startRadius: 0, endRadius: radius))
    }
}
