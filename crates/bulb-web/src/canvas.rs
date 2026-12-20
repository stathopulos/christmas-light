//! Live light and LED views driven by the shared pattern engine.

use bulb_core::{index_to_designator, index_to_xy, Rgbw, LED_COUNT};
use web_sys::{CanvasRenderingContext2d, HtmlCanvasElement};

/// Live average sRGB color and normalized intensity (`0.0..=1.0`) from a 9-LED frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LiveGlow {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub intensity: f64,
}

/// Convert a linear PWM `Rgbw` pixel (already gamma8-scaled by `PatternEngine`) into:
/// - pure normalized display hue `(r, g, b)` (`0..=255`), and
/// - perceptual light intensity (`0.0..=1.0`) undoing firmware PWM gamma 2.2 so sRGB
///   displays don't double-gamma colors into muddy black.
fn pixel_hue_and_intensity(p: Rgbw) -> ((u8, u8, u8), f64) {
    let (r, g, b) = p.to_srgb_preview();
    let peak = r.max(g).max(b);
    if peak == 0 {
        return ((0, 0, 0), 0.0);
    }
    let scale = 255.0 / peak as f64;
    let hr = (r as f64 * scale).round().min(255.0) as u8;
    let hg = (g as f64 * scale).round().min(255.0) as u8;
    let hb = (b as f64 * scale).round().min(255.0) as u8;
    let perceptual = (peak as f64 / 255.0).powf(1.0 / 2.2).clamp(0.0, 1.0);
    ((hr, hg, hb), perceptual)
}

/// Blend a pure emission hue over the matte unlit diffuser `#1e222b` using perceptual intensity.
fn blend_over_diffuser(hue: (u8, u8, u8), intensity: f64) -> (u8, u8, u8) {
    const BASE: (f64, f64, f64) = (30.0, 34.0, 43.0);
    let t = intensity.clamp(0.0, 1.0);
    (
        (BASE.0 + (hue.0 as f64 - BASE.0) * t)
            .round()
            .clamp(0.0, 255.0) as u8,
        (BASE.1 + (hue.1 as f64 - BASE.1) * t)
            .round()
            .clamp(0.0, 255.0) as u8,
        (BASE.2 + (hue.2 as f64 - BASE.2) * t)
            .round()
            .clamp(0.0, 255.0) as u8,
    )
}

/// Compute average sRGB color and normalized perceptual intensity (`0.0..=1.0`) for UI accenting.
pub fn compute_live_glow(frame: &[Rgbw; LED_COUNT]) -> LiveGlow {
    let mut sr = 0.0;
    let mut sg = 0.0;
    let mut sb = 0.0;
    let mut sum_i = 0.0;
    for &p in frame {
        let ((hr, hg, hb), lum) = pixel_hue_and_intensity(p);
        sr += hr as f64 * lum;
        sg += hg as f64 * lum;
        sb += hb as f64 * lum;
        sum_i += lum;
    }
    let intensity = (sum_i / LED_COUNT as f64).clamp(0.0, 1.0);
    if sum_i < 0.001 {
        LiveGlow {
            r: 235,
            g: 205,
            b: 155,
            intensity: 0.0,
        }
    } else {
        LiveGlow {
            r: (sr / sum_i).round().clamp(0.0, 255.0) as u8,
            g: (sg / sum_i).round().clamp(0.0, 255.0) as u8,
            b: (sb / sum_i).round().clamp(0.0, 255.0) as u8,
            intensity,
        }
    }
}

