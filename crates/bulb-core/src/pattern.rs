//! Deterministic `no_std` integer pattern engine for the 3×3 serpentine SK6812RGBW grid.
//!
//! Renders bit-for-bit identical frames on ESP32-C3 firmware, CLI, Web WASM, and iOS.

use crate::color::{gamma8, Rgbw};
use crate::hardware::{apply_power_limit, index_to_xy, CENTER_LED_INDEX, LED_COUNT, PERIMETER_CW};
use crate::state::{
    BuiltinPattern, BulbState, CustomPattern, LightMode, PaintMotion, PatternParams, TransitionMode,
};

/// 64-entry quarter-wave sine LUT (`0..=127`) for smooth `sin8` (`0..=255`).
const QUARTER_SIN: [u8; 65] = [
    0, 3, 6, 9, 12, 16, 19, 22, 25, 28, 31, 34, 37, 40, 43, 46, 49, 51, 54, 57, 60, 63, 65, 68, 71,
    73, 76, 78, 81, 83, 85, 88, 90, 92, 94, 96, 98, 100, 102, 104, 106, 107, 109, 111, 112, 113,
    115, 116, 117, 118, 120, 121, 122, 122, 123, 124, 125, 125, 126, 126, 126, 127, 127, 127, 127,
];

/// Fast `no_std` sine wave mapping phase `0..=255` to `0..=255` (centered at 128).
#[inline]
pub const fn sin8(phase: u8) -> u8 {
    let q = phase >> 6;
    let idx = (phase & 0x3F) as usize;
    match q {
        0 => 128 + QUARTER_SIN[idx],
        1 => 128 + QUARTER_SIN[64 - idx],
        2 => 128 - QUARTER_SIN[idx],
        _ => 128 - QUARTER_SIN[64 - idx],
    }
}

/// Smooth triangle wave mapping phase `0..=255` to `0..=255`.
#[inline]
pub const fn tri8(phase: u8) -> u8 {
    if phase < 128 {
        phase.saturating_mul(2)
    } else {
        (255 - phase).saturating_mul(2)
    }
}

/// Deterministic fast 32-bit hash for flicker, fire turbulence, and twinkle stars.
#[inline]
const fn hash32(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^ (x >> 16)
}

/// Smoothly interpolated 1D value noise (`0..=255`) from a 16.8 fixed-point coordinate.
fn smooth_noise8(coord_fp8: u32, seed: u32) -> u8 {
    let cell = coord_fp8 >> 8;
    let frac = (coord_fp8 & 0xFF) as u16;
    // Smoothstep approx via cosine ease: (1 - cos(pi*f))/2
    let eased = (255u16 - sin8(((frac >> 1) as u8).wrapping_add(64)) as u16) as u32;
    let a = hash32(cell ^ seed) & 0xFF;
    let b = hash32(cell.wrapping_add(1) ^ seed) & 0xFF;
    ((a * (255 - eased) + b * eased + 127) / 255) as u8
}

/// Map speed byte (`0..=255`, 128 = 1.0x) to a scaled time tick.
#[inline]
const fn scaled_time(time_ms: u64, speed: u8) -> u64 {
    let mult = 24u64 + (speed as u64) * 2; // 24..=534, 128 => 280 (~1.09x)
    (time_ms.wrapping_mul(mult)) >> 8
}

/// Pure, stateless, deterministic pattern renderer for the 9-LED Christmas Bulb.
pub struct PatternEngine;

