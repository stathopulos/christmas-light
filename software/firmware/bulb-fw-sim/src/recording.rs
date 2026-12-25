//! Battery recordings from real boards, to test the fuel gauge on more than simulated packs.

use bulb_core::{Rgbw, LED_COUNT};

/// 9.7 hours on 24 December 2026: a Rev A board with one Samsung 50E (5000 mAh).
///
/// It starts on a computer with the battery full, runs on battery from [`UNPLUGGED_S`] to
/// [`PLUGGED_S`], and ends 55 s after it was plugged in again. The LEDs repeat an hour of full
/// brightness, single colors and pauses. At [`CONTACT_S`] a battery contact suddenly got worse: the
/// resistance rose from 0.17 to 0.29 ohm within a second.
pub const BATTERY_RUN: &[u8] = include_bytes!("../data/battery-run-2026-12-24.bin");
pub const UNPLUGGED_S: usize = 1_962;
pub const CONTACT_S: usize = UNPLUGGED_S + 28_303;
pub const PLUGGED_S: usize = 34_919;

/// One second of a recording.
#[derive(Debug, Clone, Copy)]
pub struct Sample {
    pub adc_mv: u16,
    pub usb_host: bool,
    /// A frame that draws as much as the real one. Only the sums of the channels were recorded.
    pub frame: [Rgbw; LED_COUNT],
}

/// Each sample has 4 bytes: the ADC in mV (little endian) with USB in the top bit, the sum of all
/// red, green and blue levels divided by 27, and the sum of the white levels divided by 9.
pub fn samples(recording: &[u8]) -> impl Iterator<Item = Sample> + '_ {
    recording.as_chunks().0.iter().map(|&[low, high, rgb, w]| {
        let adc = u16::from_le_bytes([low, high]);
        Sample {
            adc_mv: adc & 0x7FFF,
            usb_host: adc & 0x8000 != 0,
            frame: [Rgbw::new(rgb, rgb, rgb, w); LED_COUNT],
        }
    })
}
