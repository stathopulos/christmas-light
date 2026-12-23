//! Live light and LED views driven by the shared pattern engine.

use std::array;

use bulb_core::{index_to_designator, index_to_xy, Rgbw, LED_COUNT};
use web_sys::{CanvasGradient, CanvasRenderingContext2d, HtmlCanvasElement};

/// Close to the sRGB transfer curve.
const GAMMA: f64 = 2.2;
/// Units the canvas covers at least. The bulb and the LED grid stay inside the
/// middle two thirds of its height. The rest is room for the glow.
const VIEW: (f64, f64) = (300.0, 435.0);
const WHITE: [f64; 3] = [1.0; 3];
const BLACK: [f64; 3] = [0.0; 3];
/// The unlit white shell in a dark room.
const SHELL: [f64; 3] = [0.27, 0.28, 0.305];
/// What an unlit LED looks like in the grid.
const UNLIT: [f64; 3] = [30.0 / 255.0, 34.0 / 255.0, 43.0 / 255.0];

/// A display hue with its brightest channel at 1, kept apart from perceptual
/// brightness so that dimmed colors stay saturated instead of going muddy.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Light {
    hue: [f64; 3],
    level: f64,
}

impl Light {
    /// Take the brightness from the PWM pixel and undo its gamma. Take the hue from
    /// the same pixel before dimming. Dimming never raises a channel, so if one is
    /// higher the bulb is showing something else, such as an identify flash.
    fn from_pixel(pixel: Rgbw, undimmed: Rgbw) -> Self {
        let dimmed = pixel.r <= undimmed.r
            && pixel.g <= undimmed.g
            && pixel.b <= undimmed.b
            && pixel.w <= undimmed.w;
        let Rgbw { r, g, b, w } = if dimmed { undimmed } else { pixel };
        // Scale a dark color up as far as it fits, or rounding would tint it.
        let gain = (255 / (u16::from(r.max(g).max(b)) + u16::from(w)).max(1)).max(1) as u8;
        let hue = Rgbw::new(r * gain, g * gain, b * gain, w * gain).picker_preview();
        let (r, g, b) = pixel.picker_preview();
        let level = f64::from(r.max(g).max(b)) / 255.0;
        Self::new(
            [hue.0, hue.1, hue.2].map(f64::from),
            level.powf(1.0 / GAMMA),
        )
    }

    fn new(rgb: [f64; 3], level: f64) -> Self {
        let peak = rgb.into_iter().fold(0.0, f64::max);
        Self {
            hue: if peak > 0.0 {
                rgb.map(|c| c / peak)
            } else {
                BLACK
            },
            level,
        }
    }

    /// Add up light the way the diffuser does. Averaging display values instead
    /// would turn neighboring red and green LEDs olive rather than yellow.
    fn mix(lights: &[Self; LED_COUNT], weight: impl Fn(usize) -> f64) -> Self {
        let mut sum = BLACK;
        let mut total = 0.0;
        for (i, light) in lights.iter().enumerate() {
            let w = weight(i);
            total += w;
            for (sum, hue) in sum.iter_mut().zip(light.hue) {
                *sum += (hue * light.level).powf(GAMMA) * w;
            }
        }
        let rgb = sum.map(|c| (c / total).powf(1.0 / GAMMA));
        Self::new(rgb, rgb.into_iter().fold(0.0, f64::max))
    }

    /// The shell where this light shines through it. The shell's own gray fades
    /// out first, or dimmed colors would look dusty.
    fn on_shell(self) -> [f64; 3] {
        let dark = 1.0 - self.level;
        lerp(SHELL.map(|c| c * dark), self.hue, 1.0 - dark * dark)
    }
}

fn lerp(a: [f64; 3], b: [f64; 3], t: f64) -> [f64; 3] {
    array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
}

fn css(rgb: [f64; 3], alpha: f64) -> String {
    let [r, g, b] = rgb.map(|c| (c * 255.0).round());
    format!("rgba({r},{g},{b},{alpha:.3})")
}

/// Draw a frosted C9 bulb, or the nine LEDs in physical board order. `undimmed`
/// holds the colors of `frame` before brightness and fades.
pub fn render_bulb_canvas(
    canvas: &HtmlCanvasElement,
    frame: &[Rgbw; LED_COUNT],
    undimmed: &[Rgbw; LED_COUNT],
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
    let (w, h) = (f64::from(w), f64::from(h));
    let unit = (w / VIEW.0).min(h / VIEW.1);
    let _ = ctx.set_transform(1.0, 0.0, 0.0, 1.0, 0.0, 0.0);
    ctx.clear_rect(0.0, 0.0, w, h);
    let _ = ctx.set_transform(unit, 0.0, 0.0, unit, w / 2.0, h / 2.0);
    let lights = array::from_fn(|i| Light::from_pixel(frame[i], undimmed[i]));
    if board {
        draw_board(&ctx, &lights);
    } else {
        draw_bulb(&ctx, &lights, w / unit / 2.0);
    }
}

