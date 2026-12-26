//! Regression tests for visible color conversions, palette swatches, current-limit hue
//! preservation, built-in patterns, and custom sequences/paint motions.
//!
//! These tests check user-visible properties (smoothness, loop seams, parameter effects,
//! non-blackout guarantees, and perceptual color behavior) without mirroring internal formulas.
//!
//! ## Mutation-testing note (`bulb-core` `color.rs` & `pattern.rs`)
//!
//! Audited with `cargo-mutants --no-config --profile mutants --jobs 3 --timeout 25`:
//! - `crates/bulb-core/src/color.rs` (404 mutants, `--lib --tests`):
//!   - Baseline run: 378 caught, 16 missed, 10 unviable, 0 timeouts.
//!   - Targeted re-check after adding `to_hsv().h < 360` and non-warm `picker_preview()` identity
//!     assertions: closed both real behavioral survivors (`color.rs:237:26`, `color.rs:275:40`),
//!     leaving 14 unresolved survivors: 12 mathematically equivalent boundary/bitwise mutations
//!     (`from_kelvin` clamp `</>`, `bulb_hsv` `b > r`/`b > g`, `to_hsv` min/max `</>`,
//!     `from_hex` `|`->`^`, `to_srgb_preview` `> 255`) and 2 +/-1 rounding-bias mutations in
//!     `bulb_hsv` (`span / 2`, `width / 2`).
//! - `crates/bulb-core/src/pattern.rs` (473 mutants, `--lib --test pattern_color`):
//!   - Baseline run: 374 caught, 89 missed, 10 timeouts (all 10 timeouts are `i += 1` -> `i *= 1`
//!     infinite loops in `while` loops).
//!   - Targeted re-check after adding deterministic power/brightness/fade blackout checks, sleep
//!     fade floor boundary, Fire ember-vs-tip margin, Candle peak brightness and wick/tip geometry,
//!     Breathe 3-ring radial phase lag, Twinkle `intensity = 255` monotonicity, Rainbow 2D diagonal,
//!     `intensity = 255` spread, and ~17.4 min long-uptime wrap seam, Christmas `t = 0` primary
//!     start, Snowfall column variation, Ripple phase lag, and Paint3x3 `Breathe`/`Shimmer`
//!     contrast: closed 21 high-value behavioral survivors across those functions.
//!   - Remaining unresolved survivors (68) fall into four benign categories:
//!     1. Equivalent/defensive checks (`render_frame:103:50`, `116:59`, `render_twinkle:241:57`,
//!        `render_rainbow:266:61`, `render_christmas:309:26`, `314:20`, `render_custom:376:27`,
//!        `378:47`).
//!     2. PRNG bit-mixing internals (`hash32`, `render_fire`, `render_candle`, `render_twinkle`,
//!        `render_custom` Sparkle/Shimmer seed hashes).
//!     3. Aesthetic wave/noise frequency weights and phase inversions (`render_fire` gust/flicker
//!        rates and symmetric noise sign, `render_candle` draft/local noise rates, `render_breathe`
//!        and `PaintMotion::Breathe` `& 0xFF` -> `^ 0xFF`, `render_aurora` coupled x/y wave weights,
//!        `render_snowfall` `x * 12` -> `x + 12`, `render_custom` Ripple denominator `count * 5`).
//!     4. Loop-counter infinite-loop timeouts (`+= 1` -> `*= 1`, 10 mutants).
//! - Limitations: focused runs used `--no-config` on `bulb-core` tests only (excluding `bulb-client`,
//!   `bulb-ffi`, and `bulb-web` test packages) and did not mutate `hardware.rs` directly; current-limit
//!   hue preservation is verified behaviorally here alongside `tests/behavior.rs` and `tests/properties/render.rs`.

use bulb_core::hardware::{CENTER_LED_INDEX, MIN_POWER_LIMIT_MA, PERIMETER_CW};
use bulb_core::pattern::{scaled_time, sin8, tri8};
use bulb_core::text_cmd::parse_single_color;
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