/// Draw a frosted C9 bulb in a 320-unit square. Its glass scatters the individual
/// LED colors, while the alternate matrix shows the exact physical wire order.
pub fn render_bulb_canvas(
    canvas: &HtmlCanvasElement,
    frame: &[Rgbw; LED_COUNT],
    board: bool,
    dpr: f64,
) {
    let w = (canvas.client_width() as f64 * dpr).round() as u32;
    let h = (canvas.client_height() as f64 * dpr).round() as u32;
    if w == 0 || h == 0 {
        return;
    }
    if canvas.width() != w || canvas.height() != h {
        canvas.set_width(w);
        canvas.set_height(h);
    }
    let Ok(Some(obj)) = canvas.get_context("2d") else {
        return;
    };
    let Ok(ctx) = wasm_bindgen::JsCast::dyn_into::<CanvasRenderingContext2d>(obj) else {
        return;
    };
    let unit = w.min(h) as f64 / 320.0;
    let _ = ctx.set_transform(unit, 0.0, 0.0, unit, w as f64 / 2.0, h as f64 / 2.0);
    let width = w as f64 / unit;
    let height = h as f64 / unit;
    ctx.clear_rect(-width / 2.0, -height / 2.0, width, height);
    if board {
        draw_pcb_matrix(&ctx, frame);
        return;
    }

    let LiveGlow { r, g, b, intensity } = compute_live_glow(frame);
    let lit = intensity > 0.0;
    let color = |a: f64| format!("rgba({r},{g},{b},{})", intensity * a);
    if lit {
        // Ground spill and a halo that follows both brightness and hue.
        ctx.save();
        let _ = ctx.translate(0.0, 118.0);
        let _ = ctx.scale(1.0, 0.19);
        radial(
            &ctx,
            0.0,
            0.0,
            150.0,
            &[(0.0, &color(0.31)), (0.5, &color(0.10)), (1.0, &color(0.0))],
        );
        ctx.restore();
        radial(
            &ctx,
            0.0,
            -7.0,
            152.0,
            &[
                (0.0, &color(0.75)),
                (0.40, &color(0.39)),
                (0.69, &color(0.105)),
                (1.0, &color(0.0)),
            ],
        );
    }

    ctx.save();
    let _ = ctx.translate(0.0, 121.0);
    let _ = ctx.scale(1.0, 0.13);
    radial(
        &ctx,
        0.0,
        0.0,
        82.0,
        &[(0.0, "#000000ee"), (0.55, "#0009"), (1.0, "#0000")],
    );
    ctx.restore();

    // Rounded tip, broad shoulders, and a short neck inside the socket.
    ctx.save();
    ctx.begin_path();
    ctx.move_to(0.0, -133.0);
    ctx.bezier_curve_to(20.0, -133.0, 68.0, -48.0, 68.0, 2.0);
    ctx.bezier_curve_to(68.0, 46.0, 39.0, 53.0, 39.0, 73.0);
    ctx.line_to(-39.0, 73.0);
    ctx.bezier_curve_to(-39.0, 53.0, -68.0, 46.0, -68.0, 2.0);
    ctx.bezier_curve_to(-68.0, -48.0, -20.0, -133.0, 0.0, -133.0);
    ctx.close_path();
    // Let a bright emitter approach its display hue before adding the soft center.
    let base = blend_over_diffuser((r, g, b), 1.0 - (1.0 - intensity).powi(2));
    ctx.set_fill_style_str(&format!("rgb({},{},{})", base.0, base.1, base.2));
    ctx.fill();
    let edge = color(0.8);
    ctx.set_stroke_style_str(if lit { &edge } else { "#ffffff28" });
    ctx.set_line_width(1.5);
    ctx.stroke();
    ctx.clip();

    if lit && frame.iter().any(|p| *p != frame[0]) {
        for (idx, &px) in frame.iter().enumerate() {
            let ((rr, gg, bb), lum) = pixel_hue_and_intensity(px);
            let (x, y) = index_to_xy(idx).unwrap_or((1, 1));
            let spot = |a: f64| format!("rgba({rr},{gg},{bb},{})", lum * a);
            radial(
                &ctx,
                (x as f64 - 1.0) * 46.0,
                (y as f64 - 1.0) * 58.0 - 20.0,
                90.0,
                &[(0.0, &spot(0.95)), (0.5, &spot(0.45)), (1.0, &spot(0.0))],
            );
        }
    }
    ctx.save();
    let _ = ctx.scale(1.0, 1.56);
    radial(
        &ctx,
        -3.0,
        -4.0,
        78.0,
        &[
            (
                0.0,
                &format!("rgba(255,255,255,{})", 0.06 + intensity * 0.94),
            ),
            (
                0.62,
                &format!("rgba(255,255,255,{})", 0.015 + intensity * 0.44),
            ),
            (0.96, "#ffffff00"),
            (1.0, "#ffffff00"),
        ],
    );
    ctx.restore();
    let sides = ctx.create_linear_gradient(-69.0, 0.0, 69.0, 0.0);
    stops(
        &sides,
        &[
            (0.0, "#ffffff44"),
            (0.09, "#fff1"),
            (0.32, "#fff0"),
            (0.78, "#0000"),
            (0.96, "#00000008"),
            (1.0, "#ffffff33"),
        ],
    );
    ctx.set_fill_style_canvas_gradient(&sides);
    ctx.fill_rect(-69.0, -134.0, 138.0, 210.0);
    let neck = ctx.create_linear_gradient(0.0, 0.0, 0.0, 74.0);
    stops(
        &neck,
        &[(0.0, "#0000"), (0.70, "#00000005"), (1.0, "#00000052")],
    );
    ctx.set_fill_style_canvas_gradient(&neck);
    ctx.fill_rect(-69.0, 0.0, 138.0, 74.0);
    ctx.begin_path();
    ctx.move_to(-18.0, -96.0);
    ctx.bezier_curve_to(-40.0, -59.0, -55.0, -19.0, -48.0, -16.0);
    ctx.bezier_curve_to(-42.0, -12.0, -38.0, -52.0, -18.0, -96.0);
    ctx.set_fill_style_str(if lit { "#ffffff2a" } else { "#ffffff12" });
    ctx.fill();
    ctx.restore();

    // Dark ribbed cap. A thin edge of reflected light ties it to the glass.
    ctx.set_fill_style_str("#09090b");
    rounded_rect(&ctx, -38.0, 67.0, 76.0, 55.0, 10.0);
    ctx.fill();
    let metal = ctx.create_linear_gradient(-44.0, 0.0, 44.0, 0.0);
    stops(
        &metal,
        &[
            (0.0, "#222225"),
            (0.17, "#444446"),
            (0.32, "#606064"),
            (0.53, "#39393e"),
            (0.86, "#1b1b1d"),
            (1.0, "#444447"),
        ],
    );
    for (y, half, h) in [
        (66.0, 44.0, 14.0),
        (81.0, 40.0, 9.0),
        (91.0, 40.0, 9.0),
        (101.0, 40.0, 9.0),
        (111.0, 37.0, 8.0),
    ] {
        rounded_rect(&ctx, -half, y, half * 2.0, h, 4.0);
        ctx.set_fill_style_canvas_gradient(&metal);
        ctx.fill();
        let ridge = ctx.create_linear_gradient(0.0, y, 0.0, y + h);
        stops(
            &ridge,
            &[(0.0, &color(0.44)), (0.24, "#ffffff00"), (1.0, "#0009")],
        );
        ctx.set_fill_style_canvas_gradient(&ridge);
        ctx.fill();
    }
}