/// `reach` is the distance from the center to the side of the canvas.
fn draw_bulb(ctx: &CanvasRenderingContext2d, lights: &[Light; LED_COUNT], reach: f64) {
    let glow = Light::mix(lights, |_| 1.0);
    let Light { hue, level } = glow;
    let lit = level > 0.0;
    // Let the light fade more slowly than the shell, so a dim bulb still looks lit
    // from inside rather than painted.
    let shine = level.powf(0.6);

    // Light on the air and the ground, then the shadow under the base.
    if lit {
        radial(ctx, (0.0, -14.0), reach.min(186.0), 1.0, hue, 0.52 * shine);
        radial(ctx, (0.0, 124.0), 150.0, 0.17, hue, 0.30 * shine);
    }
    radial(ctx, (0.0, 123.0), 66.0, 0.13, BLACK, 0.85);

    ctx.save();
    glass(ctx);
    ctx.set_fill_style_str(&css(glow.on_shell(), 1.0));
    ctx.fill();
    ctx.clip();
    if lights.iter().any(|light| *light != lights[0]) {
        draw_mixed_light(ctx, lights);
    }
    if lit {
        radial(
            ctx,
            (0.0, 0.0),
            84.0,
            1.6,
            lerp(hue, WHITE, 0.66),
            0.92 * shine,
        );
    }
    // The shell turns away from the viewer at both sides and above the socket.
    let depth = if lit { 0.55 } else { 1.0 };
    fill(
        ctx,
        ctx.create_linear_gradient(-66.0, 0.0, 66.0, 0.0),
        &[
            (0.0, 0.30),
            (0.10, 0.13),
            (0.26, 0.03),
            (0.42, 0.0),
            (0.62, 0.0),
            (0.80, 0.05),
            (0.92, 0.17),
            (1.0, 0.36),
        ]
        .map(|(at, alpha)| (at, css(BLACK, alpha * depth))),
    );
    ctx.fill_rect(-70.0, -142.0, 140.0, 220.0);
    let depth = if lit { 0.30 } else { 0.45 };
    fill(
        ctx,
        ctx.create_linear_gradient(0.0, 14.0, 0.0, 76.0),
        &[(0.0, 0.0), (0.4, 0.08), (0.75, 0.42), (1.0, 1.0)]
            .map(|(at, alpha)| (at, css(BLACK, alpha * depth))),
    );
    ctx.fill_rect(-70.0, 14.0, 140.0, 64.0);
    // A soft sheen along the left shoulder, feathered by stacking strokes.
    ctx.set_line_cap("round");
    for (width, alpha) in [(20.0, 0.035), (14.0, 0.045), (9.0, 0.05), (4.0, 0.05)] {
        ctx.begin_path();
        ctx.move_to(-22.0, -104.0);
        ctx.bezier_curve_to(-36.0, -82.0, -49.0, -46.0, -50.0, -12.0);
        let sheen = ctx.create_linear_gradient(-22.0, -110.0, -50.0, -6.0);
        let alpha = if lit { alpha * 1.5 } else { alpha };
        stops(
            &sheen,
            &[(0.0, 0.0), (0.35, alpha), (1.0, 0.0)].map(|(at, a)| (at, css(WHITE, a))),
        );
        ctx.set_stroke_style_canvas_gradient(&sheen);
        ctx.set_line_width(width);
        ctx.stroke();
    }
    ctx.restore();

    glass(ctx);
    ctx.set_stroke_style_str(&if lit {
        css(lerp(hue, WHITE, 0.45), 0.05 + 0.35 * level)
    } else {
        css(WHITE, 0.14)
    });
    ctx.set_line_width(1.0);
    ctx.stroke();
    draw_socket(ctx, glow);
}

/// A blunt tip, full shoulders and sides that run straight into the socket.
fn glass(ctx: &CanvasRenderingContext2d) {
    ctx.begin_path();
    ctx.move_to(0.0, -140.0);
    ctx.bezier_curve_to(25.0, -140.0, 66.0, -62.0, 66.0, 4.0);
    ctx.bezier_curve_to(66.0, 40.0, 50.0, 58.0, 40.0, 76.0);
    ctx.line_to(-40.0, 76.0);
    ctx.bezier_curve_to(-50.0, 58.0, -66.0, 40.0, -66.0, 4.0);
    ctx.bezier_curve_to(-66.0, -62.0, -25.0, -140.0, 0.0, -140.0);
    ctx.close_path();
}