impl PatternEngine {
    /// Render all 9 SK6812RGBW LEDs in daisy-chain wire order (`0..9` = LED9..LED1).
    ///
    /// - `time_ms`: monotonic timestamp in milliseconds
    /// - `identify_active`: when true, flashes crisp white pulses to locate a specific bulb
    /// - `fade_scale`: `255` = full active output, `0..254` = sleep fade-out multiplier
    pub fn render_frame(
        state: &BulbState,
        time_ms: u64,
        identify_active: bool,
        fade_scale: u8,
    ) -> [Rgbw; LED_COUNT] {
        if identify_active && fade_scale != 0 {
            let phase = (time_ms / 140) % 2;
            let c = if phase == 0 {
                Rgbw::new(180, 200, 255, 255)
            } else {
                Rgbw::BLACK
            };
            let mut frame = [c; LED_COUNT];
            apply_power_limit(&mut frame, state.power_limit_ma);
            return frame;
        }

        if !state.power || state.brightness == 0 || fade_scale == 0 {
            return [Rgbw::BLACK; LED_COUNT];
        }

        let mut frame = match state.mode {
            LightMode::Solid { color } => [color; LED_COUNT],
            LightMode::Builtin { pattern, params } => render_builtin(pattern, &params, time_ms),
            LightMode::Custom { custom } => render_custom(&custom, time_ms),
        };

        // Perceptual brightness * fade-out scalar
        let eff_bri = gamma8(((state.brightness as u16 * fade_scale as u16 + 127) / 255) as u8);
        let eff_bri = if eff_bri == 0 && state.brightness > 0 && fade_scale > 12 {
            1
        } else {
            eff_bri
        };

        let mut i = 0;
        while i < LED_COUNT {
            frame[i] = frame[i].scale(eff_bri);
            i += 1;
        }

        apply_power_limit(&mut frame, state.power_limit_ma);
        frame
    }
}

fn render_builtin(
    pattern: BuiltinPattern,
    params: &PatternParams,
    time_ms: u64,
) -> [Rgbw; LED_COUNT] {
    match pattern {
        BuiltinPattern::Solid => [params.primary; LED_COUNT],
        BuiltinPattern::Fire => render_fire(params, time_ms),
        BuiltinPattern::Candle => render_candle(params, time_ms),
        BuiltinPattern::Breathe => render_breathe(params, time_ms),
        BuiltinPattern::Twinkle => render_twinkle(params, time_ms),
        BuiltinPattern::Rainbow => render_rainbow(params, time_ms),
        BuiltinPattern::Aurora => render_aurora(params, time_ms),
        BuiltinPattern::Christmas => render_christmas(params, time_ms),
        BuiltinPattern::Snowfall => render_snowfall(params, time_ms),
    }
}

/// Rising 3×3 organic fireplace flame: hot embers on row 2 (bottom), amber mid row 1, dancing tips row 0.
fn render_fire(params: &PatternParams, time_ms: u64) -> [Rgbw; LED_COUNT] {
    let t = scaled_time(time_ms, params.speed);
    let mut frame = [Rgbw::BLACK; LED_COUNT];
    let ember = Rgbw::new(190, 22, 0, 0);
    let mid = params.primary;
    let tip = params.secondary;

    let mut i = 0;
    while i < LED_COUNT {
        let (x, y) = index_to_xy(i).unwrap_or((1, 1));
        // Upward scrolling noise: lower rows lead upper rows in phase so flames rise!
        let rise_offset = (2 - y) as u64 * 95;
        let coord1 = (((t + rise_offset) * 3) / 4) as u32;
        let coord2 = ((t * 17) / 10) as u32;
        let seed = 0xF1E0_0001u32
            ^ (x as u32).wrapping_mul(0x9E37_79B1)
            ^ (y as u32).wrapping_mul(0x85EB_CA6B);

        let n_slow = smooth_noise8(coord1, seed);
        let n_fast = smooth_noise8(coord2, seed ^ 0x55AA_33CC);
        let turb = ((n_slow as u16 * 3 + n_fast as u16) / 4) as u8;

        // Heat base by vertical row: bottom=hot steady embers, middle=bright flame, top=licking tips
        let row_base: u16 = match y {
            2 => 185,
            1 => 145,
            _ => 85,
        };
        let depth = params.intensity as u16;
        let mod_range = (depth * 140) / 255;
        let raw_heat = row_base
            .saturating_add(((turb as u16) * mod_range) / 255)
            .saturating_sub(mod_range / 2);
        let heat = raw_heat.min(255) as u8;

        let c = if heat < 128 {
            ember.lerp(mid, heat.saturating_mul(2))
        } else {
            mid.lerp(tip, (heat - 128).saturating_mul(2))
        };
        // Slight dim on very cool top tips for dramatic licking effect
        let dim = if y == 0 && heat < 110 {
            110 + heat
        } else {
            255
        };
        frame[i] = c.scale(dim);
        i += 1;
    }
    frame
}

