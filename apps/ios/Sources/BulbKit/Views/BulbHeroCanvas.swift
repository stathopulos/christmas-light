import SwiftUI

/// Live 60fps matte circular diffuser preview driven directly by Rust `PatternEngine` pixels,
/// with perceptual inverse-gamma dimming (colors gracefully lose light intensity into the
/// matte diffuser instead of muddying toward black), tap-to-toggle 3x3 LED PCB view, and a
/// classic matte iOS-style brightness slider.
public struct BulbHeroCanvas: View {
    @ObservedObject var viewModel: BulbViewModel

    public init(viewModel: BulbViewModel) {
        self.viewModel = viewModel
    }

    public var body: some View {
        VStack(spacing: 12) {
            TimelineView(.animation(minimumInterval: 1.0 / 60.0)) { context in
                let frame = viewModel.renderFrame(at: context.date)
                let isLit = viewModel.state.power && !viewModel.telemetry.isSleeping && viewModel.state.brightness > 0

                ZStack {
                    Canvas { ctx, size in
                        drawHeroStage(
                            in: &ctx,
                            size: size,
                            frame: frame,
                            isLit: isLit,
                            isSleeping: viewModel.telemetry.isSleeping,
                            showBoard: viewModel.showLedInspector
                        )
                    }
                    .frame(height: 158)
                    .contentShape(Rectangle())
                    .onTapGesture {
                        BulbHaptics.tap()
                        withAnimation(.easeInOut(duration: 0.2)) {
                            viewModel.showLedInspector.toggle()
                        }
                    }

                    VStack {
                        HStack(alignment: .center) {
                            if viewModel.telemetry.isSleeping {
                                HStack(spacing: 4) {
                                    Image(systemName: "moon.zzz.fill")
                                        .font(.system(size: 10, weight: .semibold))
                                    Text("ZZZ")
                                        .font(.system(size: 11, weight: .bold, design: .monospaced))
                                }
                                .foregroundStyle(Color(red: 0.70, green: 0.78, blue: 0.95))
                                .padding(.horizontal, 8)
                                .padding(.vertical, 5)
                                .background(BulbTheme.surfaceSubtle, in: RoundedRectangle(cornerRadius: 4, style: .continuous))
                                .overlay(RoundedRectangle(cornerRadius: 4, style: .continuous).strokeBorder(BulbTheme.border, lineWidth: 1))
                            } else if viewModel.telemetry.sleepRemainingSecs > 0 {
                                HStack(spacing: 4) {
                                    Image(systemName: "moon.fill")
                                        .font(.system(size: 10, weight: .semibold))
                                    Text(BulbViewModel.formatCountdown(viewModel.telemetry.sleepRemainingSecs))
                                        .font(.system(size: 11, weight: .semibold, design: .monospaced))
                                }
                                .foregroundStyle(.white.opacity(0.86))
                                .padding(.horizontal, 8)
                                .padding(.vertical, 5)
                                .background(BulbTheme.surfaceSubtle, in: RoundedRectangle(cornerRadius: 4, style: .continuous))
                                .overlay(RoundedRectangle(cornerRadius: 4, style: .continuous).strokeBorder(BulbTheme.border, lineWidth: 1))
                            }

                            Spacer()

                            Button {
                                BulbHaptics.tap()
                                withAnimation(.easeInOut(duration: 0.2)) {
                                    viewModel.showLedInspector.toggle()
                                }
                            } label: {
                                Image(systemName: viewModel.showLedInspector ? "square.fill" : "square.grid.3x3.fill")
                                    .font(.system(size: 13, weight: .semibold))
                                    .foregroundStyle(.white.opacity(0.78))
                                    .frame(width: 30, height: 30)
                                    .background(BulbTheme.surfaceSubtle, in: RoundedRectangle(cornerRadius: 4, style: .continuous))
                                    .overlay(
                                        RoundedRectangle(cornerRadius: 4, style: .continuous)
                                            .strokeBorder(BulbTheme.border, lineWidth: 1)
                                    )
                            }
                            .buttonStyle(.plain)
                            .accessibilityLabel(viewModel.showLedInspector ? "Diffuser View" : "3x3 LED Board")
                        }
                        Spacer()
                    }
                    .frame(height: 158)
                }
            }

            // Classic matte iOS Brightness slider (aligned 22pt icon + 46pt readout)
            HStack(spacing: 12) {
                Image(systemName: "sun.max.fill")
                    .font(.system(size: 15, weight: .semibold))
                    .foregroundStyle(.white.opacity(0.68))
                    .frame(width: 22, alignment: .center)

                MatteSlider(
                    value: Binding(
                        get: { Double(viewModel.state.brightness) },
                        set: { viewModel.setBrightness(UInt8($0.rounded()), debounced: true) }
                    ),
                    in: 0...255,
                    step: 1,
                    tint: Color.white.opacity(0.88)
                )

                Text("\(Int((Double(viewModel.state.brightness) / 255.0 * 100.0).rounded()))%")
                    .font(.system(size: 12, weight: .semibold, design: .monospaced))
                    .foregroundStyle(.white.opacity(0.72))
                    .frame(width: 46, alignment: .trailing)
            }
        }
    }

