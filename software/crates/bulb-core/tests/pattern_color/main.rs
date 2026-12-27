//! Regression tests for visible color conversions, palette swatches, current-limit hue
//! preservation, built-in patterns, and custom sequences/paint motions.
//!
//! These tests check user-visible properties (smoothness, loop seams, parameter effects,
//! non-blackout guarantees, and perceptual color behavior) without mirroring internal formulas.

mod builtin;
mod color;
mod custom;
mod pipeline;

use bulb_core::hardware::{CENTER_LED_INDEX, MIN_POWER_LIMIT_MA, PERIMETER_CW};
use bulb_core::*;

fn channels(c: Rgbw) -> [u8; 4] {
    [c.r, c.g, c.b, c.w]
}

fn channel_sum(c: Rgbw) -> u32 {
    u32::from(c.r) + u32::from(c.g) + u32::from(c.b) + u32::from(c.w)
}

fn frame_sum(frame: &[Rgbw; LED_COUNT]) -> u32 {
    frame.iter().map(|&p| channel_sum(p)).sum()
}

fn max_channel_diff(a: Rgbw, b: Rgbw) -> u8 {
    a.r.abs_diff(b.r)
        .max(a.g.abs_diff(b.g))
        .max(a.b.abs_diff(b.b))
        .max(a.w.abs_diff(b.w))
}

fn max_frame_diff(a: &[Rgbw; LED_COUNT], b: &[Rgbw; LED_COUNT]) -> u8 {
    a.iter()
        .zip(b.iter())
        .map(|(&x, &y)| max_channel_diff(x, y))
        .max()
        .unwrap_or(0)
}

fn frame_delta_sum(a: &[Rgbw; LED_COUNT], b: &[Rgbw; LED_COUNT]) -> u32 {
    a.iter()
        .zip(b.iter())
        .map(|(&x, &y)| {
            u32::from(x.r.abs_diff(y.r))
                + u32::from(x.g.abs_diff(y.g))
                + u32::from(x.b.abs_diff(y.b))
                + u32::from(x.w.abs_diff(y.w))
        })
        .sum()
}

fn full_state(mode: LightMode) -> BulbState {
    BulbState {
        power: true,
        brightness: 255,
        mode,
        power_limit_ma: hardware::MAX_POWER_LIMIT_MA,
        ..BulbState::default()
    }
}

fn hue_distance(a: u16, b: u16) -> u16 {
    let diff = a.abs_diff(b) % 360;
    diff.min(360 - diff)
}

fn render_builtin_frame(
    pattern: BuiltinPattern,
    params: PatternParams,
    time_ms: u64,
) -> [Rgbw; LED_COUNT] {
    let state = full_state(LightMode::Builtin { pattern, params });
    PatternEngine::render_frame(&state, time_ms, false, 255)
}
