//! Hardware geometry, electrical limits, and pinout constants derived from
//! `pcb/controller/controller.kicad_pcb` (Rev A) and `pcb/leds/leds.kicad_pcb`.
//!
//! `firmware/bulb-fw-pcb` tests the pins, LED order, divider, charger and LED rail against them.

use crate::color::Rgbw;

/// Number of SKC6812RGBW-WS addressable LEDs on the LED board.
pub const LED_COUNT: usize = 9;
/// Logical 2D grid width (columns 0..3, left to right).
pub const GRID_WIDTH: usize = 3;
/// Logical 2D grid height (rows 0..3, top to bottom).
pub const GRID_HEIGHT: usize = 3;

/// Default LED current cap in mA (<500 mA recommended for 26–28 AWG LED board wire).
pub const DEFAULT_POWER_LIMIT_MA: u16 = 450;
/// Maximum configurable LED current cap in mA (9 × 4ch × 20 mA = 720 mA).
pub const MAX_POWER_LIMIT_MA: u16 = 720;
/// Minimum configurable LED current cap in mA.
pub const MIN_POWER_LIMIT_MA: u16 = 50;

/// Default battery pack capacity in mAh (2× 18650 cells in parallel).
pub const DEFAULT_BATTERY_CAPACITY_MAH: u16 = 5000;
/// Default soft low-battery sleep threshold in mV (well above XB7608AJ 2.4 V hard cutoff).
pub const DEFAULT_LOW_BATTERY_MV: u16 = 3200;

/// `BQ25302` regulation voltage in mV. `VSET` is left open on Rev A, which selects 4.10 V.
pub const CHARGE_VOLTAGE_MV: u16 = 4100;
/// `BQ25302` fast-charge current in mA (`40000 / R4`, `R4` = 20 kΩ).
pub const CHARGE_CURRENT_MA: u16 = 2000;
/// Charging stops once the current falls to this level (10% of the fast-charge current).
pub const CHARGE_TERMINATION_MA: u16 = 200;

/// Controller base current draw (ESP32-C3 active BLE + boost quiescent) in mA.
pub const CONTROLLER_ACTIVE_MA: u16 = 35;
/// Deep-sleep quiescent current in uA (ME6210A33M3G 1.6 uA + ESP32-C3 deep sleep ~45 uA, BOOST_EN low).
pub const CONTROLLER_SLEEP_UA: u16 = 50;

/// Battery ADC voltage divider on IO4 (R16 = 1 MΩ to +BATT, R15 = 1 MΩ to GND => 2:1 ratio).
pub const VBATT_ADC_DIVIDER_NUM: u32 = 2;
pub const VBATT_ADC_DIVIDER_DEN: u32 = 1;

/// `TPS61023` output that feeds the LEDs in mV (`595 * (1 + R8 / R9)`, `R8` = 732 kΩ, `R9` = 100 kΩ).
pub const LED_RAIL_MV: u16 = 4950;

/// ESP32-C3-MINI-1-N4 Rev A GPIO assignments from `pcb/controller/controller.kicad_pcb`.
pub mod pins {
    /// IO4 (ADC1_CH4): Battery voltage divider midpoint (`/VBATT_ADC`).
    pub const VBATT_ADC: u8 = 4;
    /// IO6: TPS61023 5 V boost converter enable (`/BOOST_EN`, 100 kΩ pull-down R14).
    pub const BOOST_EN: u8 = 6;
    /// IO7: SK6812RGBW data out (`/LED_OUT_3V3` -> SN74LV1T34 level shifter -> `/Dout`).
    pub const LED_DATA: u8 = 7;
    /// IO9: Tactile switch `SW1` (BOOT / user button).
    pub const BUTTON_SW1: u8 = 9;
    /// IO18: Native USB D-.
    pub const USB_DM: u8 = 18;
    /// IO19: Native USB D+.
    pub const USB_DP: u8 = 19;
}

