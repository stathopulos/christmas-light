//! What a person would notice if the state machine, estimates or packet checks broke.
//!
//! Mutation testing (see docs/builds.md) found these. The breaks passed every other test.

use bulb_core::hardware::{MAX_POWER_LIMIT_MA, MIN_POWER_LIMIT_MA};
use bulb_core::text_cmd::execute_text_on_sim;
use bulb_core::*;
use bulb_testkit::sim::{bulb, check_invariants};
use bulb_testkit::strategies::*;
use proptest::prelude::*;

#[test]
fn status_explains_why_a_schedule_will_not_run_even_during_a_countdown() {
    use bulb_core::text_cmd::format_status;

    let mut state = BulbState::default();
    let mut telemetry = DeviceTelemetry::default();
    let warning = "daily schedule paused until you set the clock";
    assert!(!format_status(&state, &telemetry).contains(warning));
    state.sleep.schedule.enabled = true;
    assert!(format_status(&state, &telemetry).contains(warning));
    telemetry.sleep_remaining_secs = 42;
    let status = format_status(&state, &telemetry);
    assert!(status.contains("sleep_in=42s"));
    assert!(status.contains(warning));
    telemetry.clock_synced = true;
    assert!(!format_status(&state, &telemetry).contains(warning));
}

fn channels(c: Rgbw) -> [u8; 4] {
    [c.r, c.g, c.b, c.w]
}

/// The three states a person can leave the bulb in.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Lit {
    On,
    Off,
    Asleep,
}

fn put(bulb: &mut VirtualBulb, state: Lit) {
    bulb.apply_command(match state {
        Lit::On => Command::Wake,
        Lit::Off => Command::SetPower { on: false },
        Lit::Asleep => Command::SleepNow { fade_out_secs: 0 },
    });
    if state == Lit::Off {
        // Switching a sleeping bulb off leaves it asleep.
        bulb.is_sleeping = false;
    }
}

fn lit(bulb: &VirtualBulb) -> Lit {
    match (bulb.state.power, bulb.is_sleeping) {
        (true, _) => Lit::On,
        (_, true) => Lit::Asleep,
        _ => Lit::Off,
    }
}

fn any_lit() -> impl Strategy<Value = Lit> {
    prop::sample::select(vec![Lit::On, Lit::Off, Lit::Asleep])
}