/// Gentle warm candle flicker centered around LED5 with soft organic draft sway.
fn render_candle(params: &PatternParams, time_ms: u64) -> [Rgbw; LED_COUNT] {
    let t = scaled_time(time_ms, params.speed);
    let global_flicker = smooth_noise8((t * 2) as u32, 0xCA4D_1E01);
    let draft = smooth_noise8(((t * 5) / 2) as u32, 0xCA4D_1E99);
    let mut frame = [Rgbw::BLACK; LED_COUNT];

    let mut i = 0;
    while i < LED_COUNT {
        let (x, y) = index_to_xy(i).unwrap_or((1, 1));
        let local = smooth_noise8(((t * 3) / 2) as u32, 0x1234_0000 ^ (i as u32 * 97));
        let combined = ((global_flicker as u16 * 5 + local as u16 * 2 + draft as u16) / 8) as u8;

        let depth = (params.intensity as u16 * 125) / 255;
        let level = (255u16.saturating_sub(depth) + (combined as u16 * depth) / 255).min(255) as u8;

        // Center LED5 & top-center LED6 glow slightly hotter/brighter like a wick
        let wick_bonus = if i == CENTER_LED_INDEX {
            210
        } else if x == 1 && y == 0 {
            160
        } else {
            80
        };
        let color = params.primary.lerp(
            params.secondary,
            ((combined as u16 * wick_bonus) / 255) as u8,
        );
        frame[i] = color.scale(level);
        i += 1;
    }
    frame
}

/// Smooth perceptual breathing pulse across the bulb with subtle radial glow from center.
fn render_breathe(params: &PatternParams, time_ms: u64) -> [Rgbw; LED_COUNT] {
    let t = scaled_time(time_ms, params.speed);
    let base_phase = ((t / 18) & 0xFF) as u8;
    let mut frame = [Rgbw::BLACK; LED_COUNT];

    let mut i = 0;
    while i < LED_COUNT {
        let (x, y) = index_to_xy(i).unwrap_or((1, 1));
        let dist = x.abs_diff(1) + y.abs_diff(1); // 0 center, 1 edge, 2 corner
        let phase = base_phase.wrapping_sub(dist * 14);
        let wave = sin8(phase);
        // Floor determined by inverse intensity so it never fully vanishes unless intensity=255
        let floor = 255u8.saturating_sub(params.intensity);
        let level = floor.saturating_add(((wave as u16 * params.intensity as u16) / 255) as u8);
        let c = params.secondary.lerp(params.primary, level);
        frame[i] = c.scale(level.max(12));
        i += 1;
    }
    frame
}

/// Festive starry twinkle: calm primary bed with independent glittering stars across all 9 LEDs.
fn render_twinkle(params: &PatternParams, time_ms: u64) -> [Rgbw; LED_COUNT] {
    let t = scaled_time(time_ms, params.speed);
    let mut frame = [Rgbw::BLACK; LED_COUNT];

    let mut i = 0;
    while i < LED_COUNT {
        // Each LED has its own prime-ish period so stars sparkle asynchronously
        let period_ms = 1100u64 + (i as u64) * 233;
        let offset = (hash32(0x7A1C_0000 ^ i as u32) as u64) % period_ms;
        let cycle_pos = (t + offset) % period_ms;
        let cycle_id = (t + offset) / period_ms;

        // Decide whether this cycle fires a bright star based on intensity
        let roll = (hash32((cycle_id as u32) ^ (i as u32).wrapping_mul(0x517C_C1B7)) & 0xFF) as u8;
        let threshold = 40u8.saturating_add(((params.intensity as u16 * 195) / 255) as u8);

        let sparkle = if roll <= threshold && cycle_pos < 460 {
            let p = ((cycle_pos * 255) / 460) as u8;
            gamma8(tri8(p))
        } else {
            0
        };

        let base = params.primary.scale(150);
        frame[i] = base.lerp(params.secondary, sparkle);
        i += 1;
    }
    frame
}

