//! RGBW color representation, HSV/Kelvin/Hex conversions, gamma correction, and festive swatches.

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

/// 4-channel RGBW pixel matching the `SKC6812RGBW-WS` LEDs on the LED board.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Rgbw {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub w: u8,
}

/// Hue-Saturation-Value color (`h` in `0..360`, `s` and `v` in `0..=255`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Hsv {
    pub h: u16,
    pub s: u8,
    pub v: u8,
}

/// Stable swatch order for the two rows of classics and one row of pastels.
pub const PALETTE_NAMES: [&str; 18] = [
    "candlelight",
    "white",
    "frost",
    "red",
    "orange",
    "gold",
    "green",
    "mint",
    "ice",
    "indigo",
    "magenta",
    "pink",
    "blush",
    "peach",
    "butter",
    "seafoam",
    "sky",
    "lavender",
];

pub const PALETTE_SWATCHES: [Rgbw; PALETTE_NAMES.len()] = [
    Rgbw::new(40, 12, 0, 255),
    Rgbw::new(0, 0, 0, 255),
    Rgbw::new(140, 170, 255, 180),
    Rgbw::rgb(255, 0, 0),
    Rgbw::rgb(255, 30, 0),
    Rgbw::rgb(255, 62, 0),
    Rgbw::rgb(12, 230, 36),
    Rgbw::new(0, 220, 180, 10),
    Rgbw::new(18, 120, 255, 20),
    Rgbw::rgb(90, 40, 255),
    Rgbw::rgb(210, 24, 240),
    Rgbw::new(255, 12, 68, 10),
    // Let the dedicated white die soften the tint instead of mixing equal RGB.
    Rgbw::new(255, 0, 46, 164),
    Rgbw::new(255, 18, 0, 164),
    Rgbw::new(255, 65, 0, 192),
    Rgbw::new(0, 84, 54, 168),
    Rgbw::new(0, 62, 153, 164),
    Rgbw::new(60, 0, 156, 162),
];

// Position along the red -> yellow -> green edges of the RGB cube, in
// channel counts. At full red, just 30 green looks orange in the diffuser.
// Leave the rest of the hue wheel, raw RGBW and pattern math untouched.
const WARM_EDGE: [u32; 5] = [0, 30, 80, 230, 510];

/// Gamma 2.2 perceptual brightness lookup table (no_std, zero float).
const GAMMA8: [u8; 256] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 3, 3, 3, 3, 3, 3, 3, 4, 4, 4, 4, 4, 5, 5, 5,
    5, 6, 6, 6, 6, 7, 7, 7, 7, 8, 8, 8, 9, 9, 9, 10, 10, 10, 11, 11, 11, 12, 12, 13, 13, 13, 14,
    14, 15, 15, 16, 16, 17, 17, 18, 18, 19, 19, 20, 20, 21, 21, 22, 22, 23, 24, 24, 25, 25, 26, 27,
    27, 28, 29, 29, 30, 31, 32, 32, 33, 34, 35, 35, 36, 37, 38, 39, 39, 40, 41, 42, 43, 44, 45, 46,
    47, 48, 49, 50, 50, 51, 52, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 66, 67, 68, 69, 70, 72,
    73, 74, 75, 77, 78, 79, 81, 82, 83, 85, 86, 87, 89, 90, 92, 93, 95, 96, 98, 99, 101, 102, 104,
    105, 107, 109, 110, 112, 114, 115, 117, 119, 120, 122, 124, 126, 127, 129, 131, 133, 135, 137,
    138, 140, 142, 144, 146, 148, 150, 152, 154, 156, 158, 160, 162, 164, 167, 169, 171, 173, 175,
    177, 180, 182, 184, 186, 189, 191, 193, 196, 198, 200, 203, 205, 208, 210, 213, 215, 218, 220,
    223, 225, 228, 231, 233, 236, 239, 241, 244, 247, 249, 252, 255,
];

/// Apply perceptual gamma correction to an 8-bit intensity value.
#[inline]
pub const fn gamma8(v: u8) -> u8 {
    GAMMA8[v as usize]
}

impl Rgbw {
    pub const BLACK: Self = Self {
        r: 0,
        g: 0,
        b: 0,
        w: 0,
    };
    pub const WARM_WHITE: Self = Self {
        r: 24,
        g: 8,
        b: 0,
        w: 255,
    };
    pub const COOL_WHITE: Self = Self {
        r: 120,
        g: 165,
        b: 255,
        w: 190,
    };

