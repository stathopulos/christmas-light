//! Compares the hardware facts in `bulb_core::hardware` with the boards in `pcb/`.
//!
//! The firmware takes its pins from the same constants (`bulb-fw-esp32c3/src/pads.rs`), so a pin
//! that differs there does not compile. Numbers that come from a datasheet are in this file.

use std::fmt::Debug;
use std::path::Path;

use bulb_core::hardware::{
    adc_mv_to_battery_mv, pins, CENTER_LED_INDEX, CHARGE_CURRENT_MA, CHARGE_TERMINATION_MA,
    CHARGE_VOLTAGE_MV, GRID_HEIGHT, GRID_WIDTH, LED_COORDS, LED_COUNT, LED_DESIGNATORS,
    LED_RAIL_MV, PERIMETER_CW,
};
use bulb_fw_pcb::{Part, Pcb};

fn read(board: &str) -> Pcb {
    let pcb = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../pcb");
    Pcb::read(&pcb.join(board))
}

fn controller() -> Pcb {
    read("controller/controller.kicad_pcb")
}

/// A chip whose datasheet these tests rely on. Another model may need other formulas.
fn chip<'a>(pcb: &'a Pcb, designator: &str, model: &str) -> &'a Part {
    let part = pcb.part(designator);
    assert!(
        part.part_number.starts_with(model),
        "{designator} is a {:?} and no longer a {model}, so check this test against its datasheet",
        part.part_number
    );
    part
}

#[track_caller]
fn compare<T: PartialEq + Debug>(what: &str, firmware: T, board: T) {
    assert!(
        firmware == board,
        "{what}: {firmware:?} in the firmware, {board:?} on the board"
    );
}

#[test]
fn pins_match_the_controller() {
    let pcb = controller();
    let module = chip(&pcb, "U3", "ESP32-C3-MINI-1");
    let pins_on = |net: &str| -> Vec<&str> {
        let pads = module
            .pads
            .iter()
            .filter(|pad| pad.net.as_deref() == Some(net));
        pads.map(|pad| pad.pin.as_str()).collect()
    };
    let sense = pcb.part("R16").across("+BATT");
    let boost_enable = chip(&pcb, "U5", "TPS61023").net("EN");
    let led_data = chip(&pcb, "U2", "SN74LV1T34").net("A");
    let button = pcb.part("SW1").across("GND");
    let usb = pcb.part("USB1");
    compare("USB D- (Dn1 vs Dn2)", usb.net("Dn1"), usb.net("Dn2"));
    compare("USB D+ (Dp1 vs Dp2)", usb.net("Dp1"), usb.net("Dp2"));

    let io = |pin: u8| format!("IO{pin}");
    compare(
        "battery sense, boost enable, LED data, SW1, USB D-, USB D+",
        [
            pins::VBATT_ADC,
            pins::BOOST_EN,
            pins::LED_DATA,
            pins::BUTTON_SW1,
            pins::USB_DM,
            pins::USB_DP,
        ]
        .map(io),
        [
            sense,
            boost_enable,
            led_data,
            button,
            usb.net("Dn1"),
            usb.net("Dp1"),
        ]
        .map(|net| pins_on(net).join("+")),
    );
}

