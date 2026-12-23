//! The LED encoder, boost sequencer, battery monitor, button, advertising and console buffers.

use std::fmt::Write;

use bulb_core::protocol::SERVICE_UUID_BYTES;
use bulb_core::{battery_mv_to_percent, encode_command, SleepConfig, MAX_PACKET_LEN};
use bulb_fw_core::button::{BUTTON_DEBOUNCE_MS, MEDIUM_HOLD_MS};
use bulb_fw_core::*;
use bulb_testkit::strategies::*;
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::select;

/// Contact bounce: alternating levels, each shorter than the debounce window.
fn bounce() -> impl Strategy<Value = Vec<u64>> {
    vec(1..20u64, 0..3).prop_map(|half| half.iter().flat_map(|&ms| [ms, ms]).collect())
}

/// How long the button is held, away from the exact gesture thresholds, and what it means.
fn hold() -> impl Strategy<Value = (u64, Vec<ButtonEvent>)> {
    use ButtonEvent::*;
    prop_oneof![
        (60..1_050u64).prop_map(|ms| (ms, vec![ShortPress])),
        (1_250..2_850u64).prop_map(|ms| (ms, vec![CyclePreset])),
        (3_050..7_850u64).prop_map(|ms| (ms, vec![LongHoldIdentify])),
        (8_050..12_000u64).prop_map(|ms| (ms, vec![LongHoldIdentify, FactoryReset])),
    ]
}

/// Poll the button every `poll` ms while its level follows `(pressed, ms)` segments.
fn press_through(poll: u64, segments: &[(bool, u64)]) -> (ButtonStateMachine, Vec<ButtonEvent>) {
    let mut button = ButtonStateMachine::new();
    let mut events = Vec::new();
    let (mut start, mut now) = (0, 0);
    for &(pressed, ms) in segments {
        while now < start + ms {
            events.extend(button.update(pressed, now));
            now += poll;
        }
        start += ms;
    }
    (button, events)
}