    #[inline]
    pub const fn new(r: u8, g: u8, b: u8, w: u8) -> Self {
        Self { r, g, b, w }
    }

    #[inline]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, w: 0 }
    }

    /// Convert RGB into RGBW by moving the common neutral component into the efficient W channel.
    #[inline]
    pub const fn from_rgb_auto_white(r: u8, g: u8, b: u8) -> Self {
        let min_rg = if r < g { r } else { g };
        let w = if min_rg < b { min_rg } else { b };
        Self {
            r: r - w,
            g: g - w,
            b: b - w,
            w,
        }
    }

    /// Approximate blackbody color temperature (`1800 K` candlelight to `6500 K` frosty daylight)
    /// utilizing the SK6812RGBW warm-white die.
    pub const fn from_kelvin(kelvin: u16) -> Self {
        let k = if kelvin < 1800 {
            1800
        } else if kelvin > 6500 {
            6500
        } else {
            kelvin
        };
        if k <= 3000 {
            // 1800K (amber-orange) -> 3000K (pure warm white die)
            let t = ((k - 1800) as u32 * 255 / 1200) as u8;
            let inv = 255 - t;
            Self {
                r: ((inv as u16 * 220) / 255) as u8,
                g: ((inv as u16 * 85) / 255) as u8,
                b: 0,
                w: (80 + (t as u16 * 175) / 255) as u8,
            }
        } else {
            // 3000K (pure warm white) -> 6500K (warm white + cool blue/cyan tint)
            let t = ((k - 3000) as u32 * 255 / 3500) as u8;
            Self {
                r: ((t as u16 * 100) / 255) as u8,
                g: ((t as u16 * 155) / 255) as u8,
                b: ((t as u16 * 255) / 255) as u8,
                w: (255 - (t as u16 * 75) / 255) as u8,
            }
        }
    }

    /// Construct RGBW (`w = 0`) from HSV (`h` wrapped mod 360, `s` and `v` in `0..=255`).
    pub const fn from_hsv(h: u16, s: u8, v: u8) -> Self {
        if s == 0 {
            return Self::rgb(v, v, v);
        }
        let h_mod = (h % 360) as u32;
        let region = h_mod / 60;
        let rem = ((h_mod % 60) * 255) / 60;

        let v32 = v as u32;
        let s32 = s as u32;
        let p = (v32 * (255 - s32)) / 255;
        let q = (v32 * (255 - (s32 * rem) / 255)) / 255;
        let t = (v32 * (255 - (s32 * (255 - rem)) / 255)) / 255;

        let (r, g, b) = match region {
            0 => (v32, t, p),
            1 => (q, v32, p),
            2 => (p, v32, t),
            3 => (p, q, v32),
            4 => (t, p, v32),
            _ => (v32, p, q),
        };
        Self::rgb(r as u8, g as u8, b as u8)
    }

    /// User-facing hue wheel. W is always an independent channel.
    pub fn from_bulb_hsv(h: u16, s: u8, v: u8) -> Self {
        let h = h % 360;
        if h >= 120 {
            return Self::from_hsv(h, s, v);
        }
        let i = usize::from(h / 30);
        let edge = WARM_EDGE[i] + ((WARM_EDGE[i + 1] - WARM_EDGE[i]) * u32::from(h % 30) + 15) / 30;
        let min = u32::from(v) * u32::from(255 - s) / 255;
        let channel = |n: u32| (min + ((u32::from(v) - min) * n.min(255) + 127) / 255) as u8;
        Self::rgb(channel(510 - edge), channel(edge), min as u8)
    }

    /// Inverse for editor readback. Ignore W, including for low-value colors.
    pub fn bulb_hsv(self) -> Hsv {
        let Self { r, g, b, .. } = self;
        if b > r || b > g || r.max(g) == b {
            return Self::rgb(r, g, b).to_hsv();
        }
        let v = r.max(g);
        let span = u32::from(v - b);
        let offset = |c: u8| (u32::from(c - b) * 255 + span / 2) / span;
        let edge = if r >= g { offset(g) } else { 510 - offset(r) };
        let i = WARM_EDGE[1..].partition_point(|&end| end < edge);
        let width = WARM_EDGE[i + 1] - WARM_EDGE[i];
        let h = i as u32 * 30 + ((edge - WARM_EDGE[i]) * 30 + width / 2) / width;
        Hsv {
            h: h as u16,
            s: (span * 255 / u32::from(v)) as u8,
            v,
        }
    }

    /// Convert the sRGB preview (RGB + warm-white W ~3000K tint) to HSV.
    pub const fn to_hsv(self) -> Hsv {
        let (r, g, b) = self.to_srgb_preview();
        let max_rg = if r > g { r } else { g };
        let max = if max_rg > b { max_rg } else { b };
        let min_rg = if r < g { r } else { g };
        let min = if min_rg < b { min_rg } else { b };
        let delta = max - min;
        let v = max;
        if max == 0 || delta == 0 {
            return Hsv { h: 0, s: 0, v };
        }
        let s = ((delta as u16 * 255) / max as u16) as u8;
        let d = delta as i32;
        let h_raw: i32 = if max == r {
            (60 * (g as i32 - b as i32)) / d
        } else if max == g {
            120 + (60 * (b as i32 - r as i32)) / d
        } else {
            240 + (60 * (r as i32 - g as i32)) / d
        };
        let h = if h_raw < 0 {
            (h_raw + 360) as u16
        } else {
            (h_raw % 360) as u16
        };
        Hsv { h, s, v }
    }

    /// Parse `#RRGGBB`, `RRGGBB`, `#RRGGBBWW`, or `RRGGBBWW`.
    pub fn from_hex(input: &str) -> Option<Self> {
        let s = input.strip_prefix('#').unwrap_or(input);
        let bytes = s.as_bytes();
        let parse_u8 = |hi: u8, lo: u8| -> Option<u8> {
            let h = hex_nibble(hi)?;
            let l = hex_nibble(lo)?;
            Some((h << 4) | l)
        };
        match bytes.len() {
            6 => Some(Self {
                r: parse_u8(bytes[0], bytes[1])?,
                g: parse_u8(bytes[2], bytes[3])?,
                b: parse_u8(bytes[4], bytes[5])?,
                w: 0,
            }),
            8 => Some(Self {
                r: parse_u8(bytes[0], bytes[1])?,
                g: parse_u8(bytes[2], bytes[3])?,
                b: parse_u8(bytes[4], bytes[5])?,
                w: parse_u8(bytes[6], bytes[7])?,
            }),
            _ => None,
        }
    }

    /// Display color for swatches and the live bulb. Dimming a color scales all of
    /// its channels, so the hue depends only on their ratios.
    pub fn picker_preview(self) -> (u8, u8, u8) {
        let Self { r, g, b, w } = self;
        let tint = r.max(g).max(b);
        if tint == 0 || w == 0 {
            return self.warm_preview();
        }
        let full_scale = |max: u16| {
            let scale = |c: u8| ((u16::from(c) * 255 + max / 2) / max) as u8;
            let (r, g, b) = Self::new(scale(r), scale(g), scale(b), scale(w)).warm_preview();
            [f32::from(r), f32::from(g), f32::from(b)]
        };
        // Leave room for white on top of the strongest channel, so nothing clips.
        let drive = u16::from(tint) + u16::from(w);
        let exact = full_scale(drive);
        let top = exact[0].max(exact[1]).max(exact[2]);
        let level = (top * f32::from(drive) / 255.0).min(255.0);
        // The warm pastels get their pale look from strong red clipping against
        // white. Ease that out as white catches up with red, or as green nears the
        // ratio of a warm white, so white temperatures keep their tint.
        let clipped = full_scale(u16::from(tint.max(w)));
        let red = f32::from(r).max(1.0);
        let pale = ((red - f32::from(b.max(w))) / red / 0.2).clamp(0.0, 1.0)
            * ((0.38 - f32::from(g) / red) / 0.12).clamp(0.0, 1.0);
        let mix = |i: usize| {
            let exact = exact[i] / top;
            ((exact + (clipped[i] / 255.0 - exact) * pale) * level + 0.5) as u8
        };
        (mix(0), mix(1), mix(2))
    }

    /// Approximate the warm part of the wheel for display. Reduce the hue
    /// correction smoothly as the independent white die takes over.
    fn warm_preview(self) -> (u8, u8, u8) {
        if self.r <= self.b || self.g <= self.b {
            return self.to_srgb_preview();
        }
        let Hsv { h, s, v } = self.bulb_hsv();
        let tint = Self {
            w: self.w,
            ..Self::from_hsv(h, s, v)
        };
        let white = u16::from(self.w);
        let mix = (white * 255 / (white + u16::from(v))) as u8;
        tint.lerp(self, mix).to_srgb_preview()
    }

    /// Blend RGB + warm-white W (~3000 K `(255, 226, 180)`) into an sRGB triplet for display previews.
    #[inline]
    pub const fn to_srgb_preview(self) -> (u8, u8, u8) {
        let wr = self.w as u16;
        let wg = (self.w as u16 * 226) / 255;
        let wb = (self.w as u16 * 180) / 255;
        let r = self.r as u16 + wr;
        let g = self.g as u16 + wg;
        let b = self.b as u16 + wb;
        (
            if r > 255 { 255 } else { r as u8 },
            if g > 255 { 255 } else { g as u8 },
            if b > 255 { 255 } else { b as u8 },
        )
    }

    /// Return SK6812RGBW wire order `[G, R, B, W]`.
    #[inline]
    pub const fn to_grbw_wire(self) -> [u8; 4] {
        [self.g, self.r, self.b, self.w]
    }

    /// Linear interpolation between `self` (`t = 0`) and `other` (`t = 255`).
    #[inline]
    pub const fn lerp(self, other: Self, t: u8) -> Self {
        let t16 = t as u16;
        let inv = 255 - t16;
        Self {
            r: ((self.r as u16 * inv + other.r as u16 * t16 + 127) / 255) as u8,
            g: ((self.g as u16 * inv + other.g as u16 * t16 + 127) / 255) as u8,
            b: ((self.b as u16 * inv + other.b as u16 * t16 + 127) / 255) as u8,
            w: ((self.w as u16 * inv + other.w as u16 * t16 + 127) / 255) as u8,
        }
    }

    /// Scale all 4 channels by `factor / 255`.
    #[inline]
    pub const fn scale(self, factor: u8) -> Self {
        let f = factor as u16;
        Self {
            r: ((self.r as u16 * f + 127) / 255) as u8,
            g: ((self.g as u16 * f + 127) / 255) as u8,
            b: ((self.b as u16 * f + 127) / 255) as u8,
            w: ((self.w as u16 * f + 127) / 255) as u8,
        }
    }

    /// Saturating channel-wise addition.
    #[inline]
    pub const fn saturating_add(self, other: Self) -> Self {
        Self {
            r: self.r.saturating_add(other.r),
            g: self.g.saturating_add(other.g),
            b: self.b.saturating_add(other.b),
            w: self.w.saturating_add(other.w),
        }
    }

    /// Apply gamma 2.2 correction to each channel.
    #[inline]
    pub const fn with_gamma(self) -> Self {
        Self {
            r: gamma8(self.r),
            g: gamma8(self.g),
            b: gamma8(self.b),
            w: gamma8(self.w),
        }
    }
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_calibrates_warm_hues_without_changing_literal_channels() {
        assert_eq!(Rgbw::from_bulb_hsv(30, 255, 255), PALETTE_SWATCHES[4]);
        assert_eq!(
            Rgbw::from_hex("#ff80000c"),
            Some(Rgbw::new(255, 128, 0, 12))
        );
        for h in 0..360 {
            let color = Rgbw::from_bulb_hsv(h, 255, 255);
            let readback = Rgbw { w: 180, ..color }.bulb_hsv();
            assert!(h.abs_diff(readback.h) <= 1, "{h} -> {readback:?}");
            assert_eq!((readback.s, readback.v), (255, 255));
            if h >= 120 {
                assert_eq!(color, Rgbw::from_hsv(h, 255, 255));
            }
        }
        for h in (0..360).step_by(10) {
            assert_eq!(Rgbw::from_bulb_hsv(h, 0, 123), Rgbw::rgb(123, 123, 123));
        }
        assert!(PALETTE_SWATCHES[12..]
            .iter()
            .all(|c| c.w > 0 && c.bulb_hsv().v > 0));
    }

    #[test]
    fn preview_keeps_its_hue_while_dimming() {
        let hue = |c: Rgbw| {
            let (r, g, b) = c.picker_preview();
            let peak = f32::from(r.max(g).max(b));
            [r, g, b].map(|c| f32::from(c) / peak)
        };
        let whites = [1800, 2200, 2800, 3200, 4500, 6500].map(Rgbw::from_kelvin);
        for color in PALETTE_SWATCHES.into_iter().chain(whites) {
            let (full, dim) = (hue(color), hue(color.scale(80)));
            for (a, b) in full.into_iter().zip(dim) {
                assert!((a - b).abs() < 0.06, "{color:?}: {full:?} {dim:?}");
            }
        }
        // A pastel is pale. Cool white still has a tint.
        assert!(hue(PALETTE_SWATCHES[13])[1] > 0.7);
        assert!(hue(Rgbw::from_kelvin(6500))[0] < 0.8);
    }
}
