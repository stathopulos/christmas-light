//! The bulb state machine, which the firmware also runs.

use bulb_core::*;
use bulb_testkit::sim::*;
use bulb_testkit::strategies::*;
use proptest::option;
use proptest::prelude::*;

proptest! {
    #![proptest_config(bulb_testkit::config())]

    #[test]
    fn invariants_hold_after_any_history(ops in ops()) {
        let mut bulb = VirtualBulb::default();
        check_invariants(&bulb)?;
        for op in ops {
            apply(&mut bulb, op);
            check_invariants(&bulb).map_err(|e| TestCaseError::fail(format!("after {op:?}: {e}")))?;
        }
    }

    /// `bulb --state-file` and long-running tests save the whole simulator as JSON.
    #[test]
    fn a_saved_simulator_resumes_exactly(mut bulb in bulb(), next in ops()) {
        let json = serde_json::to_string(&bulb).unwrap();
        let mut resumed: VirtualBulb = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(&resumed, &bulb);
        for op in next {
            apply(&mut bulb, op);
            apply(&mut resumed, op);
        }
        prop_assert_eq!(resumed, bulb);
    }

    /// The firmware ticks every few ms, the web app per frame and the CLI in one jump.
    /// The battery is left out because its drain follows the frame shown at each tick.
    #[test]
    fn tick_size_does_not_change_timers(
        mut bulb in bulb(), schedule in schedule(), total in tick_ms(),
        cuts in prop::collection::vec(any::<prop::sample::Index>(), 0..6),
    ) {
        bulb.state.sleep.schedule = schedule;
        bulb.state.sleep.low_battery_mv = 0;
        let mut stepped = bulb.clone();
        bulb.tick(total);

        let mut stops: Vec<u64> = cuts.iter().map(|i| i.index(total as usize) as u64).collect();
        stops.extend([0, total]);
        stops.sort_unstable();
        for pair in stops.windows(2) {
            stepped.tick(pair[1] - pair[0]);
        }

        stepped.set_battery_mv(4000);
        bulb.set_battery_mv(4000);
        prop_assert_eq!(stepped, bulb);
    }

    /// An app corrects the clock on every visit. That must not cost a switching time, and a time
    /// that isn't near must not replay what the schedule had in between.
    #[test]
    fn a_clock_correction_keeps_the_schedule(
        mut bulb in bulb(), schedule in schedule(), on in any::<bool>(),
        before in prop_oneof![0..=1_200u32, 0..86_400u32],
        ahead in prop_oneof![0..=1_200u32, 0..86_400u32],
    ) {
        prop_assume!(schedule.on_minute != schedule.off_minute);
        let from = (u32::from(schedule.on_minute) * 60 + 86_400 - before) % 86_400;
        let set = |secs: u32| Command::SyncClock {
            local_minute_of_day: (secs / 60 % 1440) as u16,
            unix_secs: secs.into(),
        };
        let mut sleep = bulb.state.sleep;
        (sleep.timer_mins, sleep.fade_out_secs, sleep.low_battery_mv) = (0, 0, 0);
        sleep.schedule = DailySchedule { enabled: false, ..schedule };
        bulb.apply_command(Command::SetSleepConfig { sleep });
        bulb.apply_command(Command::SetPower { on });
        bulb.apply_command(set(from));
        sleep.schedule.enabled = true;
        bulb.apply_command(Command::SetSleepConfig { sleep });

        let mut expected = bulb.clone();
        if (from + ahead) / 60 - from / 60 <= 10 {
            expected.tick(u64::from(ahead) * 1000);
        }
        bulb.apply_command(set(from + ahead));
        prop_assert_eq!(bulb.state.power, expected.state.power);
        prop_assert_eq!(bulb.is_sleeping, expected.is_sleeping);
        prop_assert_eq!(bulb.clock_ms_of_day(), Some((from + ahead) % 86_400 * 1000));
    }

    /// Each day the user may have switched the schedule off and on again since it last fired.
    #[test]
    fn the_schedule_fires_on_every_day_it_is_enabled(
        mut bulb in bulb(), schedule in schedule(), wake in any::<bool>(),
        days in prop::collection::vec(any::<bool>(), 1..5),
    ) {
        prop_assume!(schedule.on_minute != schedule.off_minute);
        let target = if wake { schedule.on_minute } else { schedule.off_minute };
        let mut sleep = bulb.state.sleep;
        sleep.timer_mins = 0;
        sleep.fade_out_secs = 0;
        sleep.low_battery_mv = 0;
        bulb.apply_command(Command::SyncClock {
            local_minute_of_day: (target + 1439) % 1440,
            unix_secs: 0,
        });
        for enabled in days {
            sleep.schedule = DailySchedule { enabled, ..schedule };
            bulb.apply_command(Command::SetSleepConfig { sleep });
            bulb.apply_command(Command::SetPower { on: !wake });
            bulb.tick(60_000);
            prop_assert_eq!(bulb.local_minute_of_day, target);
            prop_assert_eq!(bulb.state.power, wake == enabled, "enabled={}", enabled);

            sleep.schedule.enabled = false;
            bulb.apply_command(Command::SetSleepConfig { sleep });
            bulb.tick(1439 * 60_000);
        }
    }

    #[test]
    fn sleep_countdown_and_fade_run_to_the_millisecond(
        mut bulb in bulb(), mins in 1..=1440u16, fade in 0..=600u16,
    ) {
        let mut sleep = bulb.state.sleep;
        sleep.schedule.enabled = false;
        sleep.low_battery_mv = 0;
        sleep.timer_mins = mins;
        sleep.fade_out_secs = fade;
        bulb.apply_command(Command::SetSleepConfig { sleep });
        bulb.apply_command(Command::Wake);
        let total = u64::from(mins) * 60_000 + u64::from(fade) * 1000;
        bulb.tick(total - 1);
        prop_assert!(!bulb.is_sleeping);
        bulb.tick(1);
        prop_assert!(bulb.is_sleeping);
    }

    /// Also if somebody asks again, or the schedule has its "off" time.
    #[test]
    fn fade_only_ever_dims(
        mut bulb in bulb(), secs in 1..=600u16,
        steps in prop::collection::vec((1..=60_000u64, option::of(0..=600u16)), 1..20),
    ) {
        bulb.state.sleep.schedule = DailySchedule {
            enabled: true,
            on_minute: bulb.local_minute_of_day,
            off_minute: (bulb.local_minute_of_day + 1) % 1440,
        };
        bulb.apply_command(Command::Wake);
        bulb.apply_command(Command::SleepNow { fade_out_secs: secs });
        let mut sleep = bulb.state.sleep;
        sleep.timer_mins = 10;
        bulb.apply_command(Command::SetSleepConfig { sleep });
        prop_assert_eq!(bulb.telemetry().sleep_remaining_secs, u32::from(secs));
        let mut last = bulb.current_fade_scale();
        prop_assert_eq!(last, 255);
        for (ms, again) in steps {
            let left_ms = bulb.fade_remaining_ms;
            if let Some(fade_out_secs) = again {
                bulb.apply_command(Command::SleepNow { fade_out_secs });
                prop_assert!(bulb.fade_remaining_ms <= left_ms);
                // Rounding can take one step off.
                prop_assert!(bulb.current_fade_scale().saturating_add(1) >= last || fade_out_secs == 0);
            }
            bulb.tick(ms);
            prop_assert!(bulb.current_fade_scale() <= last);
            last = bulb.current_fade_scale();
        }
    }

    #[test]
    fn the_battery_only_moves_the_right_way(
        mut bulb in bulb(), mv in prop_oneof![2400..=2800u16, 2800..=4200u16, 4200..=4250u16],
        charging in any::<bool>(), ms in tick_ms(),
    ) {
        bulb.set_battery_mv(mv);
        bulb.set_charging(charging);
        let before = bulb.battery_uv;
        bulb.tick(ms);
        if charging {
            prop_assert!(bulb.battery_uv >= before, "{} -> {} while charging", before, bulb.battery_uv);
        } else {
            prop_assert!(bulb.battery_uv <= before, "{} -> {} on battery", before, bulb.battery_uv);
        }
    }

    #[test]
    fn low_battery_puts_the_bulb_to_sleep(mut bulb in bulb(), mv in 2400..=4250u16, margin in 0..500u16) {
        bulb.state.sleep.low_battery_mv = mv + margin;
        bulb.apply_command(Command::Wake);
        bulb.set_charging(false);
        bulb.set_battery_mv(mv);
        bulb.tick(1);
        prop_assert!(bulb.is_sleeping, "awake at {} mV with a {} mV cutoff", mv, mv + margin);
    }

    #[test]
    fn presets_restore_mode_and_brightness(
        mut bulb in bulb(), slot in preset_index(), other in light_mode(), brightness in any::<u8>(),
    ) {
        let saved = (bulb.state.mode, bulb.state.brightness);
        bulb.apply_command(Command::SavePreset { slot });
        bulb.state.mode = other;
        bulb.state.brightness = brightness;
        bulb.apply_command(Command::RecallPreset { slot });
        prop_assert_eq!((bulb.state.mode, bulb.state.brightness), saved);
        prop_assert_eq!(bulb.state.active_preset, Some(slot));
        prop_assert!(bulb.state.power && !bulb.is_sleeping);
    }

    #[test]
    fn a_rejected_write_changes_nothing(mut bulb in bulb(), noise in prop::collection::vec(any::<u8>(), 0..64)) {
        let before = bulb.clone();
        if bulb.handle_gatt_write(&noise).is_err() {
            prop_assert_eq!(bulb, before);
        }
    }
}
