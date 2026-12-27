use super::*;
use bulb_core::text_cmd::parse_single_color;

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

#[test]
fn warm_picker_readback_does_not_drift() {
    // At full value the calibrated arc has enough distinct colors for every degree.
    for h in 0..=120 {
        assert_eq!(Rgbw::from_bulb_hsv(h, 255, 255).bulb_hsv().h, h);
    }
    // Dimming compresses adjacent red-orange hues onto the same RGB value.
    // Reopening and accepting the picker should preserve that value.
    for h in 0..=30 {
        let dim = Rgbw::from_bulb_hsv(h, 255, 204); // 80% value
        let back = dim.bulb_hsv();
        assert_eq!(Rgbw::from_bulb_hsv(back.h, back.s, back.v), dim);
    }
}
