//! Color math, LED electrical limits and the pattern renderer.

use bulb_core::*;
use bulb_testkit::strategies::*;
use proptest::prelude::*;

fn channels(c: Rgbw) -> [u8; 4] {
    [c.r, c.g, c.b, c.w]
}

proptest! {
    #![proptest_config(bulb_testkit::config())]

    /// Any state, clock value and fade renders without overflow and within the wiring limit.
    #[test]
    fn every_frame_respects_the_power_limit(
        mut state in state(), limit in 50..=720u16, time_ms in any::<u64>(),
        identify in any::<bool>(), fade in any::<u8>(),
    ) {
        state.power_limit_ma = limit;
        let frame = PatternEngine::render_frame(&state, time_ms, identify, fade);
        let ma = estimate_led_current_ma(&frame);
        prop_assert!(ma <= limit, "{ma} mA over a {limit} mA limit");
    }

    #[test]
    fn off_dark_or_fully_faded_is_black(
        mut state in state(), time_ms in any::<u64>(), fade in any::<u8>(), why in 0..3,
    ) {
        match why {
            0 => state.power = false,
            1 => state.brightness = 0,
            _ => {}
        }
        let fade = if why == 2 { 0 } else { fade };
        let frame = PatternEngine::render_frame(&state, time_ms, false, fade);
        prop_assert_eq!(frame, [Rgbw::BLACK; LED_COUNT]);
    }

    #[test]
    fn power_limit_only_dims(frame in frame(), limit in 0..=720u16) {
        let mut limited = frame;
        apply_power_limit(&mut limited, limit);
        for (before, after) in frame.iter().zip(&limited) {
            for (b, a) in channels(*before).into_iter().zip(channels(*after)) {
                prop_assert!(a <= b);
            }
        }
        if limit == 0 || estimate_led_current_ma(&frame) <= limit {
            prop_assert_eq!(limited, frame);
        } else {
            prop_assert!(estimate_led_current_ma(&limited) <= limit);
        }
    }

    #[test]
    fn lerp_stays_between_its_endpoints(a in rgbw(), b in rgbw(), t in any::<u8>()) {
        prop_assert_eq!(a.lerp(b, 0), a);
        prop_assert_eq!(a.lerp(b, 255), b);
        for ((x, y), m) in channels(a).into_iter().zip(channels(b)).zip(channels(a.lerp(b, t))) {
            prop_assert!((x.min(y)..=x.max(y)).contains(&m));
        }
    }

    #[test]
    fn scale_is_monotonic(c in rgbw(), f in any::<u8>(), g in any::<u8>()) {
        prop_assert_eq!(c.scale(255), c);
        prop_assert_eq!(c.scale(0), Rgbw::BLACK);
        let (low, high) = (c.scale(f.min(g)), c.scale(f.max(g)));
        for (l, h) in channels(low).into_iter().zip(channels(high)) {
            prop_assert!(l <= h);
        }
    }

    #[test]
    fn hex_colors_roundtrip(c in rgbw(), text in ".{0,12}") {
        let hex = format!("#{:02x}{:02X}{:02x}{:02X}", c.r, c.g, c.b, c.w);
        prop_assert_eq!(Rgbw::from_hex(&hex), Some(c));
        prop_assert_eq!(Rgbw::from_hex(&hex[1..7]), Some(Rgbw { w: 0, ..c }));
        let _ = Rgbw::from_hex(&text);
    }

    /// The web and iOS color pickers rebuild their sliders from the color on the bulb.
    #[test]
    fn hue_and_saturation_survive_conversion(h in 0..360u16, s in 64..=255u8) {
        let back = Rgbw::from_hsv(h, s, 255).to_hsv();
        let turn = (i32::from(back.h) - i32::from(h)).rem_euclid(360);
        prop_assert!(turn.min(360 - turn) <= 2, "hue {h} came back as {}", back.h);
        prop_assert!(back.s.abs_diff(s) <= 2, "saturation {s} came back as {}", back.s);
        prop_assert_eq!(back.v, 255);
    }

    #[test]
    fn battery_curve_never_reverses(a in any::<u16>(), b in any::<u16>(), draw in 1..=2000u16, cap in any::<u16>()) {
        let (low, high) = (battery_mv_to_percent(a.min(b)), battery_mv_to_percent(a.max(b)));
        prop_assert!(low <= high && high <= 100);
        prop_assert!(estimate_runtime_mins(low, cap, draw) <= estimate_runtime_mins(high, cap, draw));
    }
}
