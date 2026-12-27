//! Deterministic `no_std` integer pattern engine for the 3×3 serpentine SK6812RGBW grid.
//!
//! Renders bit-for-bit identical frames on ESP32-C3 firmware, CLI, Web WASM, and iOS.
//! The shell mixes all nine LEDs. Built-ins need changes in the combined light,
//! even when the individual pixels show distinct colors or motion.

use crate::color::{gamma8, Rgbw};
use crate::hardware::{
    apply_power_limit, estimate_led_current_ma, index_to_xy, CENTER_LED_INDEX, LED_COORDS,
    LED_COUNT, PERIMETER_CW,
};
use crate::state::{
    BuiltinPattern, BulbState, CustomPattern, CustomStop, LightMode, PaintMotion, PatternParams,
    TransitionMode,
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

/// Map speed byte (`0..=255`, 116 = 1.0x) to a scaled time tick.
#[inline]
pub const fn scaled_time(time_ms: u64, speed: u8) -> u64 {
    let mult = 24u64 + (speed as u64) * 2; // 24..=534, 128 => 280 (~1.09x)
    (time_ms.wrapping_mul(mult)) >> 8
}

/// Preview of a mode that only a newer version can render. An even light that no swatch has.
const UNKNOWN_MODE: Rgbw = Rgbw::rgb(128, 128, 128);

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
            LightMode::Unknown => [UNKNOWN_MODE; LED_COUNT],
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

    /// Mean LED current (mA on the 5 V rail) of the current mode over a whole animation.
    ///
    /// Unlike the current of one frame, it stays the same while a pattern moves or a sleep fade
    /// runs, and is right as soon as the mode changes. Runtime estimates need both.
    pub fn average_led_current_ma(state: &BulbState) -> u16 {
        const SAMPLES: u64 = 16;
        /// Speed at which `scaled_time` runs in real time.
        const UNIT_SPEED: u8 = 116;

        // Speed stretches an animation without changing its mean, so use the same one for all.
        let mut state = *state;
        let mut window_ms = 60_000;
        match &mut state.mode {
            LightMode::Solid { .. } | LightMode::Unknown => {}
            LightMode::Builtin { params, .. } => params.speed = UNIT_SPEED,
            LightMode::Custom { custom } => match custom {
                CustomPattern::Sequence {
                    stops, len, speed, ..
                } => {
                    *speed = UNIT_SPEED;
                    // One whole loop, so that every stop counts for its own duration.
                    window_ms = sequence_ms(&stops[..(*len as usize).clamp(1, stops.len())]);
                }
                CustomPattern::Paint3x3 { speed, .. } => *speed = UNIT_SPEED,
            },
        }
        let sum: u32 = (0..SAMPLES)
            .map(|i| {
                let time_ms = (2 * i + 1) * window_ms / (2 * SAMPLES);
                let frame = Self::render_frame(&state, time_ms, false, 255);
                u32::from(estimate_led_current_ma(&frame))
            })
            .sum();
        (sum / SAMPLES as u32) as u16
    }
}

/// Length of one loop of a custom sequence, before speed scaling.
fn sequence_ms(stops: &[CustomStop]) -> u64 {
    stops
        .iter()
        .map(|stop| u64::from(stop.duration_ds.max(1)) * 100)
        .sum()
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

/// A shared gust travels from the embers to the tips, with faster flicker in each column.
fn render_fire(params: &PatternParams, time_ms: u64) -> [Rgbw; LED_COUNT] {
    let t = scaled_time(time_ms, params.speed);
    LED_COORDS.map(|(x, y)| {
        let rise = t + u64::from(y) * 65;
        let gust = smooth_noise8((rise * 3 / 4) as u32, 0xF1E0_0001);
        let flicker = smooth_noise8((rise * 2) as u32, 0x55AA_33CC ^ u32::from(x));
        let noise = (u16::from(gust) * 3 + u16::from(flicker)) / 4;
        let variation = (noise as i16 - 128) * i16::from(params.intensity) / 255;
        let heat = (90 + i16::from(y) * 32 + variation).clamp(0, 255) as u8;
        params
            .primary
            .lerp(params.secondary, heat)
            .scale(110 + heat / 2)
    })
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
            // Round off the peak so a star fades smoothly through the diffuser.
            gamma8(sin8(p.wrapping_sub(64)))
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
        // Keep the mixed light saturated near each primary, especially red.
        frame[i] = Rgbw::from_hsv(h, 255, 255).with_gamma();
        i += 1;
    }
    frame
}

