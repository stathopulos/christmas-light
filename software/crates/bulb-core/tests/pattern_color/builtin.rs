use super::*;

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
fn fire_intensity_and_ember_gradient() {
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
}

#[test]
fn candle_flicker_and_wick_geometry() {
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
fn breathe_pulses_in_three_rings() {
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

    let center =
        |t| render_builtin_frame(BuiltinPattern::Breathe, breathe_base, t)[CENTER_LED_INDEX];
    assert!(
        channel_sum(center(800)) > channel_sum(center(0)),
        "start by inhaling"
    );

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
}

#[test]
fn twinkle_density_increases_with_intensity() {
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
}

#[test]
fn rainbow_spreads_diagonally_and_loops_smoothly() {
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
}

#[test]
fn aurora_color_and_shimmer() {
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
}

#[test]
fn christmas_starts_on_primary() {
    // Christmas starts by holding primary color at t=0.
    let xmas_base = BuiltinPattern::Christmas.default_params();
    assert_eq!(
        render_builtin_frame(BuiltinPattern::Christmas, xmas_base, 0),
        [xmas_base.primary; LED_COUNT]
    );
}

#[test]
fn snowfall_moves_down_the_grid() {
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

#[test]
fn aurora_color_and_shimmer_cross_the_grid_in_opposite_directions() {
    // Match the blue bridge on B so only shimmer dims it. With shimmer off,
    // red tracks the approach to the secondary color.
    let params = PatternParams {
        speed: 116,
        intensity: 0,
        primary: Rgbw::rgb(0, 0, 220),
        secondary: Rgbw::rgb(255, 0, 220),
    };
    let peak = |x, y, intensity| {
        let led = xy_to_index(x, y).unwrap();
        (0..3_000)
            .step_by(20)
            .max_by_key(|&t| {
                let p = render_builtin_frame(
                    BuiltinPattern::Aurora,
                    PatternParams {
                        intensity,
                        ..params
                    },
                    t,
                )[led];
                if intensity == 0 {
                    p.r
                } else {
                    255 - p.b
                }
            })
            .unwrap() as i64
    };
    // The diagonal sweep takes about two thirds of a second horizontally
    // and a third vertically. Both layers should span both axes.
    for (intensity, direction) in [(0, -1), (255, 1)] {
        let origin = peak(0, 0, intensity);
        let across = direction * (peak(2, 0, intensity) - origin);
        let down = direction * (peak(0, 2, intensity) - origin);
        assert!((500..=850).contains(&across), "horizontal delay {across}ms");
        assert!((200..=450).contains(&down), "vertical delay {down}ms");
    }
}

#[test]
fn snow_front_is_slanted_and_steeper_down_than_across() {
    let params = PatternParams {
        speed: 116,
        intensity: 255,
        ..BuiltinPattern::Snowfall.default_params()
    };
    let arrival = |x, y| {
        let led = xy_to_index(x, y).unwrap();
        (0..3_000)
            .step_by(20)
            .find(|&t| render_builtin_frame(BuiltinPattern::Snowfall, params, t)[led].w > 20)
            .unwrap()
    };
    let first = arrival(0, 0);
    assert!((200..=400).contains(&(arrival(2, 0) - first)));
    assert!((600..=850).contains(&(arrival(0, 2) - first)));
}

// Identical endpoints isolate brightness from changes in hue and wick color.
fn flame(pattern: BuiltinPattern, t: u64) -> [Rgbw; LED_COUNT] {
    let red = Rgbw::rgb(255, 0, 0);
    render_builtin_frame(
        pattern,
        PatternParams {
            speed: 116,
            intensity: 255,
            primary: red,
            secondary: red,
        },
        t,
    )
}

#[test]
fn slow_fire_gusts_and_quick_candle_flicker_have_local_detail() {
    use BuiltinPattern::{Candle, Fire};
    // Measure slow gusts over 200 ms and fast flicker over 60 ms. The mean
    // tracks shared light and the difference cancels any common flicker.
    let motion = |pattern, interval: u64| {
        const SAMPLES: u32 = 2_000;
        let sides = |t| {
            let f = flame(pattern, t);
            let left = i32::from(f[xy_to_index(0, 1).unwrap()].r);
            let right = i32::from(f[xy_to_index(2, 1).unwrap()].r);
            (left + right, left - right)
        };
        let mut prev = sides(0);
        let mut shared = 0;
        let mut local = 0;
        for sample in 1..=SAMPLES {
            let cur = sides(u64::from(sample) * interval);
            shared += cur.0.abs_diff(prev.0);
            local += cur.1.abs_diff(prev.1);
            prev = cur;
        }
        (
            f64::from(shared) / f64::from(2 * SAMPLES),
            f64::from(local) / f64::from(SAMPLES),
        )
    };
    let (gust, _) = motion(Fire, 200);
    let (_, sparks) = motion(Fire, 60);
    let (flicker, sway) = motion(Candle, 60);
    assert!((14.0..21.0).contains(&gust), "gust {gust}");
    assert!((5.0..9.0).contains(&sparks), "sparks {sparks}");
    assert!((9.0..15.0).contains(&flicker), "flicker {flicker}");
    assert!((3.0..7.0).contains(&sway), "sway {sway}");
}

#[test]
fn candle_has_about_three_brightness_peaks_per_second() {
    // Count turns in the mixed light, skipping plateaus so one peak counts once.
    let mut last = 0;
    let mut rising = false;
    let mut peaks = 0;
    for t in (0..240_000).step_by(32) {
        let light = frame_sum(&flame(BuiltinPattern::Candle, t));
        if light != last {
            peaks += usize::from(rising && light < last);
            rising = light > last;
            last = light;
        }
    }
    assert!(
        (720..=960).contains(&peaks),
        "{peaks} peaks in four minutes"
    );
}

#[test]
fn fire_gust_rises_from_embers_to_tips() {
    // After removing the persistent brightness gradient the same gust
    // should be much easier to recognize a little later than simultaneously.
    let movement = |t, y| {
        let led = xy_to_index(1, y).unwrap();
        let red = |t| i32::from(flame(BuiltinPattern::Fire, t)[led].r);
        red(t + 100) - red(t)
    };
    let mut simultaneous = 0;
    let mut delayed = 0;
    for t in (0..30_000).step_by(100) {
        let bottom = movement(t, 2);
        simultaneous += bottom.abs_diff(movement(t, 0));
        delayed += bottom.abs_diff(movement(t + 125, 0));
    }
    assert!(delayed * 3 < simultaneous);
}

#[test]
fn every_star_fires_occasionally_then_often_without_flashing_in_unison() {
    let flashes = |intensity| {
        let params = PatternParams {
            speed: 116,
            intensity,
            primary: Rgbw::BLACK,
            secondary: Rgbw::rgb(255, 0, 0),
        };
        let mut count = [0; LED_COUNT];
        let mut lit = [false; LED_COUNT];
        for t in (0..600_000).step_by(100) {
            let now = render_builtin_frame(BuiltinPattern::Twinkle, params, t).map(|p| p.r > 80);
            assert!(
                now.iter().filter(|&&on| on).count() < LED_COUNT - 1,
                "most stars flashed together at {t}ms"
            );
            for i in 0..LED_COUNT {
                count[i] += usize::from(now[i] && !lit[i]);
            }
            lit = now;
        }
        count
    };
    let sparse = flashes(0);
    let dense = flashes(255);
    assert!(
        *dense.iter().max().unwrap() > 2 * dense.iter().min().unwrap(),
        "stars should have a mix of fast and slow rhythms: {dense:?}"
    );
    for (i, (low, high)) in sparse.into_iter().zip(dense).enumerate() {
        // A bright star every one to four seconds at maximum, with most
        // opportunities skipped at minimum. No permanently dark pixels.
        assert!(
            (150..=600).contains(&high),
            "LED {i}: {high} bright flashes"
        );
        assert!(
            low * 12 > high && low * 3 < high,
            "LED {i}: {low} sparse vs {high} dense flashes"
        );
    }
}

#[test]
fn candle_neighbors_do_not_trade_brightness_back_and_forth() {
    // Subtract adjacent LEDs to remove shared light. If the brighter side
    // keeps swapping, successive differences cancel much more than they add.
    let contrasts = |t| -> [i32; LED_COUNT - 1] {
        let frame = flame(BuiltinPattern::Candle, t);
        std::array::from_fn(|i| i32::from(frame[i].r) - i32::from(frame[i + 1].r))
    };
    let mut prev = contrasts(0);
    let mut same = [0; LED_COUNT - 1];
    let mut opposite = [0; LED_COUNT - 1];
    for t in (160..=120_000).step_by(160) {
        let cur = contrasts(t);
        for i in 0..cur.len() {
            same[i] += (cur[i] + prev[i]).abs();
            opposite[i] += (cur[i] - prev[i]).abs();
        }
        prev = cur;
    }
    for i in 0..prev.len() {
        assert!(
            same[i] * 5 > opposite[i] * 4,
            "alternating flicker at LED {i}"
        );
    }
}