proptest! {
    #![proptest_config(bulb_testkit::config())]

    /// A command that lights the bulb by accident drains the battery, and one that fails to
    /// leaves a dark bulb.
    #[test]
    fn only_the_right_commands_switch_the_light(
        mut bulb in bulb(), before in any_lit(),
        cmd in prop_oneof![
            4 => command(),
            1 => (0..3u8).prop_map(|brightness| Command::SetBrightness { brightness }),
        ],
    ) {
        put(&mut bulb, before);
        // A new time can also be one that the schedule has something for.
        bulb.state.sleep.schedule.enabled &= !matches!(cmd, Command::SyncClock { .. });
        let running = (bulb.sleep_remaining_ms, bulb.fade_remaining_ms);
        let expected = match cmd {
            Command::Wake | Command::SetPower { on: true } => Lit::On,
            Command::SetSolidColor { .. }
            | Command::SetBuiltinPattern { .. }
            | Command::SetCustomPattern { .. } => Lit::On,
            Command::RecallPreset { slot } if bulb.presets[usize::from(slot)].occupied => Lit::On,
            // Dragging the brightness up wakes a sleeping bulb but doesn't undo switching it off.
            Command::SetBrightness { brightness: 1.. } if before == Lit::Asleep => Lit::On,
            Command::SetPower { on: false } if before == Lit::On => Lit::Off,
            Command::SleepNow { fade_out_secs: 1.. } if before == Lit::On => Lit::On,
            // There is nothing to fade on a dark bulb, so it sleeps at once.
            Command::SleepNow { .. } => Lit::Asleep,
            _ => before,
        };
        bulb.apply_command(cmd);
        prop_assert_eq!(lit(&bulb), expected);
        if expected != Lit::On {
            prop_assert_eq!(bulb.telemetry().sleep_remaining_secs, 0, "counting down while dark");
        } else if before == Lit::On && matches!(
            cmd,
            Command::SetBrightness { .. } | Command::SetName { .. } | Command::SavePreset { .. }
                | Command::Identify | Command::SetPowerLimit { .. } | Command::RequestState
        ) {
            let now = (bulb.sleep_remaining_ms, bulb.fade_remaining_ms);
            prop_assert_eq!(now, running, "postponed the sleep timer");
        }
        check_invariants(&bulb)?;
    }

    /// The limit protects the LED wiring. Dimming further than it asks for would look broken.
    #[test]
    fn the_power_limit_keeps_the_color_and_most_of_the_light(
        frame in frame(), limit in MIN_POWER_LIMIT_MA..=MAX_POWER_LIMIT_MA,
    ) {
        let before = estimate_led_current_ma(&frame);
        let mut limited = frame;
        apply_power_limit(&mut limited, limit);
        // The LEDs draw 2.7 mA even when dark. All channels share what is left.
        let dark = 2.7;
        let share = if before > limit {
            (f64::from(limit) - dark) / (f64::from(before) - dark)
        } else {
            1.0
        };
        for (b, a) in frame.into_iter().flat_map(channels).zip(limited.into_iter().flat_map(channels)) {
            let ideal = f64::from(b) * share;
            prop_assert!((ideal - f64::from(a)).abs() <= 2.0, "{b} became {a}, not {ideal:.1}");
        }
    }

    /// The bulb lasts as long as its capacity and current say, however often it ticks.
    #[test]
    fn the_simulated_battery_follows_the_current(
        color in rgbw(), cap in 500..=10_000u16, charging in any::<bool>(), steps in 1..500u64,
        step_ms in 1..200u64,
    ) {
        let mut bulb = VirtualBulb::default();
        bulb.apply_command(Command::SetSolidColor { color });
        bulb.apply_command(Command::SetBatteryCapacity { capacity_mah: cap });
        bulb.set_battery_mv(3_700);
        bulb.set_charging(charging);
        let mut stepped = bulb.clone();

        // A pack goes from full (4.2 V) to empty (3.0 V) in capacity / current hours.
        let ma = if charging { 1_500.0 } else { f64::from(bulb.telemetry().estimated_ma) };
        bulb.tick(6 * 60_000);
        let moved_mv = (f64::from(bulb.battery_uv) / 1000.0 - 3_700.0).abs();
        let expected_mv = 1_200.0 * 0.1 * ma / f64::from(cap);
        prop_assert!((moved_mv - expected_mv).abs() < 0.01, "{moved_mv} mV, not {expected_mv}");
        prop_assert_eq!(bulb.battery_uv > 3_700_000, charging);

        // Also if the light goes out in between.
        stepped.sleep_remaining_ms = steps * step_ms / 2;
        stepped.state.sleep.fade_out_secs = 0;
        let mut at_once = stepped.clone();
        at_once.tick(steps * step_ms);
        for _ in 0..steps {
            stepped.tick(step_ms);
        }
        prop_assert_eq!(stepped.battery_uv, at_once.battery_uv);
    }

    /// Runtime times current is the charge that is left.
    #[test]
    fn runtime_adds_up(pct in 0..=100u8, cap in 500..=30_000u16, ma in 1..=2_000u16) {
        let left_mah = f64::from(cap) * f64::from(pct) / 100.0;
        let mins = estimate_runtime_mins(pct, cap, ma);
        let ideal = (left_mah * 60.0 / f64::from(ma)).min(f64::from(u16::MAX));
        // `left_mah` is rounded down to a whole mAh.
        prop_assert!((ideal - f64::from(mins)).abs() <= 1.0 + 60.0 / f64::from(ma), "{mins}, not {ideal}");
        prop_assert_eq!(estimate_runtime_mins(pct, cap, 0), 0);
    }
}

proptest! {
    #![proptest_config(bulb_testkit::slow_config())]

    /// Anyone in Bluetooth range can write to the bulb. A damaged packet must not crash it, and
    /// one that is accepted must hold values the bulb can store and send on.
    #[test]
    fn a_damaged_packet_is_refused_or_harmless(cmd in command(), state in state(), noise in any::<u8>()) {
        let mut buf = [0u8; MAX_PACKET_LEN];
        let mut again = [0u8; MAX_PACKET_LEN];
        let n = encode_command(&cmd, &mut buf).unwrap();
        for at in 0..n {
            for value in (0..=16).chain([noise, 0xFF]) {
                let mut damaged = buf;
                damaged[at] = value;
                if let Ok(read) = decode_command(&damaged[..n]) {
                    let len = encode_command(&read, &mut again).unwrap();
                    prop_assert_eq!(decode_command(&again[..len]), Ok(read));
                }
            }
        }
        let n = encode_state(&state, &mut buf).unwrap();
        for at in 0..n {
            for value in (0..=16).chain([noise, 0xFF]) {
                let mut damaged = buf;
                damaged[at] = value;
                if let Ok(read) = decode_state(&damaged[..n]) {
                    match encode_state(&read, &mut again) {
                        Ok(len) => prop_assert_eq!(decode_state(&again[..len]), Ok(read)),
                        // An app can show a pattern that it doesn't know, but not send it back.
                        Err(_) => prop_assert_eq!(read.mode, LightMode::Unknown),
                    }
                }
            }
        }
    }
}