fn stops(gradient: &web_sys::CanvasGradient, colors: &[(f32, &str)]) {
    for &(offset, color) in colors {
        let _ = gradient.add_color_stop(offset, color);
    }
}

fn radial(ctx: &CanvasRenderingContext2d, x: f64, y: f64, radius: f64, colors: &[(f32, &str)]) {
    if let Ok(gradient) = ctx.create_radial_gradient(x, y, 0.0, x, y, radius) {
        stops(&gradient, colors);
        ctx.set_fill_style_canvas_gradient(&gradient);
        ctx.fill_rect(x - radius, y - radius, 2.0 * radius, 2.0 * radius);
    }
}

fn draw_pcb_matrix(ctx: &CanvasRenderingContext2d, frame: &[Rgbw; LED_COUNT]) {
    ctx.set_font("500 16px system-ui");
    ctx.set_text_align("center");
    ctx.set_text_baseline("middle");
    for (idx, &pixel) in frame.iter().enumerate() {
        let (gx, gy) = index_to_xy(idx).unwrap_or((1, 1));
        let x = (gx as f64 - 1.0) * 84.0;
        let y = (gy as f64 - 1.0) * 84.0;
        let (hue, lum) = pixel_hue_and_intensity(pixel);
        let (r, g, b) = blend_over_diffuser(hue, lum);
        ctx.set_fill_style_str(&format!("rgb({r},{g},{b})"));
        rounded_rect(ctx, x - 37.0, y - 37.0, 74.0, 74.0, 16.0);
        ctx.fill();
        let dark = (r as u16 * 3 + g as u16 * 6 + b as u16) > 1350;
        ctx.set_fill_style_str(if dark { "#110f14" } else { "#fff" });
        let des = index_to_designator(idx).unwrap_or("LED?");
        let _ = ctx.fill_text(des.trim_start_matches("LED"), x, y);
    }
}

fn rounded_rect(ctx: &CanvasRenderingContext2d, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w * 0.5).min(h * 0.5);
    ctx.begin_path();
    ctx.move_to(x + r, y);
    ctx.line_to(x + w - r, y);
    ctx.quadratic_curve_to(x + w, y, x + w, y + r);
    ctx.line_to(x + w, y + h - r);
    ctx.quadratic_curve_to(x + w, y + h, x + w - r, y + h);
    ctx.line_to(x + r, y + h);
    ctx.quadratic_curve_to(x, y + h, x, y + h - r);
    ctx.line_to(x, y + r);
    ctx.quadratic_curve_to(x, y, x + r, y);
    ctx.close_path();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_glow_handles_black_and_bright_frames() {
        let dark = compute_live_glow(&[Rgbw::BLACK; LED_COUNT]);
        assert_eq!(dark.intensity, 0.0);

        let warm = compute_live_glow(&[Rgbw::WARM_WHITE; LED_COUNT]);
        assert!(warm.intensity > 0.9);
        assert!(warm.r >= 240);
    }

    #[test]
    fn perceptual_dimming_preserves_hue_instead_of_muddying() {
        // Half brightness red after gamma8 (~54) should retain pure red hue with ~50% intensity
        let dim_red = Rgbw::rgb(54, 0, 0);
        let (hue, lum) = pixel_hue_and_intensity(dim_red);
        assert_eq!(hue, (255, 0, 0));
        assert!((lum - 0.49).abs() < 0.05);
    }
}