/// Drift through blue between the two aurora colors so green and violet never mix to grey.
fn render_aurora(params: &PatternParams, time_ms: u64) -> [Rgbw; LED_COUNT] {
    let t = scaled_time(time_ms, params.speed);
    let blue = Rgbw::rgb(0, 48, 220);
    let phase = (t / 36) as u8;
    LED_COORDS.map(|(x, y)| {
        let wave = sin8(phase.wrapping_add(x * 9 + y * 5));
        let color = if wave < 128 {
            params.primary.lerp(blue, wave * 2)
        } else {
            blue.lerp(params.secondary, (wave - 128) * 2)
        };
        let shimmer = sin8(((t / 19) as u8).wrapping_sub(x * 18 + y * 8));
        let dim = u16::from(shimmer) * u16::from(params.intensity) / 510;
        color.scale(255 - dim as u8)
    })
}

/// Hold each holiday color across the whole bulb, then dip cleanly into the next color.
fn render_christmas(params: &PatternParams, time_ms: u64) -> [Rgbw; LED_COUNT] {
    const STEP_MS: u64 = 2200;
    // Higher intensity tightens the transition for crisper holds:
    // intensity 255 => 210 ms, default 210 => 300 ms (~302 ms real at speed 115), 0 => 720 ms.
    let fade_ms = 210 + u64::from(255 - params.intensity) * 2;
    let hold_ms = STEP_MS - fade_ms;
    let t = scaled_time(time_ms, params.speed);
    let step = (t / STEP_MS) & 1;
    let local = t % STEP_MS;

    let (from, to) = if step == 0 {
        (params.primary, params.secondary)
    } else {
        (params.secondary, params.primary)
    };

    let color = if local < hold_ms {
        from
    } else {
        let elapsed = local - hold_ms;
        let half = fade_ms / 2;
        if elapsed < half {
            let level = 255 - ((elapsed * 255) / half) as u8;
            from.scale(level)
        } else {
            let level = (((elapsed - half) * 255) / (fade_ms - half)) as u8;
            to.scale(level)
        }
    };
    [color; LED_COUNT]
}