#[test]
fn the_simulated_level_moves_smoothly_from_empty_to_full() {
    assert_eq!(battery_mv_to_percent(3_000), 0);
    assert_eq!(battery_mv_to_percent(4_200), 100);
    for mv in 2_900..4_300 {
        let step = battery_mv_to_percent(mv + 1) - battery_mv_to_percent(mv);
        assert!(step <= 1, "{step} points between {mv} and {} mV", mv + 1);
    }
}

/// `color kelvin` and the presets built from it go from amber through warm white to blue.
#[test]
fn color_temperature_moves_smoothly_from_warm_to_cool() {
    assert_eq!(Rgbw::from_kelvin(1_800), Rgbw::new(220, 85, 0, 80));
    assert_eq!(Rgbw::from_kelvin(3_000), Rgbw::new(0, 0, 0, 255));
    assert_eq!(Rgbw::from_kelvin(6_500), Rgbw::new(100, 155, 255, 180));
    for k in 0..10_000 {
        let (a, b) = (
            channels(Rgbw::from_kelvin(k)),
            channels(Rgbw::from_kelvin(k + 1)),
        );
        for (a, b) in a.into_iter().zip(b) {
            assert!(a.abs_diff(b) <= 1, "{a} to {b} at {k} K");
        }
        let cooler = b[2] >= a[2] && (b[2] > 0 || b[0] <= a[0]);
        assert!(cooler, "got warmer at {k} K");
    }
}

/// Slots come from apps, which can send any number.
#[test]
fn a_preset_slot_that_does_not_exist_is_ignored() {
    let bulb = VirtualBulb::default();
    for slot in PRESET_COUNT as u8..=255 {
        for cmd in [Command::SavePreset { slot }, Command::RecallPreset { slot }] {
            let mut after = bulb.clone();
            after.apply_command(cmd);
            assert_eq!(after, bulb, "{cmd:?}");
        }
    }
}

#[test]
fn there_is_no_tenth_led() {
    assert_eq!(index_to_xy(LED_COUNT), None);
    assert_eq!(index_to_designator(LED_COUNT), None);
}

#[test]
fn typed_commands_mean_what_they_say() {
    let mut bulb = VirtualBulb::default();
    let mut run = |line: &str| execute_text_on_sim(&mut bulb, line).map(|r| (r.message, r.state));
    for pct in 0..=100 {
        let (status, _) = run(&format!("brightness {pct}%")).unwrap();
        assert!(
            status.contains(&format!(" bri={pct}% ")),
            "{pct}%: {status}"
        );
        assert!(status.ends_with("sleep=off"), "{status}");
    }
    let (status, _) = run("sleep timer 30").unwrap();
    assert!(status.ends_with("sleep_in=1800s"), "{status}");
    for (shown, on) in [(" [OFF] ", false), (" [ON] ", true)] {
        let (message, state) = run("toggle").unwrap();
        assert!(message.contains(shown) && state.power == on, "{message}");
    }
    // Previewing the toggle of a lit bulb shows the packet that switches it off.
    assert!(run("ble toggle").unwrap().0.ends_with("010100"));
    for (name, color) in [
        ("warm", Rgbw::WARM_WHITE),
        ("cool", Rgbw::COOL_WHITE),
        ("blue", Rgbw::rgb(18, 95, 255)),
        ("black", Rgbw::BLACK),
        ("kelvin 2700", Rgbw::from_kelvin(2_700)),
    ] {
        let (_, state) = run(&format!("color {name}")).unwrap();
        assert_eq!(state.mode, LightMode::Solid { color }, "{name}");
    }
    run("custom paint breathe speed=9 all:red").unwrap();
    let (status, _) = run("custom paint rotate 4:blue").unwrap();
    assert!(status.contains("paint3x3(rotate,spd=9)"), "{status}");
    for line in [
        "presets save 1",
        "brightness 101%",
        "clock 24:00",
        "clock 12:60",
        "preset save 0",
        "preset save 9",
        "custom paint static all:red 9:blue",
    ] {
        assert!(run(line).is_err(), "{line}");
    }
}
