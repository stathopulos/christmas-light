//! Operations on a `VirtualBulb`, and the contract that holds after any sequence of them.
//!
//! The simulator is the reference for the firmware, both apps and the CLI, so other crates run
//! the same operations through their own layer and compare the result with a plain `VirtualBulb`.

use bulb_core::hardware::{MAX_POWER_LIMIT_MA, MIN_POWER_LIMIT_MA};
use bulb_core::{
    decode_frame, decode_state, decode_telemetry, estimate_led_current_ma, Command, Rgbw,
    VirtualBulb, LED_COUNT, MAX_PACKET_LEN,
};
use proptest::collection::vec;
use proptest::option;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

use crate::strategies::{command, minute_of_day};

#[derive(Debug, Clone, Copy)]
pub enum Op {
    Command(Command),
    Tick(u64),
    Button,
    Battery(u16),
    Charging(bool),
}

/// From one animation frame up to more than a day.
pub fn tick_ms() -> impl Strategy<Value = u64> {
    prop_oneof![
        4 => 1..=100u64,
        4 => 1..=120_000u64,
        2 => 1..=172_800_000u64,
    ]
}

pub fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        8 => command().prop_map(Op::Command),
        5 => tick_ms().prop_map(Op::Tick),
        1 => Just(Op::Button),
        1 => prop_oneof![3 => 3300..=4250u16, 1 => any::<u16>()].prop_map(Op::Battery),
        1 => any::<bool>().prop_map(Op::Charging),
    ]
}

pub fn ops() -> impl Strategy<Value = Vec<Op>> {
    vec(op(), 0..32)
}

pub fn apply(bulb: &mut VirtualBulb, op: Op) {
    match op {
        Op::Command(cmd) => bulb.apply_command(cmd),
        Op::Tick(ms) => bulb.tick(ms),
        Op::Button => bulb.press_button(),
        Op::Battery(mv) => bulb.set_battery_mv(mv),
        Op::Charging(on) => bulb.set_charging(on),
    }
}

/// A bulb with an arbitrary history. Clients sync the clock when they connect, so half have one.
pub fn bulb() -> impl Strategy<Value = VirtualBulb> {
    (option::of(minute_of_day()), ops()).prop_map(|(clock, ops)| {
        let mut bulb = VirtualBulb::default();
        if let Some(local_minute_of_day) = clock {
            bulb.apply_command(Command::SyncClock {
                local_minute_of_day,
                unix_secs: 0,
            });
        }
        for op in ops {
            apply(&mut bulb, op);
        }
        bulb
    })
}

/// Everything clients may assume about a bulb, whatever was sent to it.
pub fn check_invariants(bulb: &VirtualBulb) -> Result<(), TestCaseError> {
    let state = &bulb.state;
    let telemetry = bulb.telemetry();
    let frame = bulb.render_frame();

    // Settings stay within the limits in docs/protocol.md.
    prop_assert!((MIN_POWER_LIMIT_MA..=MAX_POWER_LIMIT_MA).contains(&state.power_limit_ma));
    prop_assert!((500..=30_000).contains(&state.battery_capacity_mah));
    prop_assert!(state.sleep.timer_mins <= 1440);
    prop_assert!(state.sleep.fade_out_secs <= 600);
    prop_assert!(state.sleep.schedule.on_minute < 1440);
    prop_assert!(state.sleep.schedule.off_minute < 1440);
    prop_assert!(bulb.local_minute_of_day < 1440);
    prop_assert!(!state.name.is_empty());

    // The LED wiring limit holds for every frame, including identify pulses.
    prop_assert!(estimate_led_current_ma(&frame) <= state.power_limit_ma);

    if bulb.is_sleeping {
        prop_assert!(!state.power);
        prop_assert_eq!(frame, [Rgbw::BLACK; LED_COUNT]);
        prop_assert_eq!(bulb.current_fade_scale(), 0);
        prop_assert_eq!(telemetry.estimated_ma, 0);
        prop_assert_eq!(telemetry.sleep_remaining_secs, 0);
    } else if state.power && state.sleep.timer_mins > 0 {
        // Otherwise a forgotten bulb stays lit until the battery is flat.
        prop_assert!(
            bulb.sleep_remaining_ms > 0 || bulb.fade_remaining_ms > 0,
            "awake with a sleep timer that isn't running"
        );
    }
    prop_assert!(bulb.fade_remaining_ms <= bulb.fade_total_ms);

    // Clients see exactly this state through the three GATT characteristics.
    let mut buf = [0u8; MAX_PACKET_LEN];
    let n = bulb.read_state_gatt(&mut buf).unwrap();
    prop_assert_eq!(&decode_state(&buf[..n]).unwrap(), state);
    let n = bulb.read_telemetry_gatt(&mut buf).unwrap();
    prop_assert_eq!(decode_telemetry(&buf[..n]).unwrap(), telemetry);
    let n = bulb.read_frame_gatt(&mut buf).unwrap();
    prop_assert_eq!(decode_frame(&buf[..n]).unwrap(), frame);
    Ok(())
}