/// Let each LED tint its part of the shell and fade into its neighbors.
/// Narrow strips with vertical gradients cover the shell in any LED order.
fn draw_mixed_light(ctx: &CanvasRenderingContext2d, lights: &[Light; LED_COUNT]) {
    const STRIP: f64 = 4.0;
    const SPREAD: f64 = 0.55;
    let spots: [(f64, f64); LED_COUNT] = array::from_fn(|i| {
        let (x, y) = index_to_xy(i).unwrap_or((1, 1));
        (x as f64 - 1.0, y as f64 - 1.0)
    });
    let mut x = -68.0;
    while x < 68.0 {
        let column: [(f32, String); 7] = array::from_fn(|i| {
            let at = i as f64 / 6.0;
            let (gx, gy) = ((x + STRIP / 2.0) / 44.0, (216.0 * at - 122.0) / 66.0);
            let light = Light::mix(lights, |led| {
                let (dx, dy) = (spots[led].0 - gx, spots[led].1 - gy);
                (-(dx * dx + dy * dy) / (2.0 * SPREAD * SPREAD)).exp()
            });
            (at as f32, css(light.on_shell(), 1.0))
        });
        fill(
            ctx,
            ctx.create_linear_gradient(0.0, -140.0, 0.0, 76.0),
            &column,
        );
        // Overlap slightly so no seam shows between strips.
        ctx.fill_rect(x, -142.0, STRIP + 0.6, 222.0);
        x += STRIP;
    }
}

/// Screw threads under a collar, both catching a little of the light above.
fn draw_socket(ctx: &CanvasRenderingContext2d, Light { hue, level }: Light) {
    const TOP: f64 = 86.0;
    const PITCH: f64 = 9.5;
    const TURNS: usize = 4;
    let lit = level > 0.0;
    let reflect = |lit_alpha: f64, unlit_alpha: f64| {
        if lit {
            css(hue, lit_alpha * level)
        } else {
            css(WHITE, unlit_alpha)
        }
    };
    let metal = ctx.create_linear_gradient(-44.0, 0.0, 44.0, 0.0);
    stops(
        &metal,
        &[
            (0.0, "#1b1b1e"),
            (0.14, "#3c3c41"),
            (0.30, "#68686f"),
            (0.44, "#4a4a50"),
            (0.72, "#2a2a2e"),
            (0.92, "#1c1c1f"),
            (1.0, "#37373b"),
        ],
    );

    ctx.save();
    ctx.begin_path();
    ctx.move_to(-37.0, TOP);
    for i in 0..TURNS {
        let y = TOP + i as f64 * PITCH;
        let end = y + PITCH;
        ctx.bezier_curve_to(-41.5, y + 1.0, -41.5, end - 2.5, -37.0, end);
    }
    ctx.line_to(-31.0, 128.0);
    ctx.quadratic_curve_to(-30.0, 130.0, -27.0, 130.0);
    ctx.line_to(27.0, 130.0);
    ctx.quadratic_curve_to(30.0, 130.0, 31.0, 128.0);
    ctx.line_to(37.0, TOP + TURNS as f64 * PITCH);
    for i in (0..TURNS).rev() {
        let y = TOP + i as f64 * PITCH;
        ctx.bezier_curve_to(41.5, y + PITCH - 2.5, 41.5, y + 1.0, 37.0, y);
    }
    ctx.close_path();
    ctx.set_fill_style_canvas_gradient(&metal);
    ctx.fill();
    ctx.clip();
    for i in 0..=TURNS {
        let y = TOP + i as f64 * PITCH - 1.0;
        for (offset, width, color) in [
            (-1.5, 2.6, css(BLACK, 0.55)),
            (1.0, 1.1, reflect(0.5, 0.10)),
        ] {
            ctx.begin_path();
            ctx.move_to(-44.0, y + offset);
            ctx.quadratic_curve_to(0.0, y + offset + 7.0, 44.0, y + offset);
            ctx.set_line_width(width);
            ctx.set_stroke_style_str(&color);
            ctx.stroke();
        }
    }
    ctx.restore();

    ctx.begin_path();
    ctx.move_to(-43.0, 71.0);
    ctx.quadratic_curve_to(0.0, 77.0, 43.0, 71.0);
    ctx.quadratic_curve_to(46.0, 71.5, 46.0, 75.0);
    ctx.line_to(45.0, 83.0);
    ctx.quadratic_curve_to(44.5, 86.5, 41.0, 87.0);
    ctx.quadratic_curve_to(0.0, 92.0, -41.0, 87.0);
    ctx.quadratic_curve_to(-44.5, 86.5, -45.0, 83.0);
    ctx.line_to(-46.0, 75.0);
    ctx.quadratic_curve_to(-46.0, 71.5, -43.0, 71.0);
    ctx.close_path();
    ctx.set_fill_style_canvas_gradient(&metal);
    ctx.fill();
    fill(
        ctx,
        ctx.create_linear_gradient(0.0, 71.0, 0.0, 91.0),
        &[
            (0.0, reflect(0.6, 0.14)),
            (0.4, reflect(0.05, 0.02)),
            (1.0, css(BLACK, 0.45)),
        ],
    );
    ctx.fill();
}

