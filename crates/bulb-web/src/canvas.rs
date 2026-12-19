//! Pure-Rust HTML5 Canvas 2D renderers for:
//! 1. Minimal matte circular diffuser preview + 3×3 SK6812RGBW PCB matrix view,
//!    with perceptual inverse-gamma dimming so colors fade gracefully into the diffuser
//!    instead of muddying toward black.
//! 2. Tactile HSV color wheel with cached HiDPI disc + flat cursor indicator.

use std::f64::consts::PI;

use bulb_core::{index_to_designator, index_to_xy, Rgbw, LED_COUNT};
use wasm_bindgen::Clamped;
use web_sys::{CanvasRenderingContext2d, HtmlCanvasElement, ImageData};

use crate::model::rgb_from_hs;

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

/// Render the clean matte diffuser orb (and/or 3×3 LED board matrix) at 60fps.
pub fn render_bulb_canvas(
    canvas: &HtmlCanvasElement,
    frame: &[Rgbw; LED_COUNT],
    pcb_alpha: f64,
    is_sleeping: bool,
    dpr: f64,
) -> LiveGlow {
    let glow = compute_live_glow(frame);

    let css_w = canvas.client_width().max(240) as f64;
    let css_h = canvas.client_height().max(152) as f64;
    let target_w = (css_w * dpr).round() as u32;
    let target_h = (css_h * dpr).round() as u32;
    if canvas.width() != target_w || canvas.height() != target_h {
        canvas.set_width(target_w);
        canvas.set_height(target_h);
    }

    let Ok(Some(ctx_obj)) = canvas.get_context("2d") else {
        return glow;
    };
    let Ok(ctx) = wasm_bindgen::JsCast::dyn_into::<CanvasRenderingContext2d>(ctx_obj) else {
        return glow;
    };

    let _ = ctx.set_transform(dpr, 0.0, 0.0, dpr, 0.0, 0.0);
    ctx.clear_rect(0.0, 0.0, css_w, css_h);

    let cx = css_w * 0.5;
    let cy = css_h * 0.5;
    let side = (css_h.min(css_w) * 0.82).clamp(108.0, 132.0);
    let x0 = cx - side * 0.5;
    let y0 = cy - side * 0.5;

    // 1. Matte square diffuser tile
    if pcb_alpha < 0.99 {
        ctx.save();
        ctx.set_global_alpha(1.0 - pcb_alpha * 0.85);

        rounded_rect(&ctx, x0, y0, side, side, 6.0);

        // Unlit matte diffuser base blended smoothly with average perceptual emission
        if glow.intensity > 0.005 && !is_sleeping {
            let (br, bg, bb) = blend_over_diffuser((glow.r, glow.g, glow.b), glow.intensity);
            ctx.set_fill_style_str(&format!("rgb({br}, {bg}, {bb})"));
        } else {
            ctx.set_fill_style_str("#1e222b");
        }
        ctx.fill();

        // Gently blend per-LED spatial hue variations inside the square using perceptual intensity
        if glow.intensity > 0.005 && !is_sleeping {
            ctx.clip();
            let spacing = side * 0.285;
            let spot_r = side * 0.52;
            for (idx, &pixel) in frame.iter().enumerate() {
                let ((hr, hg, hb), lum) = pixel_hue_and_intensity(pixel);
                if lum <= 0.005 {
                    continue;
                }
                let (gx, gy) = index_to_xy(idx).unwrap_or((1, 1));
                let lx = cx + (gx as f64 - 1.0) * spacing;
                let ly = cy + (gy as f64 - 1.0) * spacing;
                let a0 = (0.70 * lum).clamp(0.0, 0.72);
                let a1 = (0.24 * lum).clamp(0.0, 0.26);
                if let Ok(grad) = ctx.create_radial_gradient(lx, ly, 0.0, lx, ly, spot_r) {
                    let _ = grad.add_color_stop(0.0, &format!("rgba({hr}, {hg}, {hb}, {a0:.3})"));
                    let _ = grad.add_color_stop(0.55, &format!("rgba({hr}, {hg}, {hb}, {a1:.3})"));
                    let _ = grad.add_color_stop(1.0, &format!("rgba({hr}, {hg}, {hb}, 0)"));
                    ctx.set_fill_style_canvas_gradient(&grad);
                    ctx.begin_path();
                    let _ = ctx.arc(lx, ly, spot_r, 0.0, PI * 2.0);
                    ctx.fill();
                }
            }
        }
        ctx.restore();

        // Clean hairline border around diffuser square
        ctx.save();
        ctx.set_global_alpha(1.0 - pcb_alpha * 0.85);
        rounded_rect(&ctx, x0, y0, side, side, 6.0);
        ctx.set_line_width(1.25);
        ctx.set_stroke_style_str(if glow.intensity > 0.02 && !is_sleeping {
            "rgba(255, 255, 255, 0.14)"
        } else {
            "#2d323e"
        });
        ctx.stroke();
        ctx.restore();
    }

    // 2. Clean matte 3×3 LED board matrix view (exact same square footprint!)
    if pcb_alpha > 0.01 {
        draw_pcb_matrix(&ctx, cx, cy, side, frame, is_sleeping, pcb_alpha);
    }

    // 3. Minimal moon mark when sleeping
    if is_sleeping && pcb_alpha < 0.3 {
        ctx.save();
        ctx.set_global_alpha(0.65 * (1.0 - pcb_alpha));
        ctx.set_fill_style_str("#8ea4d2");
        ctx.begin_path();
        let _ = ctx.arc(cx, cy, 13.0, 0.35, PI * 1.65);
        let _ = ctx.arc_with_anticlockwise(cx + 5.5, cy - 3.0, 10.5, PI * 1.45, 0.55, true);
        ctx.close_path();
        ctx.fill();
        ctx.restore();
    }

    glow
}