proptest! {
    #![proptest_config(bulb_testkit::config())]

    #[test]
    fn leds_receive_the_exact_frame_within_datasheet_timing(frame in frame()) {
        let mut spi = [0u8; SK6812_SPI_BUF_LEN];
        encode_frame_spi(&frame, &mut spi);
        // The decoder rejects any pulse or reset gap outside the SK6812 limits.
        let wave = decode_and_verify_spi_waveform(&spi, SK6812_SPI_HZ);
        prop_assert_eq!(wave.map(|w| w.leds), Ok(frame));
    }

    #[test]
    fn leds_are_only_driven_on_a_settled_rail(
        steps in vec((
            any::<bool>(),
            prop::bool::weighted(0.1),
            select(vec![BoostOverride::Auto, BoostOverride::ForceOn, BoostOverride::ForceOff]),
            0..12u64,
        ), 1..80),
    ) {
        let mut power = PowerSequencer::new();
        let mut now = 0;
        let mut enabled_at = None;
        let mut black_since = None;
        for (need_leds, low_battery, mode, ms) in steps {
            now += ms;
            power.set_override(mode);
            match power.step(need_leds, low_battery, now) {
                PowerAction::None => {}
                PowerAction::EnableBoost => {
                    prop_assert_eq!(enabled_at.replace(now), None);
                    black_since = Some(0);
                }
                PowerAction::BlackoutBeforeBoostOff => black_since = Some(now),
                PowerAction::DisableBoost => {
                    prop_assert!(enabled_at.take().is_some());
                    let black = black_since.expect("rail cut while the LEDs were lit");
                    prop_assert!(now - black >= BOOST_SHUTDOWN_DWELL_MS || black == 0);
                }
            }
            if power.can_transmit_leds() {
                prop_assert!(now - enabled_at.unwrap() >= BOOST_SETTLE_MS);
                prop_assert!(!low_battery);
                black_since = None;
            }
            prop_assert_eq!(power.is_rail_off(), enabled_at.is_none());
        }
        for _ in 0..2 {
            now += BOOST_SHUTDOWN_DWELL_MS;
            power.step(true, true, now);
        }
        prop_assert!(power.is_rail_off(), "a low battery must always cut the rail");
    }

    #[test]
    fn each_press_is_one_gesture(
        presses in vec((bounce(), hold(), bounce(), 100..500u64), 1..5), poll in 1..=16u64,
    ) {
        let mut segments = vec![(false, 100)];
        let mut expected = Vec::new();
        for (down, (ms, events), up, gap) in &presses {
            segments.extend(down.iter().enumerate().map(|(i, &ms)| (i % 2 == 0, ms)));
            segments.push((true, *ms));
            segments.extend(up.iter().enumerate().map(|(i, &ms)| (i % 2 == 1, ms)));
            segments.push((false, *gap));
            expected.extend(events.iter().copied());
        }
        let (button, events) = press_through(poll, &segments);
        prop_assert_eq!(events, expected);
        prop_assert_eq!(button.press_count() as usize, presses.len());
        prop_assert!(!button.is_pressed());
    }

    /// Gaps are longer than the polling period. A shorter one can't be told from a steady press.
    #[test]
    fn noise_shorter_than_the_debounce_window_is_ignored(
        noise in vec((1..BUTTON_DEBOUNCE_MS, 17..200u64), 0..20), poll in 1..=16u64,
    ) {
        let segments: Vec<_> = noise.iter().flat_map(|&(on, off)| [(true, on), (false, off)]).collect();
        let (button, events) = press_through(poll, &segments);
        prop_assert!(events.is_empty() && button.press_count() == 0);
    }

    /// The press that wakes the bulb must not also switch it off when released.
    #[test]
    fn a_wake_press_is_used_up(ms in 0..MEDIUM_HOLD_MS * 3) {
        let mut button = ButtonStateMachine::new();
        button.consume_wake_press(true, 0);
        for now in (0..ms).step_by(10) {
            prop_assert_eq!(button.update(true, now), None);
        }
        for now in (ms..ms + 100).step_by(10) {
            prop_assert_eq!(button.update(false, now), None);
        }
        prop_assert!(!button.is_pressed());
    }

    #[test]
    fn battery_readings_stay_within_what_was_measured(
        samples in vec((1000..=2500u16, prop::bool::weighted(0.2)), 1..60),
        low in prop_oneof![Just(0u16), 2800..3600u16], gain in 850..=1150u16,
    ) {
        let mut monitor = BatteryMonitor::new(gain);
        let (mut min, mut max) = (u16::MAX, 0);
        let mut below = 0;
        for (i, (adc, usb)) in samples.into_iter().enumerate() {
            let r = monitor.push_sample(adc, i as u64 * ADC_SAMPLE_INTERVAL_MS, low, usb);
            let mv = ((u32::from(adc) * 2 * u32::from(gain) + 500) / 1000) as u16;
            (min, max) = (min.min(mv), max.max(mv));
            prop_assert!((min..=max).contains(&r.battery_mv), "{} outside {min}..={max}", r.battery_mv);
            prop_assert_eq!(r.battery_pct, battery_mv_to_percent(r.battery_mv));
            if r.battery_mv <= low {
                below += 1;
            }
            if low == 0 || usb {
                prop_assert!(!r.low_battery_cutoff);
            }
            if r.low_battery_cutoff {
                prop_assert!(below >= 5, "cut off after {below} low readings");
            }
        }
    }

    #[test]
    fn a_depleted_battery_is_always_noticed(
        before in vec(1000..=2125u16, 0..30), low in 2800..3600u16, margin in 20..300u16,
    ) {
        let mut monitor = BatteryMonitor::default();
        let depleted = std::iter::repeat_n((low - margin) / 2, 45);
        let mut last = None;
        for (i, adc) in before.into_iter().chain(depleted).enumerate() {
            last = Some(monitor.push_sample(adc, i as u64 * ADC_SAMPLE_INTERVAL_MS, low, false));
        }
        prop_assert!(last.unwrap().low_battery_cutoff);
    }

    #[test]
    fn timed_wakes_land_on_the_schedule(
        mut cfg in sleep_config(), now in minute_of_day(), sub_ms in 0..60_000u16,
    ) {
        const DAY_MS: u64 = 1440 * 60_000;
        cfg.schedule.enabled = true;
        let on_time = SleepConfig { ble_wake_interval_secs: 0, ..cfg };
        let ms = compute_next_wake_ms(&on_time, true, now, sub_ms).unwrap();
        prop_assert!(ms > 0 && ms <= DAY_MS);
        let wake = (u64::from(now) * 60_000 + u64::from(sub_ms) + ms) % DAY_MS;
        prop_assert_eq!(wake, u64::from(cfg.schedule.on_minute) * 60_000);

        // Bluetooth check-ins may wake it sooner, never later.
        let either = compute_next_wake_ms(&cfg, true, now, sub_ms).unwrap();
        let interval = u64::from(cfg.ble_wake_interval_secs) * 1000;
        prop_assert_eq!(either, if interval > 0 { ms.min(interval) } else { ms });
    }

    #[test]
    fn scanners_see_the_name_and_service(name in name(), noise in vec(any::<u8>(), 0..=31)) {
        let (scan, len) = build_scan_response(&name);
        prop_assert!(len <= MAX_LEGACY_ADV_LEN);
        let seen = parse_advertising_packets(&build_adv_data(), &scan[..len]).unwrap();
        prop_assert_eq!(seen.service_uuid_be, Some(SERVICE_UUID_BYTES));
        prop_assert_eq!(seen.local_name, Some(name).filter(|n| !n.is_empty()));
        let _ = parse_advertising_packets(&noise, &noise);
    }

    #[test]
    fn diagnostics_report_the_opcode_that_was_sent(cmd in command()) {
        let mut packet = [0u8; MAX_PACKET_LEN];
        encode_command(&cmd, &mut packet).unwrap();
        prop_assert_eq!(command_opcode(&cmd), packet[1]);
    }

    #[test]
    fn typed_lines_arrive_whole_or_not_at_all(lines in vec("[ -~]{0,40}", 1..5), ending in select(vec!["\n", "\r", "\r\n"])) {
        let mut buffer = LineBuffer::<32>::new();
        let mut received = Vec::new();
        for byte in lines.iter().flat_map(|l| l.bytes().chain(ending.bytes())) {
            received.extend(buffer.push_byte(byte).map(str::to_string));
        }
        let expected: Vec<_> = lines.into_iter().filter(|l| (1..=32).contains(&l.len())).collect();
        prop_assert_eq!(received, expected);
    }

    #[test]
    fn long_responses_keep_their_beginning(parts in vec(".{0,20}", 0..6)) {
        let mut out = FixedResponse::<48>::new();
        let full = parts.concat();
        for part in &parts {
            out.write_str(part).unwrap();
        }
        prop_assert_eq!(out.is_truncated(), full.len() > 48);
        prop_assert!(full.starts_with(out.as_str()));
        prop_assert!(out.as_str().len() >= full.len().min(48 - 3), "response was dropped");
    }
}