#[test]
fn led_order_matches_the_led_board() {
    let pcb = read("leds/leds.kicad_pcb");

    // Follow the data from the input pad, DIN to DOUT.
    let mut chain: Vec<&Part> = Vec::new();
    let mut net = pcb.part("J2").pads[0]
        .net
        .as_deref()
        .expect("J2 pad has no net");
    loop {
        let inputs = pcb.pads_on(net).filter(|(_, pad)| pad.pin == "DIN");
        let leds: Vec<_> = inputs.map(|(led, _)| led).collect();
        match leds[..] {
            [] => break,
            [led] => {
                assert!(chain.len() < LED_COUNT, "the LED chain is too long");
                chip(&pcb, &led.designator, "SKC6812RGBW");
                chain.push(led);
                match led.net_opt("DOUT") {
                    Some(next) => net = next,
                    None => break,
                }
            }
            _ => panic!("{net} feeds {} LEDs at once", leds.len()),
        }
    }
    let order: Vec<_> = chain.iter().map(|led| led.designator.as_str()).collect();
    compare("LED order", LED_DESIGNATORS.to_vec(), order);

    // Number the columns and rows by position. LEDs less than 1 mm apart share one.
    let lines = |axis: fn(&Part) -> f64| {
        let mut lines: Vec<f64> = chain.iter().map(|led| axis(led)).collect();
        lines.sort_by(f64::total_cmp);
        lines.dedup_by(|next, line| *next - *line < 1.0);
        lines
    };
    let (columns, rows) = (lines(|led| led.at.0), lines(|led| led.at.1));
    compare("columns", GRID_WIDTH, columns.len());
    compare("rows", GRID_HEIGHT, rows.len());
    let number = |lines: &[f64], mm: f64| lines.iter().filter(|&line| mm - line >= 1.0).count();
    let grid: Vec<_> = chain
        .iter()
        .map(|led| {
            let name = &led.designator;
            assert!(
                led.layer == "F.Cu",
                "{name} is on the back, which mirrors x"
            );
            (
                number(&columns, led.at.0) as u8,
                number(&rows, led.at.1) as u8,
            )
        })
        .collect();
    compare("LED (x, y)", LED_COORDS.to_vec(), grid.clone());

    // Tables that repeat the same geometry.
    assert_eq!(grid[CENTER_LED_INDEX], (1, 1));
    let xs = [0, 1, 2, 2, 2, 1, 0, 0];
    let ys = [0, 0, 0, 1, 2, 2, 2, 1];
    assert_eq!(PERIMETER_CW.map(|index| grid[index].0), xs);
    assert_eq!(PERIMETER_CW.map(|index| grid[index].1), ys);
}

#[test]
fn battery_voltage_matches_the_divider() {
    let pcb = controller();
    let sense = pcb.part("R16").across("+BATT");
    let top = pcb.ohms_between("+BATT", sense);
    let bottom = pcb.ohms_between(sense, "GND");
    let battery_mv = 2000.0 * (top + bottom) / bottom;
    compare(
        "battery mV at 2000 mV on the pin",
        adc_mv_to_battery_mv(2000),
        battery_mv.round() as u16,
    );
}

#[test]
fn charge_limits_match_the_charger() {
    let pcb = controller();
    let charger = chip(&pcb, "U1", "BQ25302");

    // 40000 A x ohm / R_ICHG; charging stops at 10% of that, clamped at 63 mA above R_ICHG_HIGH.
    let charge_ma = 40_000_000.0 / pcb.ohms_between(charger.net("ICHG"), "GND");
    let termination_ma = (charge_ma / 10.0).max(63.0);
    compare("charge mA", CHARGE_CURRENT_MA, charge_ma.round() as u16);
    compare(
        "charge termination mA",
        CHARGE_TERMINATION_MA,
        termination_ma.round() as u16,
    );

    let charge_mv = match charger.net_opt("VSET") {
        None => 4100,
        Some("GND") => 4200,
        Some(vset) if pcb.pads_on(vset).count() == 1 => 4100,
        Some(vset) => panic!("VSET is on {vset}, so look up its charge voltage in the datasheet"),
    };
    compare("charge mV", CHARGE_VOLTAGE_MV, charge_mv);
}

#[test]
fn led_rail_matches_the_boost_feedback() {
    let pcb = controller();
    let boost = chip(&pcb, "U5", "TPS61023");
    let feedback = boost.net("FB");
    let top = pcb.ohms_between(boost.net("VOUT"), feedback);
    let bottom = pcb.ohms_between(feedback, "GND");
    let rail_mv = 595.0 * (1.0 + top / bottom);
    compare("LED rail mV", LED_RAIL_MV, rail_mv.round() as u16);
}