/// Physical `(x, y)` grid coordinates for each LED in daisy-chain wire order (`0..9`).
///
/// Derived from `pcb/leds/leds.kicad_pcb` and `pcb/leds/production/leds-pos.csv`:
/// - `x`: 0 = left (`142.80 mm`), 1 = middle (`152.25 mm`), 2 = right (`161.70 mm`)
/// - `y`: 0 = top (`-98.70 mm`), 1 = middle (`-105.00 mm`), 2 = bottom (`-111.30 mm`)
///
/// Data enters `J2` -> `LED9` (idx 0) -> `LED8` -> `LED7` -> `LED6` -> `LED5` ->
/// `LED4` -> `LED3` -> `LED2` -> `LED1` (idx 8).
pub const LED_COORDS: [(u8, u8); LED_COUNT] = [
    (2, 2), // idx 0: LED9 (bottom-right)
    (2, 1), // idx 1: LED8 (mid-right)
    (2, 0), // idx 2: LED7 (top-right)
    (1, 0), // idx 3: LED6 (top-mid)
    (1, 1), // idx 4: LED5 (center)
    (1, 2), // idx 5: LED4 (bottom-mid)
    (0, 2), // idx 6: LED3 (bottom-left)
    (0, 1), // idx 7: LED2 (mid-left)
    (0, 0), // idx 8: LED1 (top-left)
];

/// PCB silkscreen designator for each daisy-chain index `0..9`.
pub const LED_DESIGNATORS: [&str; LED_COUNT] = [
    "LED9", "LED8", "LED7", "LED6", "LED5", "LED4", "LED3", "LED2", "LED1",
];

/// Clockwise perimeter indices around the center LED (`idx 4 = LED5`), starting at top-left (`LED1`).
pub const PERIMETER_CW: [usize; 8] = [
    8, // (0,0) LED1
    3, // (1,0) LED6
    2, // (2,0) LED7
    1, // (2,1) LED8
    0, // (2,2) LED9
    5, // (1,2) LED4
    6, // (0,2) LED3
    7, // (0,1) LED2
];

/// Index of the exact center LED (`LED5` at `(1, 1)`).
pub const CENTER_LED_INDEX: usize = 4;

/// Map `(x, y)` coordinates (`x in 0..3`, `y in 0..3`) to daisy-chain wire index (`0..9`).
#[inline]
pub const fn xy_to_index(x: u8, y: u8) -> Option<usize> {
    match (x, y) {
        (0, 0) => Some(8), // LED1
        (1, 0) => Some(3), // LED6
        (2, 0) => Some(2), // LED7
        (0, 1) => Some(7), // LED2
        (1, 1) => Some(4), // LED5
        (2, 1) => Some(1), // LED8
        (0, 2) => Some(6), // LED3
        (1, 2) => Some(5), // LED4
        (2, 2) => Some(0), // LED9
        _ => None,
    }
}

/// Map daisy-chain wire index (`0..9`) to physical `(x, y)` grid coordinates.
#[inline]
pub const fn index_to_xy(index: usize) -> Option<(u8, u8)> {
    if index < LED_COUNT {
        Some(LED_COORDS[index])
    } else {
        None
    }
}

/// Map daisy-chain wire index (`0..9`) to PCB designator (`"LED9"`..`"LED1"`).
#[inline]
pub const fn index_to_designator(index: usize) -> Option<&'static str> {
    if index < LED_COUNT {
        Some(LED_DESIGNATORS[index])
    } else {
        None
    }
}

/// Convert raw ADC millivolts on IO4 into battery voltage in millivolts.
#[inline]
pub const fn adc_mv_to_battery_mv(adc_mv: u16) -> u16 {
    ((adc_mv as u32 * VBATT_ADC_DIVIDER_NUM) / VBATT_ADC_DIVIDER_DEN) as u16
}

/// Convert a single-cell Li-ion battery voltage (mV) to an estimated state-of-charge (0..=100%).
///
/// Piecewise linear discharge curve for typical 18650/21700 Li-ion cells under light load. Only the
/// app simulators use it. The firmware has a fuel gauge, because a real voltage moves with the load.
pub const fn battery_mv_to_percent(mv: u16) -> u8 {
    const POINTS: [(u16, u8); 11] = [
        (3000, 0),
        (3300, 5),
        (3450, 12),
        (3550, 20),
        (3650, 35),
        (3720, 50),
        (3800, 62),
        (3900, 75),
        (4000, 86),
        (4100, 95),
        (4200, 100),
    ];

    if mv <= POINTS[0].0 {
        return 0;
    }
    if mv >= POINTS[10].0 {
        return 100;
    }
    let mut i = 0;
    while i < 10 {
        let (v0, p0) = POINTS[i];
        let (v1, p1) = POINTS[i + 1];
        if mv >= v0 && mv <= v1 {
            let num = (mv - v0) as u32 * (p1 - p0) as u32;
            let den = (v1 - v0) as u32;
            return p0 + ((num + den / 2) / den) as u8;
        }
        i += 1;
    }
    100
}