/// 2D diagonal rainbow hue wave across the 3×3 grid.
fn render_rainbow(params: &PatternParams, time_ms: u64) -> [Rgbw; LED_COUNT] {
    let t = scaled_time(time_ms, params.speed);
    let base_hue = ((t / 16) % 360) as u16;
    let spread = (params.intensity as u16 * 34) / 255; // 0..34 deg per grid step
    let mut frame = [Rgbw::BLACK; LED_COUNT];

    let mut i = 0;
    while i < LED_COUNT {
        let (x, y) = index_to_xy(i).unwrap_or((1, 1));
        let h = (base_hue + (x as u16 + y as u16) * spread) % 360;
        frame[i] = Rgbw::from_hsv(h, 245, 255);
        i += 1;
    }
    frame
}

/// Slow northern-lights drift blending emerald, teal, violet, and cyan across columns and rows.
fn render_aurora(params: &PatternParams, time_ms: u64) -> [Rgbw; LED_COUNT] {
    let t = scaled_time(time_ms, params.speed);
    let mid_accent = Rgbw::new(15, 165, 245, 18);
    let mut frame = [Rgbw::BLACK; LED_COUNT];

    let mut i = 0;
    while i < LED_COUNT {
        let (x, y) = index_to_xy(i).unwrap_or((1, 1));
        let p1 = ((t / 24) as u8)
            .wrapping_add(x.wrapping_mul(52))
            .wrapping_add(y.wrapping_mul(28));
        let p2 = ((t / 39) as u8)
            .wrapping_sub(x.wrapping_mul(34))
            .wrapping_add(y.wrapping_mul(61));
        let w1 = sin8(p1);
        let w2 = sin8(p2);

        let c = params
            .primary
            .lerp(params.secondary, w1)
            .lerp(mid_accent, w2 / 2);
        let shimmer = 140u8.saturating_add(((w2 as u16 * params.intensity as u16) / 510) as u8);
        frame[i] = c.scale(shimmer);
        i += 1;
    }
    frame
}

/// Classic holiday shimmer alternating red, pine green, and warm gold across the 3×3 matrix.
fn render_christmas(params: &PatternParams, time_ms: u64) -> [Rgbw; LED_COUNT] {
    let t = scaled_time(time_ms, params.speed);
    let gold = Rgbw::new(255, 175, 10, 90);
    let step_ms = 1400u64;
    let step = (t / step_ms) as usize;
    let frac = (((t % step_ms) * 255) / step_ms) as u8;
    // Smooth transition in the last 35% of each beat
    let blend = if frac > 165 {
        (((frac - 165) as u16 * 255) / 90).min(255) as u8
    } else {
        0
    };

    let palette = [params.primary, params.secondary, gold];
    let mut frame = [Rgbw::BLACK; LED_COUNT];

    let mut i = 0;
    while i < LED_COUNT {
        let (x, y) = index_to_xy(i).unwrap_or((1, 1));
        let slot = (x as usize + y as usize + step) % 3;
        let next_slot = (slot + 1) % 3;
        let c = palette[slot].lerp(palette[next_slot], blend);
        let sparkle = 200u8.saturating_add(
            ((sin8(((t / 12) as u8).wrapping_add((i as u8).wrapping_mul(37))) as u16 * 55) / 255)
                as u8,
        );
        frame[i] = c.scale(sparkle);
        i += 1;
    }
    frame
}

/// Cool ice-blue bed with soft white snowflakes drifting downward from top row (y=0) to bottom (y=2).
fn render_snowfall(params: &PatternParams, time_ms: u64) -> [Rgbw; LED_COUNT] {
    let t = scaled_time(time_ms, params.speed);
    let mut frame = [Rgbw::BLACK; LED_COUNT];

    let mut i = 0;
    while i < LED_COUNT {
        let (x, y) = index_to_xy(i).unwrap_or((1, 1));
        // Each column falls at a slightly different speed & phase
        let col_speed = 9u64 + (x as u64) * 3;
        let col_phase = ((t / col_speed) as u8).wrapping_add(x.wrapping_mul(83));
        // Peak shifts downward as y increases
        let flake_phase = col_phase.wrapping_sub(y.wrapping_mul(78));
        let flake_raw = sin8(flake_phase);
        // Sharpen snowflake peak
        let flake = if flake_raw > 140 {
            let norm = (((flake_raw - 140) as u16 * 255) / 115).min(255) as u8;
            ((norm as u16 * params.intensity as u16) / 255) as u8
        } else {
            0
        };
        let bg = params.primary.scale(155);
        frame[i] = bg.lerp(params.secondary, flake);
        i += 1;
    }
    frame
}

