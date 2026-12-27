use super::*;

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
    assert!(
        PatternEngine::render_frame(&breathe_state, 800, false, 255)[0].r > prev[0].r,
        "paint should start by brightening"
    );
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

#[test]
fn repeating_the_same_stops_preserves_ripple_speed() {
    let pair = [(Rgbw::rgb(255, 0, 0), 10), (Rgbw::rgb(0, 0, 255), 10)];
    let ripple = |stops| {
        full_state(LightMode::Custom {
            custom: make_sequence(stops, TransitionMode::Ripple, 116),
        })
    };
    let short = ripple(&pair);
    let repeated = ripple(&pair.repeat(3));
    for t in (0..2_000).step_by(50) {
        assert_eq!(
            PatternEngine::render_frame(&short, t, false, 255),
            PatternEngine::render_frame(&repeated, t, false, 255),
            "ring timing changed at {t}ms"
        );
    }
}

#[test]
fn shimmer_moves_each_pixel_independently_without_short_echoes() {
    let state = full_state(LightMode::Custom {
        custom: CustomPattern::Paint3x3 {
            leds: [Rgbw::rgb(255, 0, 0); LED_COUNT],
            motion: PaintMotion::Shimmer,
            speed: 116,
        },
    });
    let frames: Vec<_> = (0..60_000)
        .step_by(60)
        .map(|t| PatternEngine::render_frame(&state, t, false, 255).map(|p| p.r))
        .collect();
    let difference = |a: usize, b: usize, lag: usize| {
        let total: usize = frames
            .iter()
            .zip(&frames[lag..])
            .map(|(x, y)| usize::from(x[a].abs_diff(y[b])))
            .sum();
        total / (frames.len() - lag)
    };
    for a in 0..LED_COUNT {
        let mean = frames.iter().map(|f| usize::from(f[a])).sum::<usize>() / frames.len();
        assert!((180..=210).contains(&mean), "LED {a} biased toward {mean}");
        let motion = difference(a, a, 1);
        assert!(
            (12..=25).contains(&motion),
            "LED {a} changed by {motion} per 60ms"
        );
        for b in 0..a {
            for lag in 0..=4 {
                let contrast = difference(a, b, lag);
                assert!(
                    contrast >= 24,
                    "LEDs {a} and {b} follow each other at {}ms (difference {contrast})",
                    lag * 60
                );
            }
        }
    }
}

#[test]
fn sparkle_staggers_the_current_transition_without_skipping_a_color() {
    let red = Rgbw::rgb(255, 0, 0);
    let green = Rgbw::rgb(0, 255, 0);
    let blue = Rgbw::rgb(0, 0, 255);
    let state = full_state(LightMode::Custom {
        custom: make_sequence(
            &[(red, 10), (green, 10), (blue, 10)],
            TransitionMode::Sparkle,
            116,
        ),
    });
    // At each beat, pixels can lead toward the next color but no further.
    for (t, absent) in [(0, 2), (1000, 0), (2000, 1)] {
        let frame = PatternEngine::render_frame(&state, t, false, 255);
        assert!(
            frame.iter().all(|&p| channels(p)[absent] == 0),
            "skipped a stop at {t}ms"
        );
    }
}