    // MARK: - Perceptual Light Emission Math

    /// Recover pure normalized hue and perceptual intensity (`peak^(1/2.2)`) from a gamma8-scaled
    /// hardware PWM `Rgbw` pixel so sRGB screens don't double-gamma dim colors into muddy black.
    private func pixelHueAndIntensity(_ px: Rgbw) -> (hue: (r: Double, g: Double, b: Double), intensity: Double) {
        let rgb = BulbCoreBridge.rgbwToPreviewColor(px)
        let peak = max(rgb.r, max(rgb.g, rgb.b))
        guard peak > 0.0005 else {
            return ((0, 0, 0), 0)
        }
        let hr = min(rgb.r / peak, 1.0)
        let hg = min(rgb.g / peak, 1.0)
        let hb = min(rgb.b / peak, 1.0)
        let perceptual = min(max(pow(peak, 1.0 / 2.2), 0.0), 1.0)
        return ((hr, hg, hb), perceptual)
    }

    /// Blend pure light hue smoothly over the neutral matte unlit diffuser surface `#1e222b`.
    private func blendOverDiffuser(hue: (r: Double, g: Double, b: Double), intensity: Double) -> Color {
        let baseR = 30.0 / 255.0
        let baseG = 34.0 / 255.0
        let baseB = 43.0 / 255.0
        let t = min(max(intensity, 0.0), 1.0)
        return Color(
            red: baseR + (hue.r - baseR) * t,
            green: baseG + (hue.g - baseG) * t,
            blue: baseB + (hue.b - baseB) * t
        )
    }

    // MARK: - Matte Canvas Rendering