/// Draw the flat matte 3×3 SK6812RGBW LED board (`LED1..LED9` in true physical layout).
fn draw_pcb_matrix(
    ctx: &CanvasRenderingContext2d,
    cx: f64,
    cy: f64,
    board: f64,
    frame: &[Rgbw; LED_COUNT],
    is_sleeping: bool,
    alpha: f64,
) {
    ctx.save();
    ctx.set_global_alpha(alpha);

    let x0 = cx - board * 0.5;
    let y0 = cy - board * 0.5;

    ctx.set_fill_style_str("#14171d");
    rounded_rect(ctx, x0, y0, board, board, 6.0);
    ctx.fill();
    ctx.set_line_width(1.2);
    ctx.set_stroke_style_str("#2d323e");
    ctx.stroke();

    // Subtle serpentine wire trace (`LED9 -> ... -> LED1`)
    let step = board * 0.285;
    ctx.begin_path();
    for idx in 0..LED_COUNT {
        let (gx, gy) = index_to_xy(idx).unwrap_or((1, 1));
        let lx = cx + (gx as f64 - 1.0) * step;
        let ly = cy + (gy as f64 - 1.0) * step;
        if idx == 0 {
            ctx.move_to(lx, ly);
        } else {
            ctx.line_to(lx, ly);
        }
    }
    ctx.set_stroke_style_str("#2a303c");
    ctx.set_line_width(1.4);
    ctx.stroke();

    // Individual flat 5050 LED squares using perceptual blending
    let cell = board * 0.22;
    ctx.set_font("600 10px -apple-system, system-ui, sans-serif");
    ctx.set_text_align("center");
    ctx.set_text_baseline("middle");

    for (idx, &pixel) in frame.iter().enumerate() {
        let (gx, gy) = index_to_xy(idx).unwrap_or((1, 1));
        let lx = cx + (gx as f64 - 1.0) * step;
        let ly = cy + (gy as f64 - 1.0) * step;
        let (hue, lum) = pixel_hue_and_intensity(pixel);
        let lit = !is_sleeping && lum > 0.02;

        rounded_rect(ctx, lx - cell * 0.5, ly - cell * 0.5, cell, cell, 3.0);
        if lit {
            let (r, g, b) = blend_over_diffuser(hue, lum);
            ctx.set_fill_style_str(&format!("rgb({r}, {g}, {b})"));
        } else {
            ctx.set_fill_style_str("#20242d");
        }
        ctx.fill();
        ctx.set_line_width(1.0);
        ctx.set_stroke_style_str(if lit {
            "rgba(255, 255, 255, 0.22)"
        } else {
            "#2f3542"
        });
        ctx.stroke();

        let des = index_to_designator(idx).unwrap_or("LED?");
        let num = des.strip_prefix("LED").unwrap_or(des);
        let (dr, dg, db) = if lit {
            blend_over_diffuser(hue, lum)
        } else {
            (32, 36, 45)
        };
        let dark_text = lit && (dr as u16 * 3 + dg as u16 * 6 + db as u16) > 1350;
        ctx.set_fill_style_str(if dark_text {
            "rgba(15, 17, 22, 0.85)"
        } else {
            "rgba(232, 236, 244, 0.75)"
        });
        let _ = ctx.fill_text(num, lx, ly + 0.5);
    }

    ctx.restore();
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

/// Cached HSV color wheel pixel buffer so dragging stays silky smooth at 60fps.
pub struct WheelCache {
    size: u32,
    image_data: Option<ImageData>,
}

impl WheelCache {
    pub fn new() -> Self {
        Self {
            size: 0,
            image_data: None,
        }
    }

    /// Render the HSV color wheel and clean flat selection thumb ring.
    pub fn render(&mut self, canvas: &HtmlCanvasElement, hue: u16, sat: u8, dpr: f64) {
        let css_size = canvas.client_width().max(196) as f64;
        let px_size = (css_size * dpr).round() as u32;
        if canvas.width() != px_size || canvas.height() != px_size {
            canvas.set_width(px_size);
            canvas.set_height(px_size);
        }

        let Ok(Some(ctx_obj)) = canvas.get_context("2d") else {
            return;
        };
        let Ok(ctx) = wasm_bindgen::JsCast::dyn_into::<CanvasRenderingContext2d>(ctx_obj) else {
            return;
        };

        if self.size != px_size || self.image_data.is_none() {
            self.image_data = build_wheel_image_data(px_size);
            self.size = px_size;
        }

        let _ = ctx.set_transform(1.0, 0.0, 0.0, 1.0, 0.0, 0.0);
        ctx.clear_rect(0.0, 0.0, px_size as f64, px_size as f64);

        if let Some(ref img) = self.image_data {
            let _ = ctx.put_image_data(img, 0.0, 0.0);
        }

        let _ = ctx.set_transform(dpr, 0.0, 0.0, dpr, 0.0, 0.0);
        let half = css_size * 0.5;
        let radius = half - 6.0;
        let angle = (hue as f64).to_radians();
        let dist = (sat as f64 / 255.0) * radius;
        let tx = half + angle.cos() * dist;
        let ty = half + angle.sin() * dist;

        let (pr, pg, pb) = rgb_from_hs(hue, sat);

        ctx.save();
        ctx.begin_path();
        let _ = ctx.arc(tx, ty, 11.0, 0.0, PI * 2.0);
        ctx.set_fill_style_str(&format!("rgb({pr}, {pg}, {pb})"));
        ctx.fill();
        ctx.set_line_width(2.5);
        ctx.set_stroke_style_str("#ffffff");
        ctx.stroke();
        ctx.begin_path();
        let _ = ctx.arc(tx, ty, 12.2, 0.0, PI * 2.0);
        ctx.set_line_width(1.0);
        ctx.set_stroke_style_str("rgba(0, 0, 0, 0.42)");
        ctx.stroke();
        ctx.restore();
    }
}

fn build_wheel_image_data(size: u32) -> Option<ImageData> {
    let mut pixels = vec![0u8; (size * size * 4) as usize];
    let half = size as f64 * 0.5;
    let radius = half - 2.0;

    for y in 0..size {
        let dy = y as f64 + 0.5 - half;
        for x in 0..size {
            let dx = x as f64 + 0.5 - half;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist > radius + 1.0 {
                continue;
            }
            let alpha = if dist > radius - 1.0 {
                (((radius + 1.0 - dist) * 0.5).clamp(0.0, 1.0) * 255.0) as u8
            } else {
                255
            };
            let (hue, sat) = point_to_hue_sat(dx, dy, radius);
            let (r, g, b) = rgb_from_hs(hue, sat);
            let off = ((y * size + x) * 4) as usize;
            pixels[off] = r;
            pixels[off + 1] = g;
            pixels[off + 2] = b;
            pixels[off + 3] = alpha;
        }
    }

    ImageData::new_with_u8_clamped_array_and_sh(Clamped(&pixels), size, size).ok()
}

/// Convert a relative point `(dx, dy)` on a wheel of `radius` into `(hue 0..360, sat 0..=255)`.
pub fn point_to_hue_sat(dx: f64, dy: f64, radius: f64) -> (u16, u8) {
    let mut deg = dy.atan2(dx).to_degrees();
    if deg < 0.0 {
        deg += 360.0;
    }
    let hue = (deg.round() as u16) % 360;
    let sat =
        (((dx * dx + dy * dy).sqrt() / radius.max(1.0)).clamp(0.0, 1.0) * 255.0).round() as u8;
    (hue, sat)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_point_math_maps_cardinal_hues() {
        let (h0, s0) = point_to_hue_sat(100.0, 0.0, 100.0);
        assert_eq!(h0, 0);
        assert_eq!(s0, 255);

        let (h90, s90) = point_to_hue_sat(0.0, 50.0, 100.0);
        assert_eq!(h90, 90);
        assert!((s90 as i32 - 128).abs() <= 1);

        let (h180, s180) = point_to_hue_sat(-100.0, 0.0, 100.0);
        assert_eq!(h180, 180);
        assert_eq!(s180, 255);

        let (_, s_center) = point_to_hue_sat(0.0, 0.0, 100.0);
        assert_eq!(s_center, 0);
    }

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