fn hue_distance(a: u16, b: u16) -> u16 {
    let diff = a.abs_diff(b) % 360;
    diff.min(360 - diff)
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

fn render_builtin_frame(
    pattern: BuiltinPattern,
    params: PatternParams,
    time_ms: u64,
) -> [Rgbw; LED_COUNT] {
    let state = full_state(LightMode::Builtin { pattern, params });
    PatternEngine::render_frame(&state, time_ms, false, 255)
}

fn make_sequence(active: &[(Rgbw, u16)], transition: TransitionMode, speed: u8) -> CustomPattern {
    let mut stops = [CustomStop::default(); MAX_CUSTOM_STOPS];
    for (dst, &(color, duration_ds)) in stops.iter_mut().zip(active.iter()) {
        *dst = CustomStop { color, duration_ds };
    }
    CustomPattern::Sequence {
        stops,
        len: active.len() as u8,
        transition,
        speed,
    }
}

// ---------------------------------------------------------------------------
// Palette & Color conversions
// ---------------------------------------------------------------------------

#[test]
fn palette_swatches_are_complete_distinct_and_match_text_names() {
    assert_eq!(PALETTE_NAMES.len(), 18);
    assert_eq!(PALETTE_SWATCHES.len(), PALETTE_NAMES.len());

    let mut previews = Vec::with_capacity(PALETTE_SWATCHES.len());
    for (i, (&name, &swatch)) in PALETTE_NAMES
        .iter()
        .zip(PALETTE_SWATCHES.iter())
        .enumerate()
    {
        assert_ne!(swatch, Rgbw::BLACK, "palette swatch {name} is black");
        assert_eq!(
            parse_single_color(name),
            Ok(swatch),
            "text parser disagrees with palette swatch {name}"
        );
        for (j, &other) in PALETTE_SWATCHES.iter().enumerate() {
            if i != j {
                assert_ne!(swatch, other, "duplicate palette swatch at {name}");
            }
        }
        let preview = swatch.picker_preview();
        assert_ne!(preview, (0, 0, 0), "black preview for {name}");
        assert!(
            !previews.contains(&preview),
            "duplicate preview {preview:?} for {name}"
        );
        previews.push(preview);
    }

    // White row: candlelight (warm amber + full white), pure warm-white die, cool frost.
    let candlelight = PALETTE_SWATCHES[0];
    let white = PALETTE_SWATCHES[1];
    let frost = PALETTE_SWATCHES[2];
    assert!(candlelight.w == 255 && candlelight.r > candlelight.g && candlelight.b == 0);
    assert_eq!(white, Rgbw::new(0, 0, 0, 255));
    assert!(frost.b > frost.g && frost.g > frost.r && frost.w > 0);

    // Warm classic progression: red -> orange -> gold increases green without overtaking red.
    let red = PALETTE_SWATCHES[3];
    let orange = PALETTE_SWATCHES[4];
    let gold = PALETTE_SWATCHES[5];
    assert_eq!(red, Rgbw::rgb(255, 0, 0));
    assert!(orange.r == 255 && orange.g > red.g && orange.b == 0);
    assert!(gold.r == 255 && gold.g > orange.g && gold.b == 0);

    // Pastels (indices 12..18) soften tints with the dedicated white die rather than gray RGB.
    for (&name, &swatch) in PALETTE_NAMES[12..]
        .iter()
        .zip(PALETTE_SWATCHES[12..].iter())
    {
        assert!(swatch.w >= 160, "pastel {name} should use white die");
        assert!(
            swatch.r == 0 || swatch.g == 0 || swatch.b == 0,
            "pastel {name} should not mix equal RGB gray"
        );
        assert!(
            swatch.r.max(swatch.g).max(swatch.b) >= 80,
            "pastel {name} lost its tint"
        );
    }
}

#[test]
fn gamma_is_perceptual_monotonic_and_applies_to_all_channels() {
    assert_eq!(gamma8(0), 0);
    assert_eq!(gamma8(255), 255);
    for v in 0u8..255 {
        let a = gamma8(v);
        let b = gamma8(v + 1);
        assert!(b >= a, "gamma reversed at {v}: {a} -> {b}");
        assert!(b - a <= 4, "gamma jumped at {v}: {a} -> {b}");
        assert!(a <= v, "gamma brightened above linear at {v}: {a}");
    }
    // Perceptual gamma makes half-scale visibly dimmer than linear 128.
    assert!((30..=75).contains(&gamma8(128)));

    let c = Rgbw::new(40, 128, 200, 255);
    let g = c.with_gamma();
    assert_eq!(
        g,
        Rgbw::new(gamma8(40), gamma8(128), gamma8(200), gamma8(255))
    );
    assert!(g.r < g.g && g.g < g.b && g.b < g.w);
}

#[test]
fn kelvin_clamps_endpoints_and_progresses_cleanly() {
    let low = Rgbw::from_kelvin(1_800);
    let mid = Rgbw::from_kelvin(3_000);
    let high = Rgbw::from_kelvin(6_500);

    assert_eq!(Rgbw::from_kelvin(0), low);
    assert_eq!(Rgbw::from_kelvin(1_000), low);
    assert_eq!(Rgbw::from_kelvin(1_799), low);
    assert_eq!(Rgbw::from_kelvin(6_501), high);
    assert_eq!(Rgbw::from_kelvin(12_000), high);

    // 1800K is amber + partial white, 3000K is pure white die, 6500K is cool blue + white.
    assert!(low.r > low.g && low.g > 0 && low.b == 0 && low.w > 0);
    assert_eq!(mid, Rgbw::new(0, 0, 0, 255));
    assert!(high.b == 255 && high.b > high.g && high.g > high.r && high.w > 0);

    // Warm half (1800..3000K): amber drops out as warm-white die reaches full.
    for k in (1_800..3_000).step_by(25) {
        let a = Rgbw::from_kelvin(k);
        let b = Rgbw::from_kelvin(k + 25);
        assert!(b.r <= a.r && b.g <= a.g && b.b == 0 && b.w >= a.w);
    }
    // Cool half (3000..6500K): blue/cool tint rises monotonically while warm white eases off.
    for k in (3_000..6_500).step_by(25) {
        let a = Rgbw::from_kelvin(k);
        let b = Rgbw::from_kelvin(k + 25);
        assert!(b.r >= a.r && b.g >= a.g && b.b >= a.b && b.w <= a.w);
    }
}

#[test]
fn hsv_wheel_is_smooth_across_sectors_and_wrap_seam() {
    // Cardinal primary and secondary landmarks.
    assert_eq!(Rgbw::from_hsv(0, 255, 255), Rgbw::rgb(255, 0, 0));
    assert_eq!(Rgbw::from_hsv(60, 255, 255), Rgbw::rgb(255, 255, 0));
    assert_eq!(Rgbw::from_hsv(120, 255, 255), Rgbw::rgb(0, 255, 0));
    assert_eq!(Rgbw::from_hsv(180, 255, 255), Rgbw::rgb(0, 255, 255));
    assert_eq!(Rgbw::from_hsv(240, 255, 255), Rgbw::rgb(0, 0, 255));
    assert_eq!(Rgbw::from_hsv(300, 255, 255), Rgbw::rgb(255, 0, 255));

    // Smooth 1-degree progression around the full 360-degree wheel including 359 -> 0 seam.
    for h in 0..360u16 {
        let cur = Rgbw::from_hsv(h, 255, 255);
        let next = Rgbw::from_hsv((h + 1) % 360, 255, 255);
        assert_eq!(cur.w, 0);
        assert_eq!(cur, Rgbw::from_hsv(h + 360, 255, 255));
        assert_eq!(cur.r.max(cur.g).max(cur.b), 255);
        assert_eq!(cur.r.min(cur.g).min(cur.b), 0);
        assert!(
            max_channel_diff(cur, next) <= 5,
            "HSV jump at {h}->{}: {cur:?} vs {next:?}",
            (h + 1) % 360
        );
    }

    // Zero saturation -> neutral gray; zero value -> black.
    for h in (0..360).step_by(37) {
        assert_eq!(Rgbw::from_hsv(h, 0, 140), Rgbw::rgb(140, 140, 140));
        assert_eq!(Rgbw::from_hsv(h, 255, 0), Rgbw::BLACK);
    }

    // Saturation and value monotonicity.
    for s in 0u8..255 {
        let a = Rgbw::from_hsv(210, s, 200);
        let b = Rgbw::from_hsv(210, s + 1, 200);
        assert!(b.r.min(b.g).min(b.b) <= a.r.min(a.g).min(a.b));
        assert_eq!(a.r.max(a.g).max(a.b), 200);
    }
    for v in 0u8..255 {
        let a = Rgbw::from_hsv(140, 180, v);
        let b = Rgbw::from_hsv(140, 180, v + 1);
        for (ca, cb) in channels(a).into_iter().zip(channels(b)) {
            assert!(cb >= ca);
        }
    }

    // Round-trip `to_hsv` across all 6 sectors and multiple saturations/values.
    for (s, v) in [(255u8, 255u8), (180, 220), (120, 160)] {
        for h in (0..360u16).step_by(5) {
            let back = Rgbw::from_hsv(h, s, v).to_hsv();
            assert!(back.h < 360, "to_hsv returned out-of-range hue: {back:?}");
            assert!(
                hue_distance(h, back.h) <= 3,
                "HSV roundtrip hue mismatch at ({h},{s},{v}) -> {back:?}"
            );
            assert!(back.s.abs_diff(s) <= 3);
            assert_eq!(back.v, v);
        }
    }
    assert_eq!(
        Rgbw::rgb(255, 0, 0).to_hsv(),
        Hsv {
            h: 0,
            s: 255,
            v: 255
        }
    );

    // Neutral gray / black and warm-white preview readback.
    assert_eq!(Rgbw::BLACK.to_hsv(), Hsv { h: 0, s: 0, v: 0 });
    assert_eq!(Rgbw::rgb(90, 90, 90).to_hsv(), Hsv { h: 0, s: 0, v: 90 });
    let warm_hsv = Rgbw::new(0, 0, 0, 255).to_hsv();
    assert!(
        (25..=45).contains(&warm_hsv.h) && warm_hsv.s > 40 && warm_hsv.v == 255,
        "unexpected warm white HSV: {warm_hsv:?}"
    );
}

#[test]
fn bulb_hsv_calibrates_warm_hues_smoothly_and_ignores_white_channel() {
    // Product spec: at full S/V, 30° sends red 255 and green 30.
    assert_eq!(Rgbw::from_bulb_hsv(30, 255, 255), Rgbw::rgb(255, 30, 0));
    assert_eq!(Rgbw::from_bulb_hsv(0, 255, 255), Rgbw::rgb(255, 0, 0));
    assert_eq!(Rgbw::from_bulb_hsv(120, 255, 255), Rgbw::rgb(0, 255, 0));

    // Warm curve keeps green lower than linear HSV in orange/gold, and matches raw HSV for >= 120°.
    for h in 1..120u16 {
        let bulb = Rgbw::from_bulb_hsv(h, 255, 255);
        assert_eq!(bulb.b, 0);
        assert_eq!(bulb.w, 0);
        if h <= 60 {
            let linear = Rgbw::from_hsv(h, 255, 255);
            assert!(
                bulb.g < linear.g,
                "expected lower green at {h}°: bulb={bulb:?}, linear={linear:?}"
            );
        }
    }
    for h in 120..360u16 {
        assert_eq!(
            Rgbw::from_bulb_hsv(h, 210, 190),
            Rgbw::from_hsv(h, 210, 190)
        );
    }

    // Smooth around the full 360-degree wheel including all warm breakpoints and wrap seam.
    for h in 0..360u16 {
        let a = Rgbw::from_bulb_hsv(h, 255, 255);
        let b = Rgbw::from_bulb_hsv((h + 1) % 360, 255, 255);
        assert_eq!(a, Rgbw::from_bulb_hsv(h + 360, 255, 255));
        assert!(
            max_channel_diff(a, b) <= 10,
            "bulb HSV jump at {h}->{}: {a:?} -> {b:?}",
            (h + 1) % 360
        );
    }

    // Editor readback ignores independent white channel at all brightness levels.
    for (r, g, b) in [
        (0, 0, 0),
        (10, 2, 0),
        (255, 30, 0),
        (18, 120, 255),
        (80, 80, 80),
    ] {
        let base = Rgbw::new(r, g, b, 0).bulb_hsv();
        for w in [1, 64, 180, 255] {
            assert_eq!(Rgbw::new(r, g, b, w).bulb_hsv(), base);
        }
    }

    // Round-trip across both warm and cool halves at full and partial saturation/value.
    for (s, v) in [(255u8, 255u8), (200, 200), (140, 180)] {
        for h in (0..360u16).step_by(3) {
            let color = Rgbw::from_bulb_hsv(h, s, v);
            let back = Rgbw { w: 120, ..color }.bulb_hsv();
            assert!(
                hue_distance(h, back.h) <= 2,
                "bulb_hsv roundtrip mismatch at ({h},{s},{v}): {color:?} -> {back:?}"
            );
            assert!(back.s.abs_diff(s) <= 3);
            assert_eq!(back.v, v);
        }
    }
}

#[test]
fn previews_preserve_warm_calibration_cool_tints_and_smoothness() {
    assert_eq!(Rgbw::BLACK.to_srgb_preview(), (0, 0, 0));
    assert_eq!(Rgbw::BLACK.picker_preview(), (0, 0, 0));
    assert_eq!(Rgbw::rgb(12, 34, 56).to_srgb_preview(), (12, 34, 56));

    // Warm-white die previews as warm ~3000K white (R > G > B > 0).
    let (wr, wg, wb) = Rgbw::new(0, 0, 0, 255).to_srgb_preview();
    assert!(wr == 255 && wr > wg && wg > wb && wb > 150);
    assert_eq!(Rgbw::new(0, 0, 0, 255).picker_preview(), (wr, wg, wb));

    // Bright RGB+W saturates cleanly without wrapping.
    assert_eq!(
        Rgbw::new(200, 200, 200, 255).to_srgb_preview(),
        (255, 255, 255)
    );

    // Warm calibrated orange/gold shows perceptual orange/yellow green level in picker preview.
    let orange = Rgbw::from_bulb_hsv(30, 255, 255);
    let (_, raw_g, _) = orange.to_srgb_preview();
    let (pr, pg, pb) = orange.picker_preview();
    assert!(pr == 255 && pg > raw_g + 60 && pb == 0);

    // Non-warm RGB colors with no white channel pass through picker_preview untouched.
    for (r, g, b) in [(255, 10, 50), (10, 255, 50), (18, 120, 255), (210, 24, 240)] {
        assert_eq!(Rgbw::rgb(r, g, b).picker_preview(), (r, g, b));
    }

    // Cool whites remain distinct (blue doesn't clip away the temperature difference).
    let k4500 = Rgbw::from_kelvin(4_500).picker_preview();
    let k6500 = Rgbw::from_kelvin(6_500).picker_preview();
    assert!(k6500.0 < k4500.0 && k6500.2 == 255);

    // Preview stays smooth across the full bulb hue wheel, including the 120° seam and 359°->0°.
    for w in [0u8, 128] {
        for h in 0..360u16 {
            let a = Rgbw {
                w,
                ..Rgbw::from_bulb_hsv(h, 255, 255)
            }
            .picker_preview();
            let b = Rgbw {
                w,
                ..Rgbw::from_bulb_hsv((h + 1) % 360, 255, 255)
            }
            .picker_preview();
            let jump =
                a.0.abs_diff(b.0)
                    .max(a.1.abs_diff(b.1))
                    .max(a.2.abs_diff(b.2));
            assert!(
                jump <= 10,
                "picker_preview jumped at h={h}, w={w}: {a:?} -> {b:?}"
            );
        }
    }
}

#[test]
fn hex_wire_order_and_channel_operations_are_exact() {
    // Hex parsing: 6- and 8-digit with or without '#', mixed case, and invalid rejections.
    assert_eq!(
        Rgbw::from_hex("#12aB34"),
        Some(Rgbw::new(0x12, 0xAB, 0x34, 0))
    );
    assert_eq!(Rgbw::from_hex("00ff80"), Some(Rgbw::new(0, 255, 128, 0)));
    assert_eq!(
        Rgbw::from_hex("#fF01a0C9"),
        Some(Rgbw::new(0xFF, 0x01, 0xA0, 0xC9))
    );
    assert_eq!(
        Rgbw::from_hex("10203040"),
        Some(Rgbw::new(0x10, 0x20, 0x30, 0x40))
    );
    for bad in [
        "",
        "#",
        "#12345",
        "#1234567",
        "#123456789",
        "##112233",
        "#12345g",
        "#12345/",
        "#12345:",
        "#12345@",
        "#12345`",
        "#12345G",
    ] {
        assert_eq!(Rgbw::from_hex(bad), None, "unexpectedly parsed {bad:?}");
    }

    // SK6812RGBW wire order is [G, R, B, W].
    assert_eq!(Rgbw::new(10, 20, 30, 40).to_grbw_wire(), [20, 10, 30, 40]);

    // Lerp endpoints, symmetry, midpoint, self-lerp, and step-by-step smoothness.
    let a = Rgbw::new(20, 200, 50, 10);
    let b = Rgbw::new(220, 40, 250, 190);
    assert_eq!(a.lerp(b, 0), a);
    assert_eq!(a.lerp(b, 255), b);
    assert_eq!(a.lerp(a, 123), a);
    let mid = a.lerp(b, 128);
    assert!(mid.r.abs_diff(120) <= 1 && mid.g.abs_diff(120) <= 1);
    assert!(mid.b.abs_diff(150) <= 1 && mid.w.abs_diff(100) <= 1);
    for t in 0u8..=255 {
        assert!(max_channel_diff(a.lerp(b, t), b.lerp(a, 255 - t)) <= 1);
    }
    let full = Rgbw::new(255, 255, 255, 255);
    for t in 0u8..255 {
        let p = Rgbw::BLACK.lerp(full, t);
        let q = Rgbw::BLACK.lerp(full, t + 1);
        assert!(max_channel_diff(p, q) <= 1);
    }

    // Scale preserves endpoints and halves cleanly.
    let c = Rgbw::new(100, 200, 50, 250);
    assert_eq!(c.scale(0), Rgbw::BLACK);
    assert_eq!(c.scale(255), c);
    let half = c.scale(128);
    assert!(
        half.r.abs_diff(50) <= 1
            && half.g.abs_diff(100) <= 1
            && half.b.abs_diff(25) <= 1
            && half.w.abs_diff(125) <= 1
    );

    // Saturating add never wraps.
    assert_eq!(
        Rgbw::new(200, 100, 250, 10).saturating_add(Rgbw::new(100, 50, 20, 250)),
        Rgbw::new(255, 150, 255, 255)
    );
}

// ---------------------------------------------------------------------------
// Waveform primitives, power limit hue preservation & render pipeline
// ---------------------------------------------------------------------------

#[test]
fn waveforms_and_scaled_time_are_smooth_periodic_and_monotonic() {
    // sin8: smooth across 0..=255 including 255 -> 0 wrap seam.
    let mut min_s = 255u8;
    let mut max_s = 0u8;
    for p in 0u8..=255 {
        let cur = sin8(p);
        let next = sin8(p.wrapping_add(1));
        min_s = min_s.min(cur);
        max_s = max_s.max(cur);
        assert!(
            cur.abs_diff(next) <= 4,
            "sin8 jumped at {p}: {cur} -> {next}"
        );
    }
    assert!(min_s <= 2 && max_s >= 254);
    assert_eq!(sin8(0), 128);
    assert_eq!(sin8(64), 255);
    assert_eq!(sin8(128), 128);
    assert_eq!(sin8(192), 1);

    // tri8: smooth triangle wave with clean wrap seam and symmetry.
    for p in 0u8..=255 {
        let cur = tri8(p);
        let next = tri8(p.wrapping_add(1));
        assert!(
            cur.abs_diff(next) <= 2,
            "tri8 jumped at {p}: {cur} -> {next}"
        );
        assert!(cur.abs_diff(tri8(255 - p)) <= 2);
    }
    assert_eq!(tri8(0), 0);
    assert!(tri8(127) >= 254 && tri8(128) >= 254);

    // scaled_time: speed 116 is exact 1.0x playback; speed 0 still advances; monotonic in both args.
    assert_eq!(scaled_time(1_000, 116), 1_000);
    assert_eq!(scaled_time(60_000, 116), 60_000);
    assert!(scaled_time(10_000, 0) > 0);
    for s in 0u8..255 {
        assert!(scaled_time(10_000, s + 1) > scaled_time(10_000, s));
    }
    let mut prev = 0;
    for t in (0..50_000u64).step_by(333) {
        let cur = scaled_time(t, 180);
        assert!(cur >= prev);
        prev = cur;
    }
}

#[test]
fn current_limit_preserves_hue_proportions_and_avoids_blackouts() {
    // Check every palette swatch under tight current caps.
    for (&name, &swatch) in PALETTE_NAMES.iter().zip(PALETTE_SWATCHES.iter()) {
        let unlimited = [swatch; LED_COUNT];
        for limit in [100u16, 180, 300, 450] {
            let mut limited = unlimited;
            apply_power_limit(&mut limited, limit);
            assert!(
                estimate_led_current_ma(&limited) <= limit,
                "{name} exceeded {limit} mA"
            );
            assert_ne!(
                limited[0],
                Rgbw::BLACK,
                "{name} blacked out under {limit} mA"
            );
            // Uniform scaling across all 4 channels preserves relative tint ratios.
            let before = estimate_led_current_ma(&unlimited);
            if before > limit {
                let ratio = f64::from(limit - 9) / f64::from(before - 9);
                for (b, a) in channels(swatch).into_iter().zip(channels(limited[0])) {
                    let ideal = f64::from(b) * ratio;
                    assert!(
                        (ideal - f64::from(a)).abs() <= 2.0,
                        "{name} at {limit}mA: channel {b} -> {a} (expected ~{ideal:.1})"
                    );
                }
            } else {
                assert_eq!(limited, unlimited);
            }
            // For pure RGB swatches, hue angle stays within 3° under current limiting.
            if swatch.w == 0 && swatch.r.max(swatch.g).max(swatch.b) >= 120 {
                let h_before = swatch.to_hsv().h;
                let h_after = limited[0].to_hsv().h;
                assert!(
                    hue_distance(h_before, h_after) <= 3,
                    "{name} hue shifted at {limit}mA: {h_before}° -> {h_after}°"
                );
            }
        }
    }

    // Zero limit disables limiting.
    let bright = [Rgbw::new(255, 255, 255, 255); LED_COUNT];
    let mut untouched = bright;
    apply_power_limit(&mut untouched, 0);
    assert_eq!(untouched, bright);

    // Current limit on animated patterns still keeps them visibly lit and within budget.
    for pattern in [
        BuiltinPattern::Fire,
        BuiltinPattern::Rainbow,
        BuiltinPattern::Aurora,
        BuiltinPattern::Snowfall,
    ] {
        let state = BulbState {
            power: true,
            brightness: 255,
            power_limit_ma: MIN_POWER_LIMIT_MA,
            mode: LightMode::Builtin {
                pattern,
                params: pattern.default_params(),
            },
            ..BulbState::default()
        };
        for t in (0..4_000).step_by(200) {
            let frame = PatternEngine::render_frame(&state, t, false, 255);
            assert!(estimate_led_current_ma(&frame) <= MIN_POWER_LIMIT_MA);
            assert!(
                frame_sum(&frame) > 0,
                "{pattern:?} blacked out under min power limit at {t}ms"
            );
        }
    }
}

#[test]
fn render_frame_handles_power_brightness_fade_and_identify() {
    let color = Rgbw::new(255, 180, 90, 200);
    let solid = full_state(LightMode::Solid { color });

    // Solid mode is uniform and constant in time.
    let f0 = PatternEngine::render_frame(&solid, 0, false, 255);
    let f1 = PatternEngine::render_frame(&solid, 99_999, false, 255);
    assert_eq!(f0, [color; LED_COUNT]);
    assert_eq!(f0, f1);

    // BuiltinPattern::Solid renders primary uniformly.
    let bp_solid = render_builtin_frame(
        BuiltinPattern::Solid,
        PatternParams {
            primary: color,
            ..BuiltinPattern::Solid.default_params()
        },
        12_345,
    );
    assert_eq!(bp_solid, [color; LED_COUNT]);

    // Off, zero brightness, or zero fade each independently turn all LEDs black.
    assert_eq!(
        PatternEngine::render_frame(
            &BulbState {
                power: false,
                ..solid
            },
            0,
            false,
            255
        ),
        [Rgbw::BLACK; LED_COUNT]
    );
    assert_eq!(
        PatternEngine::render_frame(
            &BulbState {
                brightness: 0,
                ..solid
            },
            0,
            false,
            255
        ),
        [Rgbw::BLACK; LED_COUNT]
    );
    assert_eq!(
        PatternEngine::render_frame(&solid, 0, false, 0),
        [Rgbw::BLACK; LED_COUNT]
    );

    // Low-brightness non-blackout floor: brightness=1 stays faintly lit when active,
    // while deep sleep fade (fade_scale <= 12) can still reach pure black.
    let dim_state = BulbState {
        brightness: 1,
        ..solid
    };
    let dim_frame = PatternEngine::render_frame(&dim_state, 0, false, 255);
    assert!(
        frame_sum(&dim_frame) > 0,
        "brightness=1 blacked out prematurely"
    );
    assert!(
        frame_sum(&PatternEngine::render_frame(&dim_state, 0, false, 13)) > 0,
        "fade_scale=13 should stay above sleep blackout floor"
    );
    assert_eq!(
        PatternEngine::render_frame(&dim_state, 0, false, 12),
        [Rgbw::BLACK; LED_COUNT]
    );

    // Brightness and fade_scale are monotonic, and brightness=128 is perceptually dimmer than half.
    let mut prev_sum = 0;
    for b in 0u8..=255 {
        let s = BulbState {
            brightness: b,
            ..solid
        };
        let sum = frame_sum(&PatternEngine::render_frame(&s, 0, false, 255));
        assert!(sum >= prev_sum, "brightness reversed at {b}");
        prev_sum = sum;
    }
    let half_bri = frame_sum(&PatternEngine::render_frame(
        &BulbState {
            brightness: 128,
            ..solid
        },
        0,
        false,
        255,
    ));
    let full_bri = frame_sum(&f0);
    assert!(
        half_bri < full_bri / 3,
        "brightness curve should apply gamma"
    );

    let mut prev_fade = 0;
    for fade in 0u8..=255 {
        let sum = frame_sum(&PatternEngine::render_frame(&solid, 0, false, fade));
        assert!(sum >= prev_fade, "fade reversed at {fade}");
        prev_fade = sum;
    }

    // Identify flashes bright crisp white even when power is off or brightness is 0,
    // respects power limit, alternates on/off, and is suppressed when fade_scale == 0.
    let off_bulb = BulbState {
        power: false,
        brightness: 0,
        power_limit_ma: 200,
        ..solid
    };
    let id_on = PatternEngine::render_frame(&off_bulb, 0, true, 255);
    let id_off = PatternEngine::render_frame(&off_bulb, 140, true, 255);
    let id_on2 = PatternEngine::render_frame(&off_bulb, 280, true, 255);
    let id_sleep = PatternEngine::render_frame(&off_bulb, 0, true, 0);
    assert!(id_on.iter().all(|&p| p == id_on[0] && p.w > 0 && p.b > 0));
    assert!(estimate_led_current_ma(&id_on) <= 200);
    assert_eq!(id_off, [Rgbw::BLACK; LED_COUNT]);
    assert_eq!(id_on2, id_on);
    assert_eq!(id_sleep, [Rgbw::BLACK; LED_COUNT]);
}

// ---------------------------------------------------------------------------
// Built-in patterns: smoothness, no blackouts, palette & parameter effects
// ---------------------------------------------------------------------------

#[test]
fn continuous_builtin_patterns_stay_lit_and_smooth_per_pixel() {
    let continuous = [
        BuiltinPattern::Fire,
        BuiltinPattern::Candle,
        BuiltinPattern::Breathe,
        BuiltinPattern::Twinkle,
        BuiltinPattern::Rainbow,
        BuiltinPattern::Aurora,
        BuiltinPattern::Snowfall,
    ];

    for pattern in continuous {
        let params = pattern.default_params();
        let mut prev = render_builtin_frame(pattern, params, 0);
        for t in (16..=12_000).step_by(16) {
            let cur = render_builtin_frame(pattern, params, t);
            // No unintended blackouts on any LED during continuous patterns.
            for (led, &px) in cur.iter().enumerate() {
                assert!(
                    channel_sum(px) > 0,
                    "{pattern:?} blacked out LED {led} at {t}ms"
                );
            }
            // Smooth per-pixel evolution between 60fps frames.
            let jump = max_frame_diff(&prev, &cur);
            assert!(
                jump < 40,
                "{pattern:?} had abrupt pixel jump ({jump}) at {t}ms"
            );
            prev = cur;
        }
    }
}

#[test]
fn animated_builtin_patterns_respond_to_speed_parameter() {
    for pattern in BuiltinPattern::ALL {
        if pattern == BuiltinPattern::Solid {
            continue;
        }
        let base = pattern.default_params();
        let measure_motion = |speed: u8| -> u32 {
            let params = PatternParams { speed, ..base };
            let mut prev = render_builtin_frame(pattern, params, 0);
            let mut total = 0u32;
            for t in (25..=6_000).step_by(25) {
                let cur = render_builtin_frame(pattern, params, t);
                total += frame_delta_sum(&prev, &cur);
                prev = cur;
            }
            total
        };
        let slow = measure_motion(16);
        let fast = measure_motion(220);
        assert!(
            fast > slow * 2,
            "{pattern:?} did not speed up enough: slow={slow}, fast={fast}"
        );
    }
}

#[test]
fn builtin_patterns_respect_custom_primary_and_secondary_colors() {
    let blue_primary = Rgbw::rgb(0, 20, 255);
    let cyan_secondary = Rgbw::rgb(0, 220, 255);

    for pattern in BuiltinPattern::ALL {
        if pattern == BuiltinPattern::Rainbow {
            continue;
        }
        let params = PatternParams {
            primary: blue_primary,
            secondary: cyan_secondary,
            ..pattern.default_params()
        };
        let mut red_total = 0u32;
        let mut blue_total = 0u32;
        for t in (0..6_000).step_by(100) {
            let frame = render_builtin_frame(pattern, params, t);
            for p in frame {
                red_total += u32::from(p.r);
                blue_total += u32::from(p.b);
            }
        }
        assert_eq!(red_total, 0, "{pattern:?} leaked red when using blue/cyan");
        assert!(
            blue_total > 10_000,
            "{pattern:?} failed to render blue/cyan"
        );
    }
}

#[test]
fn fire_and_candle_intensity_and_spatial_structure() {
    // Fire: higher intensity widens heat variation; bottom rows (y=2) glow hotter than top (y=0).
    let fire_base = BuiltinPattern::Fire.default_params();
    let fire_range = |intensity: u8| {
        let params = PatternParams {
            intensity,
            ..fire_base
        };
        let mut lo = u32::MAX;
        let mut hi = 0u32;
        for t in (0..8_000).step_by(40) {
            let s = frame_sum(&render_builtin_frame(BuiltinPattern::Fire, params, t));
            lo = lo.min(s);
            hi = hi.max(s);
        }
        hi - lo
    };
    assert!(fire_range(255) > fire_range(0) * 2);

    let mut top_g = 0u32;
    let mut bot_g = 0u32;
    let mut col_diff_seen = false;
    for t in (0..6_000).step_by(50) {
        let frame = render_builtin_frame(BuiltinPattern::Fire, fire_base, t);
        for idx in 0..LED_COUNT {
            let (x, y) = index_to_xy(idx).unwrap();
            if y == 0 {
                top_g += u32::from(frame[idx].g);
            } else if y == 2 {
                bot_g += u32::from(frame[idx].g);
            }
            if x == 0 && frame[idx] != frame[xy_to_index(2, y).unwrap()] {
                col_diff_seen = true;
            }
        }
    }
    assert!(
        bot_g * 4 > top_g * 5,
        "fire embers (bottom) should average noticeably hotter than tips (top): bot={bot_g}, top={top_g}"
    );
    assert!(col_diff_seen, "fire columns should flicker independently");

    // Candle: intensity deepens flicker, peaks stay bright, and wick (center > top-mid > sides/corners) glows hotter.
    let candle_base = BuiltinPattern::Candle.default_params();
    let candle_range = |intensity: u8| {
        let params = PatternParams {
            intensity,
            ..candle_base
        };
        let mut lo = u32::MAX;
        let mut hi = 0u32;
        for t in (0..8_000).step_by(40) {
            let s = frame_sum(&render_builtin_frame(BuiltinPattern::Candle, params, t));
            lo = lo.min(s);
            hi = hi.max(s);
        }
        hi - lo
    };
    assert!(candle_range(255) > candle_range(0) * 2);

    let mut center_w = 0u32;
    let mut top_mid_w = 0u32;
    let mut top_corner_w = 0u32;
    let mut bot_mid_w = 0u32;
    let mut side_w = 0u32;
    let mut corner_w = 0u32;
    let mut max_red = 0u8;
    let top_mid_idx = xy_to_index(1, 0).unwrap();
    let top_corner_idx = xy_to_index(0, 0).unwrap();
    let bot_mid_idx = xy_to_index(1, 2).unwrap();
    let side_idx = xy_to_index(0, 1).unwrap();
    let corner_idx = xy_to_index(0, 2).unwrap();
    for t in (0..6_000).step_by(50) {
        let frame = render_builtin_frame(BuiltinPattern::Candle, candle_base, t);
        max_red = max_red.max(frame[CENTER_LED_INDEX].r);
        center_w += u32::from(frame[CENTER_LED_INDEX].w);
        top_mid_w += u32::from(frame[top_mid_idx].w);
        top_corner_w += u32::from(frame[top_corner_idx].w);
        bot_mid_w += u32::from(frame[bot_mid_idx].w);
        side_w += u32::from(frame[side_idx].w);
        corner_w += u32::from(frame[corner_idx].w);
    }
    assert!(
        max_red >= 220,
        "candle should reach bright peaks, not stay dimly inverted (max_red={max_red})"
    );
    assert!(
        center_w > top_mid_w
            && top_mid_w > top_corner_w
            && top_mid_w > bot_mid_w
            && top_mid_w > side_w
            && top_mid_w > corner_w,
        "candle wick (center={center_w}) and top tip ({top_mid_w}) should outglow top_corner ({top_corner_w}), bot_mid ({bot_mid_w}), side ({side_w}), and corner ({corner_w})"
    );
}

#[test]
fn breathe_twinkle_rainbow_aurora_and_snowfall_parameters_work() {
    // Breathe: intensity=0 stays flat at primary; high intensity pulses deeply with radial phase.
    let breathe_base = BuiltinPattern::Breathe.default_params();
    let flat_params = PatternParams {
        intensity: 0,
        ..breathe_base
    };
    let flat_a = render_builtin_frame(BuiltinPattern::Breathe, flat_params, 0);
    let flat_b = render_builtin_frame(BuiltinPattern::Breathe, flat_params, 2_000);
    assert_eq!(flat_a, [breathe_base.primary; LED_COUNT]);
    assert_eq!(flat_a, flat_b);

    let mut max_radial_diff = 0u8;
    let mut three_ring_phase_seen = false;
    let mut b_lo = u32::MAX;
    let mut b_hi = 0u32;
    let edge_indices = [(1, 0), (0, 1), (2, 1), (1, 2)].map(|(x, y)| xy_to_index(x, y).unwrap());
    let corner_indices = [(0, 0), (2, 0), (0, 2), (2, 2)].map(|(x, y)| xy_to_index(x, y).unwrap());
    for t in (0..6_000).step_by(40) {
        let f = render_builtin_frame(BuiltinPattern::Breathe, breathe_base, t);
        b_lo = b_lo.min(frame_sum(&f));
        b_hi = b_hi.max(frame_sum(&f));
        let center = f[CENTER_LED_INDEX];
        let edge = f[edge_indices[0]];
        let corner = f[corner_indices[0]];
        assert!(edge_indices.iter().all(|&i| f[i] == edge));
        assert!(corner_indices.iter().all(|&i| f[i] == corner));
        max_radial_diff = max_radial_diff.max(max_channel_diff(center, corner));
        if center != edge && edge != corner {
            three_ring_phase_seen = true;
        }
    }
    assert!(b_hi > b_lo * 3, "breathe should pulse visibly");
    assert!(
        three_ring_phase_seen && max_radial_diff >= 20,
        "breathe should have clear radial phase offset (max_radial_diff={max_radial_diff})"
    );

    // Twinkle: higher intensity monotonically fires more stars up to 255; stars are asynchronous.
    let twinkle_base = BuiltinPattern::Twinkle.default_params();
    let count_star_samples = |intensity: u8| -> usize {
        let params = PatternParams {
            intensity,
            ..twinkle_base
        };
        let mut hits = 0usize;
        for t in (0..10_000).step_by(50) {
            let f = render_builtin_frame(BuiltinPattern::Twinkle, params, t);
            hits += f.iter().filter(|p| p.w > 40).count();
        }
        hits
    };
    let stars_low = count_star_samples(0);
    let stars_mid = count_star_samples(128);
    let stars_max = count_star_samples(255);
    assert!(
        stars_max > stars_mid && stars_mid > stars_low,
        "twinkle star density should rise with intensity: low={stars_low}, mid={stars_mid}, max={stars_max}"
    );
    let async_seen = (0..6_000).step_by(50).any(|t| {
        let f = render_builtin_frame(BuiltinPattern::Twinkle, twinkle_base, t);
        f.iter().any(|&p| p != f[0])
    });
    assert!(
        async_seen,
        "twinkle stars should be asynchronous across LEDs"
    );

    // Rainbow: visits red, green, blue; intensity=0 is uniform; high/max intensity spreads diagonally;
    // stays smooth across long-uptime u16 wrap boundaries.
    let rb_base = BuiltinPattern::Rainbow.default_params();
    let rb_uniform = render_builtin_frame(
        BuiltinPattern::Rainbow,
        PatternParams {
            intensity: 0,
            ..rb_base
        },
        1_000,
    );
    assert!(rb_uniform.iter().all(|&p| p == rb_uniform[0]));
    for intensity in [200u8, 255] {
        let rb_spread = render_builtin_frame(
            BuiltinPattern::Rainbow,
            PatternParams {
                intensity,
                ..rb_base
            },
            1_000,
        );
        // Diagonal 2D gradient: both top row and left column vary, while anti-diagonals match.
        let tl = rb_spread[xy_to_index(0, 0).unwrap()];
        let tm = rb_spread[xy_to_index(1, 0).unwrap()];
        let tr = rb_spread[xy_to_index(2, 0).unwrap()];
        let ml = rb_spread[xy_to_index(0, 1).unwrap()];
        let bl = rb_spread[xy_to_index(0, 2).unwrap()];
        let br = rb_spread[xy_to_index(2, 2).unwrap()];
        assert_ne!(tl, tm);
        assert_ne!(tm, tr);
        assert_ne!(tl, ml);
        assert_ne!(ml, bl);
        assert_ne!(tl, br);
        assert_eq!(tm, ml);
    }
    // Check long-uptime smoothness around t_scaled = 65176 * 16 (~17.4 minutes at 1x speed).
    let rb_1x = PatternParams {
        speed: 116,
        ..rb_base
    };
    let mut prev_rb = render_builtin_frame(BuiltinPattern::Rainbow, rb_1x, 1_042_720);
    for t in (1_042_736..=1_043_200).step_by(16) {
        let cur = render_builtin_frame(BuiltinPattern::Rainbow, rb_1x, t);
        assert!(
            max_frame_diff(&prev_rb, &cur) <= 20,
            "rainbow jumped across long-uptime seam at {t}ms"
        );
        prev_rb = cur;
    }
    let mut saw_red = false;
    let mut saw_green = false;
    let mut saw_blue = false;
    for t in (0..12_000).step_by(80) {
        let p = render_builtin_frame(BuiltinPattern::Rainbow, rb_base, t)[CENTER_LED_INDEX];
        if p.r > 200 && p.g < 20 && p.b < 20 {
            saw_red = true;
        }
        if p.g > 200 && p.r < 20 && p.b < 20 {
            saw_green = true;
        }
        if p.b > 200 && p.r < 20 && p.g < 20 {
            saw_blue = true;
        }
    }
    assert!(
        saw_red && saw_green && saw_blue,
        "rainbow should visit all primaries"
    );

    // Aurora: drifts through blue midpoint, varies across both axes, and intensity deepens shimmer.
    let aurora_base = BuiltinPattern::Aurora.default_params();
    let mut saw_blue_bridge = false;
    let mut aurora_x_diff = false;
    let mut aurora_y_diff = false;
    for t in (0..14_000).step_by(50) {
        let frame = render_builtin_frame(BuiltinPattern::Aurora, aurora_base, t);
        let p = frame[CENTER_LED_INDEX];
        if p.b > 120 && p.b > p.r && p.b > p.g {
            saw_blue_bridge = true;
        }
        if frame[xy_to_index(0, 1).unwrap()] != frame[xy_to_index(2, 1).unwrap()] {
            aurora_x_diff = true;
        }
        if frame[xy_to_index(1, 0).unwrap()] != frame[xy_to_index(1, 2).unwrap()] {
            aurora_y_diff = true;
        }
    }
    assert!(
        saw_blue_bridge,
        "aurora should pass through blue between primary and secondary"
    );
    assert!(
        aurora_x_diff && aurora_y_diff,
        "aurora should vary across both rows and columns"
    );
    let aurora_shimmer_contrast = |intensity: u8| -> u32 {
        let params = PatternParams {
            intensity,
            ..aurora_base
        };
        let mut lo = u32::MAX;
        let mut hi = 0u32;
        for t in (0..12_000).step_by(50) {
            let s = frame_sum(&render_builtin_frame(BuiltinPattern::Aurora, params, t));
            lo = lo.min(s);
            hi = hi.max(s);
        }
        hi - lo
    };
    assert!(aurora_shimmer_contrast(255) > aurora_shimmer_contrast(0));

    // Christmas starts by holding primary color at t=0.
    let xmas_base = BuiltinPattern::Christmas.default_params();
    assert_eq!(
        render_builtin_frame(BuiltinPattern::Christmas, xmas_base, 0),
        [xmas_base.primary; LED_COUNT]
    );

    // Snowfall: intensity=0 stays pure sky (w=0); high intensity falls top-to-bottom with column spread.
    let snow_base = BuiltinPattern::Snowfall.default_params();
    let clear_sky = PatternParams {
        intensity: 0,
        ..snow_base
    };
    for t in (0..4_000).step_by(200) {
        let f = render_builtin_frame(BuiltinPattern::Snowfall, clear_sky, t);
        assert!(f.iter().all(|&p| p == f[0] && p.w == 0 && p.b > 0));
    }
    let top_mid = xy_to_index(1, 0).unwrap();
    let bot_mid = xy_to_index(1, 2).unwrap();
    let top_peak_t = (0..4_000u64)
        .step_by(20)
        .max_by_key(|&t| render_builtin_frame(BuiltinPattern::Snowfall, snow_base, t)[top_mid].w)
        .unwrap();
    let bot_at_top_peak =
        render_builtin_frame(BuiltinPattern::Snowfall, snow_base, top_peak_t)[bot_mid].w;
    let bot_later =
        render_builtin_frame(BuiltinPattern::Snowfall, snow_base, top_peak_t + 600)[bot_mid].w;
    assert!(
        bot_later > bot_at_top_peak,
        "snowfall should travel downward from top row to bottom row"
    );
    let snow_col_diff = (0..4_000u64).step_by(40).any(|t| {
        let f = render_builtin_frame(BuiltinPattern::Snowfall, snow_base, t);
        f[xy_to_index(0, 1).unwrap()] != f[xy_to_index(2, 1).unwrap()]
    });
    assert!(snow_col_diff, "snowfall should vary subtly across columns");
}

// ---------------------------------------------------------------------------
// Custom sequences & Paint3x3 motions
// ---------------------------------------------------------------------------

#[test]
fn custom_sequence_loop_seams_timing_transitions_and_no_blackouts() {
    let c0 = Rgbw::rgb(255, 0, 0);
    let c1 = Rgbw::rgb(0, 220, 40);
    let c2 = Rgbw::new(0, 80, 255, 60);
    // 5 ds + 5 ds + 10 ds = 2000 ms total at 1x speed (116).
    let stops = [(c0, 5u16), (c1, 5), (c2, 10)];
    let period_ms = 2_000u64;

    for transition in [
        TransitionMode::Snap,
        TransitionMode::Fade,
        TransitionMode::Ripple,
        TransitionMode::Sparkle,
    ] {
        let state = full_state(LightMode::Custom {
            custom: make_sequence(&stops, transition, 116),
        });

        // Exact periodicity across the loop seam.
        for t in (0..period_ms).step_by(73) {
            let a = PatternEngine::render_frame(&state, t, false, 255);
            let b = PatternEngine::render_frame(&state, t + period_ms, false, 255);
            assert_eq!(a, b, "{transition:?} failed periodicity at {t}ms");
        }

        // No blackouts on a sequence of lit stops.
        for t in (0..=period_ms).step_by(16) {
            let f = PatternEngine::render_frame(&state, t, false, 255);
            assert!(
                f.iter().all(|&p| channel_sum(p) > 0),
                "{transition:?} blacked out at {t}ms"
            );
        }

        // Smooth transitions across the loop wrap seam for all non-snap modes.
        if transition != TransitionMode::Snap {
            let mut prev = PatternEngine::render_frame(&state, period_ms - 64, false, 255);
            for t in (period_ms - 48..=period_ms + 64).step_by(16) {
                let cur = PatternEngine::render_frame(&state, t, false, 255);
                let jump = max_frame_diff(&prev, &cur);
                assert!(
                    jump <= 18,
                    "{transition:?} jumped ({jump}) across loop seam at {t}ms"
                );
                prev = cur;
            }
        }
    }

    // Snap: uniform, exact stop colors only, switches cleanly at boundaries and wrap seam.
    let snap_state = full_state(LightMode::Custom {
        custom: make_sequence(&stops, TransitionMode::Snap, 116),
    });
    assert_eq!(
        PatternEngine::render_frame(&snap_state, 0, false, 255),
        [c0; LED_COUNT]
    );
    assert_eq!(
        PatternEngine::render_frame(&snap_state, 499, false, 255),
        [c0; LED_COUNT]
    );
    assert_eq!(
        PatternEngine::render_frame(&snap_state, 500, false, 255),
        [c1; LED_COUNT]
    );
    assert_eq!(
        PatternEngine::render_frame(&snap_state, 1_000, false, 255),
        [c2; LED_COUNT]
    );
    assert_eq!(
        PatternEngine::render_frame(&snap_state, 1_999, false, 255),
        [c2; LED_COUNT]
    );
    assert_eq!(
        PatternEngine::render_frame(&snap_state, 2_000, false, 255),
        [c0; LED_COUNT]
    );

    // Fade: uniform across all 9 LEDs and produces intermediate blended colors.
    let fade_state = full_state(LightMode::Custom {
        custom: make_sequence(&stops, TransitionMode::Fade, 116),
    });
    let mid_fade = PatternEngine::render_frame(&fade_state, 250, false, 255);
    assert!(mid_fade.iter().all(|&p| p == mid_fade[0]));
    assert!(mid_fade[0].r > 80 && mid_fade[0].g > 80);

    // Ripple: radially symmetric by Manhattan distance from center LED5, with phase offset.
    let ripple_state = full_state(LightMode::Custom {
        custom: make_sequence(&stops, TransitionMode::Ripple, 116),
    });
    let rf = PatternEngine::render_frame(&ripple_state, 250, false, 255);
    let edges = [(1, 0), (0, 1), (2, 1), (1, 2)].map(|(x, y)| rf[xy_to_index(x, y).unwrap()]);
    let corners = [(0, 0), (2, 0), (0, 2), (2, 2)].map(|(x, y)| rf[xy_to_index(x, y).unwrap()]);
    assert!(
        edges.iter().all(|&p| p == edges[0]),
        "ripple edges should match"
    );
    assert!(
        corners.iter().all(|&p| p == corners[0]),
        "ripple corners should match"
    );
    assert_ne!(rf[CENTER_LED_INDEX], edges[0]);
    assert_ne!(edges[0], corners[0]);
    assert!(
        max_channel_diff(rf[CENTER_LED_INDEX], corners[0]) >= 40,
        "ripple should create a clearly visible radial phase lag"
    );

    // Sparkle: spatially varied across LEDs.
    let sparkle_state = full_state(LightMode::Custom {
        custom: make_sequence(&stops, TransitionMode::Sparkle, 116),
    });
    let sf = PatternEngine::render_frame(&sparkle_state, 250, false, 255);
    let unique_count = sf
        .iter()
        .enumerate()
        .filter(|&(i, p)| !sf[..i].contains(p))
        .count();
    assert!(unique_count >= 4, "sparkle should phase LEDs independently");

    // Rest (black stop): Snap holds dark rest; Fade dims smoothly to black and back up.
    let rest_snap = full_state(LightMode::Custom {
        custom: make_sequence(&[(c0, 5), (Rgbw::BLACK, 5)], TransitionMode::Snap, 116),
    });
    assert_eq!(
        PatternEngine::render_frame(&rest_snap, 200, false, 255),
        [c0; LED_COUNT]
    );
    assert_eq!(
        PatternEngine::render_frame(&rest_snap, 700, false, 255),
        [Rgbw::BLACK; LED_COUNT]
    );

    let rest_fade = full_state(LightMode::Custom {
        custom: make_sequence(&[(c0, 5), (Rgbw::BLACK, 5)], TransitionMode::Fade, 116),
    });
    let fade_start = PatternEngine::render_frame(&rest_fade, 0, false, 255)[0].r;
    let fade_mid = PatternEngine::render_frame(&rest_fade, 250, false, 255)[0].r;
    let fade_trough = PatternEngine::render_frame(&rest_fade, 500, false, 255)[0].r;
    let fade_back = PatternEngine::render_frame(&rest_fade, 750, false, 255)[0].r;
    assert!(
        fade_start == 255 && fade_mid < 160 && fade_mid > 90 && fade_trough == 0 && fade_back > 90
    );

    // Speed effect: faster speed advances through stops sooner.
    let fast_snap = full_state(LightMode::Custom {
        custom: make_sequence(&[(c0, 10), (c1, 10)], TransitionMode::Snap, 240),
    });
    assert_eq!(
        PatternEngine::render_frame(&fast_snap, 600, false, 255),
        [c1; LED_COUNT]
    );

    // Edge cases: single stop, len=0, len>8, and duration_ds=0 stay safe and non-black.
    for (len, dur) in [(1u8, 10u16), (0, 10), (20, 10), (2, 0)] {
        let mut raw_stops = [CustomStop {
            color: c0,
            duration_ds: dur,
        }; MAX_CUSTOM_STOPS];
        raw_stops[1] = CustomStop {
            color: c1,
            duration_ds: dur,
        };
        let edge_state = full_state(LightMode::Custom {
            custom: CustomPattern::Sequence {
                stops: raw_stops,
                len,
                transition: TransitionMode::Fade,
                speed: 116,
            },
        });
        let f = PatternEngine::render_frame(&edge_state, 37, false, 255);
        assert!(
            frame_sum(&f) > 0,
            "edge case len={len} dur={dur} blacked out"
        );
    }
}

#[test]
fn custom_paint_motions_preserve_layout_smoothness_and_rotation_seam() {
    let mut distinct_leds = [Rgbw::BLACK; LED_COUNT];
    for (i, slot) in distinct_leds.iter_mut().enumerate() {
        *slot = PALETTE_SWATCHES[i + 3];
    }

    // Static: preserves exact per-LED layout and stays constant over time.
    let static_state = full_state(LightMode::Custom {
        custom: CustomPattern::Paint3x3 {
            leds: distinct_leds,
            motion: PaintMotion::Static,
            speed: 116,
        },
    });
    assert_eq!(
        PatternEngine::render_frame(&static_state, 0, false, 255),
        distinct_leds
    );
    assert_eq!(
        PatternEngine::render_frame(&static_state, 50_000, false, 255),
        distinct_leds
    );

    // Breathe: smooth pulse across all 9 LEDs without blacking out lit cells.
    let uniform_leds = [Rgbw::new(200, 120, 60, 80); LED_COUNT];
    let breathe_state = full_state(LightMode::Custom {
        custom: CustomPattern::Paint3x3 {
            leds: uniform_leds,
            motion: PaintMotion::Breathe,
            speed: 116,
        },
    });
    let mut prev = PatternEngine::render_frame(&breathe_state, 0, false, 255);
    let mut lo = u8::MAX;
    let mut hi = 0u8;
    for t in (16..=6_000).step_by(16) {
        let cur = PatternEngine::render_frame(&breathe_state, t, false, 255);
        assert!(cur.iter().all(|&p| p == cur[0]));
        assert!(max_frame_diff(&prev, &cur) <= 8);
        lo = lo.min(cur[0].r);
        hi = hi.max(cur[0].r);
        prev = cur;
    }
    assert!(
        (45..=80).contains(&lo) && hi >= 195,
        "paint breathe should dip visibly without blacking out (range was {lo}..={hi})"
    );

    // Shimmer: independent per-LED smooth modulation with non-blackout floor and visible contrast.
    let shimmer_state = full_state(LightMode::Custom {
        custom: CustomPattern::Paint3x3 {
            leds: uniform_leds,
            motion: PaintMotion::Shimmer,
            speed: 116,
        },
    });
    let mut prev = PatternEngine::render_frame(&shimmer_state, 0, false, 255);
    let mut spatial_diff = false;
    let mut shim_lo = u8::MAX;
    let mut shim_hi = 0u8;
    for t in (16..=4_000).step_by(16) {
        let cur = PatternEngine::render_frame(&shimmer_state, t, false, 255);
        assert!(max_frame_diff(&prev, &cur) <= 30);
        assert!(
            cur.iter().all(|p| p.r >= 100),
            "paint shimmer dipped too low"
        );
        for p in cur {
            shim_lo = shim_lo.min(p.r);
            shim_hi = shim_hi.max(p.r);
        }
        if cur.iter().any(|&p| p != cur[0]) {
            spatial_diff = true;
        }
        prev = cur;
    }
    assert!(
        spatial_diff && shim_hi - shim_lo >= 40,
        "paint shimmer should vary visibly and independently (range {shim_lo}..={shim_hi})"
    );

    // Rotate: center LED5 stays stationary while perimeter rotates clockwise cleanly across seam.
    let center_color = Rgbw::rgb(0, 255, 0);
    let marker_color = Rgbw::rgb(255, 0, 0);
    let mut rot_leds = [Rgbw::BLACK; LED_COUNT];
    rot_leds[CENTER_LED_INDEX] = center_color;
    rot_leds[PERIMETER_CW[0]] = marker_color;

    let rotate_state = full_state(LightMode::Custom {
        custom: CustomPattern::Paint3x3 {
            leds: rot_leds,
            motion: PaintMotion::Rotate,
            speed: 116,
        },
    });

    // Each 500 ms step at 1x speed advances the marker one slot clockwise around PERIMETER_CW.
    for step in 0..=8usize {
        let frame = PatternEngine::render_frame(&rotate_state, step as u64 * 500, false, 255);
        assert_eq!(frame[CENTER_LED_INDEX], center_color);
        let expected_slot = PERIMETER_CW[step % 8];
        assert_eq!(frame[expected_slot], marker_color);
        for (idx, &px) in frame.iter().enumerate() {
            if idx != CENTER_LED_INDEX && idx != expected_slot {
                assert_eq!(px, Rgbw::BLACK);
            }
        }
    }

    // Smooth across the 8-step full-revolution seam (4000 ms) and exact periodicity.
    let mut prev = PatternEngine::render_frame(&rotate_state, 3_936, false, 255);
    for t in (3_952..=4_064).step_by(16) {
        let cur = PatternEngine::render_frame(&rotate_state, t, false, 255);
        assert_eq!(cur[CENTER_LED_INDEX], center_color);
        assert!(
            max_frame_diff(&prev, &cur) <= 12,
            "paint rotate jumped across wrap seam at {t}ms"
        );
        // Marker brightness is conserved (shared across at most two adjacent perimeter LEDs).
        let red_sum: u32 = PERIMETER_CW.iter().map(|&idx| u32::from(cur[idx].r)).sum();
        assert!(
            (250..=260).contains(&red_sum),
            "red energy lost at {t}ms: {red_sum}"
        );
        prev = cur;
    }
    assert_eq!(
        PatternEngine::render_frame(&rotate_state, 123, false, 255),
        PatternEngine::render_frame(&rotate_state, 4_123, false, 255)
    );

    // Higher speed rotates faster.
    let fast_rotate = full_state(LightMode::Custom {
        custom: CustomPattern::Paint3x3 {
            leds: rot_leds,
            motion: PaintMotion::Rotate,
            speed: 240,
        },
    });
    let f_slow = PatternEngine::render_frame(&rotate_state, 250, false, 255);
    let f_fast = PatternEngine::render_frame(&fast_rotate, 250, false, 255);
    // At t=250ms, slow is halfway from slot 0 to slot 1; fast has already moved past slot 0.
    assert!(f_fast[PERIMETER_CW[0]].r < f_slow[PERIMETER_CW[0]].r);
}