fn render_custom(custom: &CustomPattern, time_ms: u64) -> [Rgbw; LED_COUNT] {
    match *custom {
        CustomPattern::Sequence {
            stops,
            len,
            transition,
            speed,
        } => {
            let count = (len as usize).clamp(1, stops.len());
            let mut total_ms: u64 = 0;
            let mut i = 0;
            while i < count {
                total_ms += (stops[i].duration_ds.max(1) as u64) * 100;
                i += 1;
            }
            if total_ms == 0 {
                return [stops[0].color; LED_COUNT];
            }

            let t = scaled_time(time_ms, speed);
            let mut frame = [Rgbw::BLACK; LED_COUNT];

            let mut led = 0;
            while led < LED_COUNT {
                let (x, y) = index_to_xy(led).unwrap_or((1, 1));
                let phase_shift: u64 = match transition {
                    TransitionMode::Snap | TransitionMode::Fade => 0,
                    TransitionMode::Ripple => {
                        let dist = (x.abs_diff(1) + y.abs_diff(1)) as u64;
                        (dist * total_ms) / (count as u64 * 5).max(6)
                    }
                    TransitionMode::Sparkle => {
                        let h = (hash32(0xC057_0000 ^ led as u32) as u64) % 100;
                        (h * total_ms) / 300
                    }
                };
                let pos = (t + phase_shift) % total_ms;
                let mut acc = 0u64;
                let mut idx = 0usize;
                while idx < count {
                    let dur = (stops[idx].duration_ds.max(1) as u64) * 100;
                    if pos < acc + dur || idx + 1 == count {
                        let next_idx = (idx + 1) % count;
                        let local = pos.saturating_sub(acc);
                        let frac = ((local * 255) / dur.max(1)).min(255) as u8;
                        let c = match transition {
                            TransitionMode::Snap => stops[idx].color,
                            TransitionMode::Fade
                            | TransitionMode::Ripple
                            | TransitionMode::Sparkle => {
                                stops[idx].color.lerp(stops[next_idx].color, frac)
                            }
                        };
                        frame[led] = c;
                        break;
                    }
                    acc += dur;
                    idx += 1;
                }
                led += 1;
            }
            frame
        }
        CustomPattern::Paint3x3 {
            leds,
            motion,
            speed,
        } => {
            let t = scaled_time(time_ms, speed);
            let mut frame = leds;
            match motion {
                PaintMotion::Static => frame,
                PaintMotion::Breathe => {
                    let wave = sin8(((t / 16) & 0xFF) as u8);
                    let scale = 65u8.saturating_add(((wave as u16 * 190) / 255) as u8);
                    let mut i = 0;
                    while i < LED_COUNT {
                        frame[i] = frame[i].scale(scale);
                        i += 1;
                    }
                    frame
                }
                PaintMotion::Shimmer => {
                    let mut i = 0;
                    while i < LED_COUNT {
                        let n = smooth_noise8((t * 2) as u32, 0x541A_0000 ^ (i as u32 * 41));
                        let scale = 135u8.saturating_add(((n as u16 * 120) / 255) as u8);
                        frame[i] = frame[i].scale(scale);
                        i += 1;
                    }
                    frame
                }
                PaintMotion::Rotate => {
                    // Smoothly rotate the 8 outer ring LEDs clockwise around center LED5
                    let step_ms = 500u64;
                    let step = ((t / step_ms) as usize) % 8;
                    let frac = (((t % step_ms) * 255) / step_ms) as u8;
                    let mut out = leds;
                    let mut p = 0usize;
                    while p < 8 {
                        let dst = PERIMETER_CW[p];
                        let src_a = PERIMETER_CW[(p + 8 - step) % 8];
                        let src_b = PERIMETER_CW[(p + 7 - step) % 8];
                        out[dst] = leds[src_a].lerp(leds[src_b], frac);
                        p += 1;
                    }
                    out
                }
            }
        }
    }
}