/// Estimate LED rail current draw in mA for a 9-LED SK6812RGBW frame.
///
/// Each channel at 255 draws ~20 mA (plus ~1 mA quiescent per LED when 5 V boost is on).
pub fn estimate_led_current_ma(frame: &[Rgbw; LED_COUNT]) -> u16 {
    let mut channel_sum: u32 = 0;
    let mut any_lit = false;
    let mut i = 0;
    while i < LED_COUNT {
        let p = frame[i];
        let s = p.r as u32 + p.g as u32 + p.b as u32 + p.w as u32;
        if s > 0 {
            any_lit = true;
        }
        channel_sum += s;
        i += 1;
    }
    if !any_lit {
        return 0;
    }
    // 20 mA per 255 channel units + 9 mA SK6812 idle when boost enabled.
    let led_ma = (channel_sum * 20 + 127) / 255 + 9;
    led_ma.min(u16::MAX as u32) as u16
}

/// Estimate total battery-side current draw in mA (accounting for ~88% boost efficiency at 3.7V -> 5V).
pub fn estimate_total_current_ma(frame: &[Rgbw; LED_COUNT], power_on: bool) -> u16 {
    if !power_on {
        return CONTROLLER_ACTIVE_MA;
    }
    battery_current_ma(estimate_led_current_ma(frame))
}

/// Battery-side current draw in mA while the LEDs draw `led_ma` from their rail.
pub fn battery_current_ma(led_ma: u16) -> u16 {
    // I_batt ≈ I_led * LED_RAIL_MV / 3700 mV / 0.88 ≈ I_led * 1.52
    const BATTERY_SIDE: u64 = 3_700 * 88 / 100;
    let batt_led_ma = (led_ma as u64 * LED_RAIL_MV as u64 + BATTERY_SIDE / 2) / BATTERY_SIDE;
    (CONTROLLER_ACTIVE_MA as u64 + batt_led_ma).min(u16::MAX as u64) as u16
}

/// Proportionally scale down all LED channels if the frame exceeds `limit_ma` on the 5 V LED rail.
pub fn apply_power_limit(frame: &mut [Rgbw; LED_COUNT], limit_ma: u16) {
    if limit_ma == 0 {
        return;
    }
    let est = estimate_led_current_ma(frame);
    if est <= limit_ma || est <= 9 {
        return;
    }
    // Account for the fixed 9 mA SK6812 quiescent overhead so the post-scale total stays <= limit_ma.
    let target_active = limit_ma.saturating_sub(9) as u32;
    let current_active = est.saturating_sub(9) as u32;
    let scale = (target_active * 256) / current_active;
    let mut i = 0;
    while i < LED_COUNT {
        frame[i].r = ((frame[i].r as u32 * scale) >> 8) as u8;
        frame[i].g = ((frame[i].g as u32 * scale) >> 8) as u8;
        frame[i].b = ((frame[i].b as u32 * scale) >> 8) as u8;
        frame[i].w = ((frame[i].w as u32 * scale) >> 8) as u8;
        i += 1;
    }
}

/// Estimate remaining battery runtime in minutes given state-of-charge %, capacity (mAh), and draw (mA).
pub const fn estimate_runtime_mins(battery_pct: u8, capacity_mah: u16, draw_ma: u16) -> u16 {
    if draw_ma == 0 || battery_pct == 0 || capacity_mah == 0 {
        return 0;
    }
    let remaining_mah = (capacity_mah as u32 * battery_pct as u32) / 100;
    let mins = (remaining_mah * 60) / (draw_ma as u32);
    if mins > u16::MAX as u32 {
        u16::MAX
    } else {
        mins as u16
    }
}