    private func drawHeroStage(
        in ctx: inout GraphicsContext,
        size: CGSize,
        frame: [Rgbw],
        isLit: Bool,
        isSleeping: Bool,
        showBoard: Bool
    ) {
        let cx = size.width / 2
        let cy = size.height / 2
        let side = min(min(size.width, size.height) * 0.84, 134)
        let tileRect = CGRect(
            x: cx - side / 2,
            y: cy - side / 2,
            width: side,
            height: side
        )

        if showBoard {
            ctx.fill(
                Path(roundedRect: tileRect, cornerRadius: 6),
                with: .color(Color(red: 0.08, green: 0.09, blue: 0.11))
            )
            ctx.stroke(
                Path(roundedRect: tileRect, cornerRadius: 6),
                with: .color(Color(red: 0.18, green: 0.20, blue: 0.24)),
                lineWidth: 1.2
            )

            let spacing = side * 0.285
            var trace = Path()
            for idx in 0..<BulbHardware.ledCount {
                let pt = ledPoint(wireIndex: idx, center: CGPoint(x: cx, y: cy), spacing: spacing)
                if idx == 0 { trace.move(to: pt) } else { trace.addLine(to: pt) }
            }
            ctx.stroke(trace, with: .color(Color(red: 0.17, green: 0.19, blue: 0.24)), lineWidth: 1.4)

            let cell = side * 0.22
            for idx in 0..<BulbHardware.ledCount {
                let px = idx < frame.count ? frame[idx] : .black
                let (hue, lum) = pixelHueAndIntensity(px)
                let pt = ledPoint(wireIndex: idx, center: CGPoint(x: cx, y: cy), spacing: spacing)
                let ledLit = isLit && lum > 0.02

                let chipRect = CGRect(x: pt.x - cell / 2, y: pt.y - cell / 2, width: cell, height: cell)
                ctx.fill(
                    Path(roundedRect: chipRect, cornerRadius: 3),
                    with: .color(ledLit ? blendOverDiffuser(hue: hue, intensity: lum) : Color(red: 0.13, green: 0.14, blue: 0.18))
                )
                ctx.stroke(
                    Path(roundedRect: chipRect, cornerRadius: 3),
                    with: .color(ledLit ? .white.opacity(0.22) : Color(red: 0.19, green: 0.21, blue: 0.26)),
                    lineWidth: 1
                )

                if let des = BulbHardware.indexToDesignator(idx) {
                    let shortNum = des.replacingOccurrences(of: "LED", with: "")
                    let perceivedLuma = (0.2126 * hue.r + 0.7152 * hue.g + 0.0722 * hue.b) * lum
                    let label = Text(shortNum)
                        .font(.system(size: 9.5, weight: .bold, design: .monospaced))
                        .foregroundColor(perceivedLuma > 0.55 && ledLit ? Color.black.opacity(0.84) : .white.opacity(0.78))
                    ctx.draw(label, at: pt, anchor: .center)
                }
            }
            return
        }

        // Matte square diffuser tile with clean perceptual fade into the neutral diffuser
        let tilePath = Path(roundedRect: tileRect, cornerRadius: 6)

        // Compute weighted perceptual average across all 9 LEDs
        var sumR = 0.0
        var sumG = 0.0
        var sumB = 0.0
        var sumLum = 0.0
        for px in frame {
            let (hue, lum) = pixelHueAndIntensity(px)
            sumR += hue.r * lum
            sumG += hue.g * lum
            sumB += hue.b * lum
            sumLum += lum
        }
        let avgLum = frame.isEmpty ? 0.0 : sumLum / Double(frame.count)

        if isLit && avgLum > 0.005 {
            let avgHue = (r: sumR / sumLum, g: sumG / sumLum, b: sumB / sumLum)
            ctx.fill(tilePath, with: .color(blendOverDiffuser(hue: avgHue, intensity: avgLum)))

            ctx.drawLayer { clipped in
                clipped.clip(to: tilePath)
                let spacing = side * 0.285
                let spotR = side * 0.52
                for idx in 0..<BulbHardware.ledCount {
                    let px = idx < frame.count ? frame[idx] : .black
                    let (hue, lum) = pixelHueAndIntensity(px)
                    guard lum > 0.005 else { continue }
                    let ledColor = Color(red: hue.r, green: hue.g, blue: hue.b)
                    let pt = ledPoint(wireIndex: idx, center: CGPoint(x: cx, y: cy), spacing: spacing)
                    let rect = CGRect(x: pt.x - spotR, y: pt.y - spotR, width: spotR * 2, height: spotR * 2)
                    clipped.fill(
                        Path(ellipseIn: rect),
                        with: .radialGradient(
                            Gradient(colors: [
                                ledColor.opacity(0.70 * lum),
                                ledColor.opacity(0.24 * lum),
                                ledColor.opacity(0.0),
                            ]),
                            center: pt,
                            startRadius: 0,
                            endRadius: spotR
                        )
                    )
                }
            }
        } else {
            ctx.fill(tilePath, with: .color(Color(red: 30.0 / 255.0, green: 34.0 / 255.0, blue: 43.0 / 255.0)))
            if isSleeping {
                let moon = Text(Image(systemName: "moon.fill"))
                    .font(.system(size: 24, weight: .regular))
                    .foregroundColor(Color(red: 0.56, green: 0.64, blue: 0.82))
                ctx.draw(moon, at: CGPoint(x: cx, y: cy), anchor: .center)
            }
        }

        ctx.stroke(
            tilePath,
            with: .color(isLit && avgLum > 0.02 ? .white.opacity(0.14) : Color(red: 0.18, green: 0.20, blue: 0.24)),
            lineWidth: 1.25
        )
    }

    private func ledPoint(wireIndex: Int, center: CGPoint, spacing: CGFloat) -> CGPoint {
        let xy = BulbHardware.indexToXY(wireIndex) ?? (1, 1)
        let dx = CGFloat(xy.x - 1) * spacing
        let dy = CGFloat(xy.y - 1) * spacing
        return CGPoint(x: center.x + dx, y: center.y + dy)
    }
}