/// A soft front of snow falls down the rows, leaving clear blue between flurries.
fn render_snowfall(params: &PatternParams, time_ms: u64) -> [Rgbw; LED_COUNT] {
    let t = scaled_time(time_ms, params.speed);
    let sky = params.primary.scale(155);
    LED_COORDS.map(|(x, y)| {
        let phase = ((t / 12) as u8).wrapping_sub(y * 30 + x * 12);
        let flake = sin8(phase).saturating_sub(128) * 2;
        let amount = u16::from(flake) * u16::from(params.intensity) / 255;
        sky.lerp(params.secondary, amount as u8)
    })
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
            let total_ms = sequence_ms(&stops[..count]);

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

#[cfg(test)]
mod tests {
    use super::*;

    // The diffuser mixes light from all nine LEDs. Average each physical channel
    // separately so moving the same colors around the board counts as no change.
    fn mixed_frame(pattern: BuiltinPattern, time_ms: u64) -> Rgbw {
        let state = BulbState {
            brightness: 255,
            mode: LightMode::Builtin {
                pattern,
                params: pattern.default_params(),
            },
            ..BulbState::default()
        };
        let frame = PatternEngine::render_frame(&state, time_ms, false, 255);
        let mean = |channel: fn(&Rgbw) -> u8| {
            let sum: u16 = frame.iter().map(channel).map(u16::from).sum();
            (sum / LED_COUNT as u16) as u8
        };
        Rgbw::new(mean(|p| p.r), mean(|p| p.g), mean(|p| p.b), mean(|p| p.w))
    }

    #[test]
    fn animations_survive_diffusion_without_abrupt_steps() {
        for pattern in BuiltinPattern::ALL {
            if pattern == BuiltinPattern::Solid {
                continue;
            }
            let mut low = [255; 4];
            let mut high = [0; 4];
            let mut previous = mixed_frame(pattern, 0).to_grbw_wire();
            for t in (0..12_000).step_by(16) {
                let channels = mixed_frame(pattern, t).to_grbw_wire();
                for i in 0..4 {
                    low[i] = low[i].min(channels[i]);
                    high[i] = high[i].max(channels[i]);
                    assert!(
                        channels[i].abs_diff(previous[i]) < 32,
                        "{pattern:?} jumped at {t} ms"
                    );
                }
                previous = channels;
            }
            // At least one channel should move by 1/8 of full scale over a cycle.
            assert!(
                (0..4).any(|i| high[i] - low[i] >= 32),
                "{pattern:?} looks static"
            );
        }
    }

    #[test]
    fn holiday_holds_both_selected_colors_across_the_whole_bulb() {
        let params = PatternParams {
            primary: Rgbw::rgb(24, 0, 170),
            secondary: Rgbw::rgb(0, 160, 80),
            ..BuiltinPattern::Christmas.default_params()
        };
        for color in [params.primary, params.secondary] {
            let held_ms = (0..6_000)
                .step_by(50)
                .filter(|&t| render_christmas(&params, t) == [color; LED_COUNT])
                .count()
                * 50;
            assert!(held_ms >= 750);
        }
        // Every sampled frame is spatially uniform (no diffuser smear across LEDs).
        for t in (0..6_000).step_by(20) {
            let frame = render_christmas(&params, t);
            assert!(frame.iter().all(|&p| p == frame[0]));
        }
    }

    #[test]
    fn holiday_fades_quickly_without_mixing_yellow() {
        let base = BuiltinPattern::Christmas.default_params();
        assert_eq!(base.primary, Rgbw::rgb(255, 0, 0));
        assert_eq!(base.secondary, Rgbw::rgb(0, 72, 0));
        let fade_ms = |intensity| {
            let params = PatternParams { intensity, ..base };
            (0..2_500)
                .step_by(10)
                .filter(|&t| {
                    let c = render_christmas(&params, t)[0];
                    assert!(c.r == 0 || c.g == 0);
                    assert_eq!((c.b, c.w), (0, 0));
                    c != params.primary && c != params.secondary
                })
                .count()
                * 10
        };
        let normal = fade_ms(base.intensity);
        assert!((250..=330).contains(&normal));
        assert!(fade_ms(255) < normal && normal < fade_ms(0));
    }

    #[test]
    fn fire_and_candle_stay_warm_through_the_diffuser() {
        for pattern in [BuiltinPattern::Fire, BuiltinPattern::Candle] {
            for t in (0..12_000).step_by(16) {
                let p = mixed_frame(pattern, t);
                assert!(p.r > 0 && p.b == 0);
                // Upper edge of orange on this bulb, allowing for integer rounding.
                assert!(
                    u16::from(p.g) * 255 <= u16::from(p.r) * 33,
                    "{pattern:?} at {t}: {p:?}"
                );
                if pattern == BuiltinPattern::Fire {
                    assert_eq!(p.w, 0);
                } else {
                    assert!((1..=24).contains(&p.w));
                }
            }
        }
    }

    #[test]
    fn aurora_reaches_both_hues() {
        let mut aurora = (0..14_000)
            .step_by(100)
            .map(|t| mixed_frame(BuiltinPattern::Aurora, t));
        assert!(aurora.clone().any(|p| p.g > 100 && p.r < 10 && p.b < 50));
        assert!(aurora.any(|p| p.r > 100 && p.g < 10 && p.b > 50));
    }

    #[test]
    fn snow_clears_between_flurries() {
        let mut snow = (0..4_000)
            .step_by(100)
            .map(|t| mixed_frame(BuiltinPattern::Snowfall, t));
        assert!(snow.clone().any(|p| p.w == 0 && p.b > p.g));
        assert!(snow.any(|p| p.w > 80));
    }
}
