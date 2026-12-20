//! SKC6812RGBW-WS bit-level SPI-DMA waveform encoder and timing validator.
//!
//! ## Why SPI2 + GDMA on ESP32-C3?
//! On the single-core RISC-V ESP32-C3 with active BLE 5.0 radio interrupts, RMT half-buffer
//! refills for 288-bit frames can suffer occasional ISR jitter. Using SPI2 MOSI routed to
//! `IO7` via the GPIO matrix at exactly **3.2 MHz** (`80 MHz APB / 25`, zero frequency error)
//! encodes all 9 LEDs + reset latch into a single **272-byte** GDMA transfer that runs
//! completely in hardware with zero CPU intervention and zero BLE glitching.
//!
//! ## Bit Timing at 3.2 MHz (312.5 ns / SPI bit)
//! Each SK6812 bit is encoded as 4 SPI bits (`1.25 µs` bit period = `800 kHz`):
//! - Logical `0` -> `0b1000`: `T0H = 312.5 ns` (spec `300 ± 150 ns`), `T0L = 937.5 ns` (spec `900 ± 150 ns`)
//! - Logical `1` -> `0b1100`: `T1H = 625.0 ns` (spec `600 ± 150 ns`), `T1L = 625.0 ns` (spec `600 ± 150 ns`)
//! - Reset latch -> `124` zero bytes (`310 µs` LOW, well above the `>= 80 µs` SK6812 minimum)

use bulb_core::{Rgbw, LED_COUNT};

/// Exact SPI clock frequency in Hz (`80 MHz / 25 = 3.2 MHz`).
pub const SK6812_SPI_HZ: u32 = 3_200_000;

/// Duration of one SPI bit at `3.2 MHz` in tenths of a nanosecond (`312.5 ns = 3125`).
pub const SPI_BIT_TENTH_NS: u32 = 3_125;

/// Leading zero bytes to guarantee a clean LOW idle preamble before the first rising edge (`10 µs`).
pub const LEAD_ZERO_BYTES: usize = 4;

/// Payload SPI bytes: `9 LEDs * 4 channels (GRBW) * 8 bits / 2 bits-per-SPI-byte = 144 bytes`.
pub const DATA_SPI_BYTES: usize = LED_COUNT * 4 * 4;

/// Trailing zero bytes for SK6812 reset latch (`124 * 8 * 312.5 ns = 310 µs >= 80 µs`).
pub const RESET_ZERO_BYTES: usize = 124;

/// Total SPI-DMA buffer size in bytes (`4 + 144 + 124 = 272 bytes`).
pub const SK6812_SPI_BUF_LEN: usize = LEAD_ZERO_BYTES + DATA_SPI_BYTES + RESET_ZERO_BYTES;

/// SKC6812RGBW-WS datasheet electrical timing bounds (in nanoseconds).
pub mod timing_spec_ns {
    pub const T0H_MIN: u32 = 150;
    pub const T0H_MAX: u32 = 450;
    pub const T0L_MIN: u32 = 750;
    pub const T0L_MAX: u32 = 1050;
    pub const T1H_MIN: u32 = 450;
    pub const T1H_MAX: u32 = 750;
    pub const T1L_MIN: u32 = 450;
    pub const T1L_MAX: u32 = 750;
    pub const RESET_MIN_US: u32 = 80;
}

/// 2-bit-to-SPI-byte LUT (MSB first: bit1 -> upper nibble, bit0 -> lower nibble).
const TWO_BITS_TO_SPI: [u8; 4] = [
    0b1000_1000, // 00
    0b1000_1100, // 01
    0b1100_1000, // 10
    0b1100_1100, // 11
];

/// Encode a single color byte (MSB first) into 4 SPI bytes.
#[inline]
pub const fn encode_byte_to_spi(byte: u8) -> [u8; 4] {
    [
        TWO_BITS_TO_SPI[((byte >> 6) & 0x03) as usize],
        TWO_BITS_TO_SPI[((byte >> 4) & 0x03) as usize],
        TWO_BITS_TO_SPI[((byte >> 2) & 0x03) as usize],
        TWO_BITS_TO_SPI[(byte & 0x03) as usize],
    ]
}

/// Encode a full 9-LED frame (`0..9` = LED9..LED1) in GRBW wire order into a 272-byte SPI DMA buffer.
pub fn encode_frame_spi(frame: &[Rgbw; LED_COUNT], out: &mut [u8; SK6812_SPI_BUF_LEN]) {
    let mut pos = 0usize;
    while pos < LEAD_ZERO_BYTES {
        out[pos] = 0x00;
        pos += 1;
    }

    let mut led = 0usize;
    while led < LED_COUNT {
        let grbw = frame[led].to_grbw_wire();
        let mut ch = 0usize;
        while ch < 4 {
            let encoded = encode_byte_to_spi(grbw[ch]);
            out[pos] = encoded[0];
            out[pos + 1] = encoded[1];
            out[pos + 2] = encoded[2];
            out[pos + 3] = encoded[3];
            pos += 4;
            ch += 1;
        }
        led += 1;
    }

    while pos < SK6812_SPI_BUF_LEN {
        out[pos] = 0x00;
        pos += 1;
    }
}

