use super::*;
use bulb_core::pattern::{scaled_time, sin8, tri8};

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
                // Use the brightest channel as a reference, independent of the
                // board's idle draw. Dimming should still use the available budget.
                let peak = |p| channels(p).into_iter().max().unwrap();
                let ratio = f64::from(peak(limited[0])) / f64::from(peak(swatch));
                assert!(
                    limit - estimate_led_current_ma(&limited) <= 3,
                    "{name} dimmed too far at {limit} mA"
                );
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