fn stops(gradient: &CanvasGradient, colors: &[(f32, impl AsRef<str>)]) {
    for (offset, color) in colors {
        let _ = gradient.add_color_stop(*offset, color.as_ref());
    }
}

/// Select a gradient as the fill style.
fn fill(
    ctx: &CanvasRenderingContext2d,
    gradient: CanvasGradient,
    colors: &[(f32, impl AsRef<str>)],
) {
    stops(&gradient, colors);
    ctx.set_fill_style_canvas_gradient(&gradient);
}

/// A glow with an eased falloff, so no edge shows where it ends.
fn radial(
    ctx: &CanvasRenderingContext2d,
    (x, y): (f64, f64),
    radius: f64,
    aspect: f64,
    rgb: [f64; 3],
    alpha: f64,
) {
    let Ok(gradient) = ctx.create_radial_gradient(0.0, 0.0, 0.0, 0.0, 0.0, radius) else {
        return;
    };
    let falloff: [(f32, String); 9] = array::from_fn(|i| {
        let at = i as f64 / 8.0;
        (at as f32, css(rgb, alpha * (1.0 - at * at).powf(2.6)))
    });
    ctx.save();
    let _ = ctx.translate(x, y);
    let _ = ctx.scale(1.0, aspect);
    fill(ctx, gradient, &falloff);
    ctx.fill_rect(-radius, -radius, 2.0 * radius, 2.0 * radius);
    ctx.restore();
}

fn draw_board(ctx: &CanvasRenderingContext2d, lights: &[Light; LED_COUNT]) {
    ctx.set_font("500 16px system-ui");
    ctx.set_text_align("center");
    ctx.set_text_baseline("middle");
    for (idx, light) in lights.iter().enumerate() {
        let (gx, gy) = index_to_xy(idx).unwrap_or((1, 1));
        let x = (gx as f64 - 1.0) * 84.0;
        let y = (gy as f64 - 1.0) * 84.0;
        let color = lerp(UNLIT, light.hue, light.level);
        ctx.set_fill_style_str(&css(color, 1.0));
        rounded_rect(ctx, x - 37.0, y - 37.0, 74.0, 74.0, 16.0);
        ctx.fill();
        let [r, g, b] = color;
        let bright = r * 0.3 + g * 0.6 + b * 0.1 > 0.53;
        ctx.set_fill_style_str(if bright { "#110f14" } else { "#fff" });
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
    fn dimming_changes_brightness_but_not_hue() {
        // Peach at 28% brightness leaves only a few PWM steps.
        let peach = Rgbw::new(255, 18, 0, 164);
        let (full, dim) = (
            Light::from_pixel(peach, peach),
            Light::from_pixel(Rgbw::new(7, 0, 0, 5), peach),
        );
        assert_eq!(full.hue, dim.hue);
        assert!(full.level == 1.0 && dim.level < 0.3);
        assert_eq!(Light::from_pixel(Rgbw::BLACK, peach).level, 0.0);

        // A bulb set to red still flashes white when it identifies itself.
        let flash = Rgbw::new(125, 139, 178, 178);
        assert!(Light::from_pixel(flash, Rgbw::rgb(255, 0, 0)).hue[1] > 0.9);

        let white = |w| Light::from_pixel(Rgbw::new(0, 0, 0, w), Rgbw::new(0, 0, 0, w));
        assert_eq!(white(1).hue, white(255).hue);
    }

    #[test]
    fn red_and_green_leds_mix_to_bright_yellow() {
        let light = |r, g| Light::from_pixel(Rgbw::rgb(r, g, 0), Rgbw::rgb(r, g, 0));
        let mut lights = [light(255, 0); LED_COUNT];
        lights[..4].fill(light(0, 255));
        let Light { hue, level } = Light::mix(&lights, |_| 1.0);
        assert!(hue[0] > 0.9 && hue[1] > 0.85 && hue[2] == 0.0, "{hue:?}");
        assert!(level > 0.7, "{level}");
    }
}
