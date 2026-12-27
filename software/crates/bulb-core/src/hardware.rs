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

/// Default LED current cap in mA. All LEDs at full white and color stay below it, and it is well
/// below the 500 mA that the 26–28 AWG wire to the LED board is meant for.
pub const DEFAULT_POWER_LIMIT_MA: u16 = MAX_POWER_LIMIT_MA;
/// Maximum configurable LED current cap in mA: 9 × (3 × 8 mA + 16.5 mA) plus idle current.
pub const MAX_POWER_LIMIT_MA: u16 = 370;
/// Minimum configurable LED current cap in mA.
pub const MIN_POWER_LIMIT_MA: u16 = 50;

/// Current of a red, green or blue channel at full level (0.1 mA), from the `SKC6812RGBW-WS`
/// datasheet. The power that a Rev A board draws agrees with these numbers to about 5%.
const LED_COLOR_TENTH_MA: u32 = 80;
/// The same for a white channel.
const LED_WHITE_TENTH_MA: u32 = 165;
/// Current of one LED that shows black (0.1 mA).
const LED_IDLE_TENTH_MA: u32 = 3;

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

/// Efficiency of the TPS61023 that makes 5 V for the LEDs from the battery (%), from a recorded 9 h
/// discharge of a Rev A board.
pub const BOOST_EFFICIENCY_PCT: u8 = 93;

/// Draw of the controller while awake with Bluetooth on (mA), measured on a Rev A board.
pub const CONTROLLER_ACTIVE_MA: u16 = 70;
/// Light-sleep quiescent current in uA (ESP32-C3 light sleep with GPIO9 wake + LDO, BOOST_EN low).
pub const CONTROLLER_LIGHT_SLEEP_UA: u16 = 250;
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

/// Channel sums `(red + green + blue, white)` of all LEDs in a frame.
fn channel_sums(frame: &[Rgbw; LED_COUNT]) -> (u32, u32) {
    frame.iter().fold((0, 0), |(rgb, w), led| {
        let color = u32::from(led.r) + u32::from(led.g) + u32::from(led.b);
        (rgb + color, w + u32::from(led.w))
    })
}

/// Estimate the current (mA) that the LEDs draw from the 5 V rail to show a frame.
pub fn estimate_led_current_ma(frame: &[Rgbw; LED_COUNT]) -> u16 {
    let (rgb, w) = channel_sums(frame);
    rail_current_ma(rgb, w)
}

const fn rail_current_ma(rgb: u32, w: u32) -> u16 {
    if rgb + w == 0 {
        return 0;
    }
    let tenths = (rgb * LED_COLOR_TENTH_MA + w * LED_WHITE_TENTH_MA) / 255;
    ((tenths + LED_IDLE_TENTH_MA * LED_COUNT as u32 + 5) / 10) as u16
}

/// Estimate total battery-side current draw in mA (with the 5 V boost converter at 3.7 V).
pub fn estimate_total_current_ma(frame: &[Rgbw; LED_COUNT], power_on: bool) -> u16 {
    if !power_on {
        return CONTROLLER_ACTIVE_MA;
    }
    battery_current_ma(estimate_led_current_ma(frame))
}

/// Battery-side current draw in mA while the LEDs draw `led_ma` from their rail.
pub fn battery_current_ma(led_ma: u16) -> u16 {
    // Power stays the same apart from the losses, and a pack is at about 3.7 V.
    let batt_led_ma = led_ma as u32 * LED_RAIL_MV as u32 / (37 * BOOST_EFFICIENCY_PCT as u32);
    (CONTROLLER_ACTIVE_MA as u32 + batt_led_ma).min(u16::MAX as u32) as u16
}

/// Dim all LEDs by the same factor if the frame would draw more than `limit_ma` from the 5 V rail.
/// Zero means no limit.
pub fn apply_power_limit(frame: &mut [Rgbw; LED_COUNT], limit_ma: u16) {
    // At the default limit even a fully lit frame fits. Skip a pass over every animation frame.
    const FULL: u32 = 255 * LED_COUNT as u32;
    if limit_ma == 0 || limit_ma >= rail_current_ma(3 * FULL, FULL) {
        return;
    }
    let (rgb, w) = channel_sums(frame);
    if rail_current_ma(rgb, w) <= limit_ma {
        return;
    }
    // Dimming does not change the idle current.
    let lit = (rgb * LED_COLOR_TENTH_MA + w * LED_WHITE_TENTH_MA) / 255;
    let allowed = (u32::from(limit_ma) * 10).saturating_sub(LED_IDLE_TENTH_MA * LED_COUNT as u32);
    let scale = (allowed << 16) / lit.max(1);
    for led in frame {
        for channel in [&mut led.r, &mut led.g, &mut led.b, &mut led.w] {
            *channel = ((u32::from(*channel) * scale) >> 16).min(255) as u8;
        }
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