/// Encode an all-black frame (used before disabling TPS61023 boost).
pub fn encode_black_spi(out: &mut [u8; SK6812_SPI_BUF_LEN]) {
    encode_frame_spi(&[Rgbw::BLACK; LED_COUNT], out);
}

/// Result of decoding an electrical SPI waveform back into SK6812RGBW frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodedWaveform {
    pub leds: [Rgbw; LED_COUNT],
    pub min_t0h_ns: u32,
    pub max_t0h_ns: u32,
    pub min_t0l_ns: u32,
    pub max_t0l_ns: u32,
    pub min_t1h_ns: u32,
    pub max_t1h_ns: u32,
    pub min_t1l_ns: u32,
    pub max_t1l_ns: u32,
    pub reset_low_us: u32,
    pub bit_count: usize,
}

/// Electrical waveform violation detected by the SK6812 physical decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaveformError {
    EmptyStream,
    PulseOutOfSpec {
        bit_index: usize,
        high_ns: u32,
        low_ns: u32,
    },
    WrongBitCount {
        got: usize,
        expected: usize,
    },
    ResetTooShort {
        got_us: u32,
        min_us: u32,
    },
    LineNotIdleLowAtEnd,
}

/// Decode a raw SPI MOSI bitstream (MSB-first per byte) clocked at `spi_hz` by measuring
/// actual high/low pulse widths and verifying every bit against `SKC6812RGBW-WS` tolerances.
///
/// This runs in both `bulb-fw-core` self-tests and `bulb-fw-sim`'s physical LED bus monitor.
pub fn decode_and_verify_spi_waveform(
    spi_bytes: &[u8],
    spi_hz: u32,
) -> Result<DecodedWaveform, WaveformError> {
    if spi_bytes.is_empty() || spi_hz == 0 {
        return Err(WaveformError::EmptyStream);
    }

    let total_bits = spi_bytes.len() * 8;
    let bit_at = |idx: usize| -> bool {
        let byte = spi_bytes[idx / 8];
        let shift = 7 - (idx % 8);
        ((byte >> shift) & 1) != 0
    };

    // Skip leading LOW idle preamble.
    let mut i = 0usize;
    while i < total_bits && !bit_at(i) {
        i += 1;
    }
    if i == total_bits {
        return Err(WaveformError::EmptyStream);
    }

    let expected_bits = LED_COUNT * 32;
    let mut grbw_bytes = [0u8; LED_COUNT * 4];
    let mut decoded_bits = 0usize;

    let mut min_t0h = u32::MAX;
    let mut max_t0h = 0u32;
    let mut min_t0l = u32::MAX;
    let mut max_t0l = 0u32;
    let mut min_t1h = u32::MAX;
    let mut max_t1h = 0u32;
    let mut min_t1l = u32::MAX;
    let mut max_t1l = 0u32;
    let mut reset_low_bits = 0usize;

    while i < total_bits {
        // Count HIGH run
        let h_start = i;
        while i < total_bits && bit_at(i) {
            i += 1;
        }
        let h_bits = i - h_start;
        if h_bits == 0 {
            break;
        }

        // Count following LOW run
        let l_start = i;
        while i < total_bits && !bit_at(i) {
            i += 1;
        }
        let l_bits = i - l_start;
        let is_last_pulse = i == total_bits;

        let high_ns = ((h_bits as u64 * 1_000_000_000) / spi_hz as u64) as u32;
        let low_ns = ((l_bits as u64 * 1_000_000_000) / spi_hz as u64) as u32;

        // Classify bit by HIGH pulse width + check LOW pulse (final bit's LOW merges into reset gap)
        let bit_val = if (timing_spec_ns::T0H_MIN..=timing_spec_ns::T0H_MAX).contains(&high_ns) {
            if is_last_pulse {
                if low_ns < timing_spec_ns::T0L_MIN {
                    return Err(WaveformError::PulseOutOfSpec {
                        bit_index: decoded_bits,
                        high_ns,
                        low_ns,
                    });
                }
                reset_low_bits = l_bits;
            } else if !(timing_spec_ns::T0L_MIN..=timing_spec_ns::T0L_MAX).contains(&low_ns) {
                return Err(WaveformError::PulseOutOfSpec {
                    bit_index: decoded_bits,
                    high_ns,
                    low_ns,
                });
            } else {
                min_t0l = min_t0l.min(low_ns);
                max_t0l = max_t0l.max(low_ns);
            }
            min_t0h = min_t0h.min(high_ns);
            max_t0h = max_t0h.max(high_ns);
            0u8
        } else if (timing_spec_ns::T1H_MIN..=timing_spec_ns::T1H_MAX).contains(&high_ns) {
            if is_last_pulse {
                if low_ns < timing_spec_ns::T1L_MIN {
                    return Err(WaveformError::PulseOutOfSpec {
                        bit_index: decoded_bits,
                        high_ns,
                        low_ns,
                    });
                }
                reset_low_bits = l_bits;
            } else if !(timing_spec_ns::T1L_MIN..=timing_spec_ns::T1L_MAX).contains(&low_ns) {
                return Err(WaveformError::PulseOutOfSpec {
                    bit_index: decoded_bits,
                    high_ns,
                    low_ns,
                });
            } else {
                min_t1l = min_t1l.min(low_ns);
                max_t1l = max_t1l.max(low_ns);
            }
            min_t1h = min_t1h.min(high_ns);
            max_t1h = max_t1h.max(high_ns);
            1u8
        } else {
            return Err(WaveformError::PulseOutOfSpec {
                bit_index: decoded_bits,
                high_ns,
                low_ns,
            });
        };

        if decoded_bits < expected_bits {
            let byte_idx = decoded_bits / 8;
            let bit_shift = 7 - (decoded_bits % 8);
            grbw_bytes[byte_idx] |= bit_val << bit_shift;
        }
        decoded_bits += 1;

        if is_last_pulse && l_bits == 0 {
            return Err(WaveformError::LineNotIdleLowAtEnd);
        }
    }

    if decoded_bits != expected_bits {
        return Err(WaveformError::WrongBitCount {
            got: decoded_bits,
            expected: expected_bits,
        });
    }

    let reset_low_us = ((reset_low_bits as u64 * 1_000_000) / spi_hz as u64) as u32;
    if reset_low_us < timing_spec_ns::RESET_MIN_US {
        return Err(WaveformError::ResetTooShort {
            got_us: reset_low_us,
            min_us: timing_spec_ns::RESET_MIN_US,
        });
    }

    let mut leds = [Rgbw::BLACK; LED_COUNT];
    let mut led = 0usize;
    while led < LED_COUNT {
        let base = led * 4;
        // Wire order is GRBW
        leds[led] = Rgbw::new(
            grbw_bytes[base + 1],
            grbw_bytes[base],
            grbw_bytes[base + 2],
            grbw_bytes[base + 3],
        );
        led += 1;
    }

    Ok(DecodedWaveform {
        leds,
        min_t0h_ns: if min_t0h == u32::MAX { 0 } else { min_t0h },
        max_t0h_ns: max_t0h,
        min_t0l_ns: if min_t0l == u32::MAX { 0 } else { min_t0l },
        max_t0l_ns: max_t0l,
        min_t1h_ns: if min_t1h == u32::MAX { 0 } else { min_t1h },
        max_t1h_ns: max_t1h,
        min_t1l_ns: if min_t1l == u32::MAX { 0 } else { min_t1l },
        max_t1l_ns: max_t1l,
        reset_low_us,
        bit_count: decoded_bits,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_all_nine_leds_and_meets_sk6812_timing_spec() {
        let frame = [
            Rgbw::new(255, 0, 0, 0),
            Rgbw::new(0, 255, 0, 0),
            Rgbw::new(0, 0, 255, 0),
            Rgbw::new(0, 0, 0, 255),
            Rgbw::new(0x55, 0xAA, 0x33, 0xCC),
            Rgbw::new(12, 34, 56, 78),
            Rgbw::new(255, 255, 255, 255),
            Rgbw::new(0, 0, 0, 0),
            Rgbw::new(1, 2, 4, 8),
        ];
        let mut spi = [0u8; SK6812_SPI_BUF_LEN];
        encode_frame_spi(&frame, &mut spi);
        let decoded = decode_and_verify_spi_waveform(&spi, SK6812_SPI_HZ).unwrap();
        assert_eq!(decoded.leds, frame);
        assert_eq!(decoded.bit_count, 288);
        assert!(decoded.reset_low_us >= 300);
        assert_eq!(decoded.min_t0h_ns, 312);
        assert_eq!(decoded.min_t1h_ns, 625);
    }

    #[test]
    fn rejects_short_reset_and_bad_clock() {
        let frame = [Rgbw::WARM_WHITE; LED_COUNT];
        let mut spi = [0u8; SK6812_SPI_BUF_LEN];
        encode_frame_spi(&frame, &mut spi);
        // Truncate trailing reset zeroes to only 4 bytes (~10 us)
        let short = &spi[..LEAD_ZERO_BYTES + DATA_SPI_BYTES + 4];
        assert!(matches!(
            decode_and_verify_spi_waveform(short, SK6812_SPI_HZ),
            Err(WaveformError::ResetTooShort { .. })
        ));
        // Wrong SPI clock (1 MHz makes pulses 3.2x too wide)
        assert!(matches!(
            decode_and_verify_spi_waveform(&spi, 1_000_000),
            Err(WaveformError::PulseOutOfSpec { .. })
        ));
    }
}
