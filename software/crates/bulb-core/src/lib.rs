//! `bulb-core` — Shared `#![no_std]` core library for the Rechargeable RGB Christmas Bulb.
//!
//! Provides:
//! - Hardware constants & 3×3 serpentine SK6812RGBW geometry (`hardware`)
//! - RGBW / HSV / Kelvin / Gamma color utilities (`color`)
//! - Canonical bulb state, presets, sleep & schedule configuration (`state`)
//! - Deterministic integer 3×3 pattern renderer (`pattern`)
//! - Compact binary BLE GATT wire protocol (`protocol`)
//! - Signed firmware update messages (`update`)
//! - Complete virtual firmware state machine (`sim`)
//! - Shared text command parser & executor for tight human/AI dev loops (`text_cmd`, `alloc`)

#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(feature = "alloc")]
extern crate alloc;

pub mod color;
pub mod diagnostics;
pub mod hardware;
pub mod pattern;
pub mod protocol;
pub mod sim;
pub mod state;
#[cfg(feature = "alloc")]
pub mod text_cmd;
pub mod update;

pub use color::{gamma8, Hsv, Rgbw, PALETTE_NAMES, PALETTE_SWATCHES};
pub use hardware::{
    adc_mv_to_battery_mv, apply_power_limit, battery_current_ma, battery_mv_to_percent,
    estimate_led_current_ma, estimate_runtime_mins, estimate_total_current_ma, index_to_designator,
    index_to_xy, xy_to_index, BOOST_EFFICIENCY_PCT, CHARGE_CURRENT_MA, CHARGE_TERMINATION_MA,
    CHARGE_VOLTAGE_MV, CONTROLLER_ACTIVE_MA, CONTROLLER_LIGHT_SLEEP_UA, CONTROLLER_SLEEP_UA,
    DEFAULT_BATTERY_CAPACITY_MAH, GRID_HEIGHT, GRID_WIDTH, LED_COORDS, LED_COUNT,
};
pub use pattern::PatternEngine;
pub use protocol::{
    decode_command, decode_frame, decode_state, decode_telemetry, encode_command, encode_frame,
    encode_state, encode_telemetry, Command, ProtocolError, CHAR_COMMAND_UUID, CHAR_FRAME_UUID,
    CHAR_STATE_UUID, CHAR_TELEMETRY_UUID, MAX_PACKET_LEN, PROTOCOL_VERSION, SERVICE_UUID,
    TELEMETRY_LEN,
};
pub use sim::VirtualBulb;
pub use state::{
    default_presets, BuiltinPattern, BulbName, BulbState, CustomPattern, CustomStop, DailySchedule,
    DeviceTelemetry, LightMode, PaintMotion, PatternParams, PresetSlot, SleepConfig,
    TransitionMode, MAX_CUSTOM_STOPS, MAX_NAME_LEN, PRESET_COUNT,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serpentine_geometry_roundtrip() {
        for idx in 0..LED_COUNT {
            let (x, y) = index_to_xy(idx).unwrap();
            assert_eq!(xy_to_index(x, y), Some(idx));
        }
        // Center is LED5 (idx 4)
        assert_eq!(xy_to_index(1, 1), Some(4));
        assert_eq!(index_to_designator(4), Some("LED5"));
        // Data enters LED9 (idx 0, bottom-right) and ends at LED1 (idx 8, top-left)
        assert_eq!(xy_to_index(2, 2), Some(0));
        assert_eq!(index_to_designator(0), Some("LED9"));
        assert_eq!(xy_to_index(0, 0), Some(8));
        assert_eq!(index_to_designator(8), Some("LED1"));
    }

    #[test]
    fn protocol_command_and_state_roundtrip() {
        let mut stops = [CustomStop::default(); MAX_CUSTOM_STOPS];
        stops[0] = CustomStop {
            color: Rgbw::new(255, 0, 0, 10),
            duration_ds: 12,
        };
        stops[1] = CustomStop {
            color: Rgbw::new(0, 255, 60, 0),
            duration_ds: 25,
        };
        let commands = [
            Command::SetPower { on: false },
            Command::SetBrightness { brightness: 180 },
            Command::SetSolidColor {
                color: Rgbw::new(10, 20, 30, 200),
            },
            Command::SetBuiltinPattern {
                pattern: BuiltinPattern::Fire,
                params: BuiltinPattern::Fire.default_params(),
            },
            Command::SetCustomPattern {
                custom: CustomPattern::Sequence {
                    stops,
                    len: 2,
                    transition: TransitionMode::Ripple,
                    speed: 140,
                },
            },
            Command::SetCustomPattern {
                custom: CustomPattern::Paint3x3 {
                    leds: [Rgbw::new(50, 100, 150, 20); LED_COUNT],
                    motion: PaintMotion::Rotate,
                    speed: 160,
                },
            },
            Command::SetSleepConfig {
                sleep: SleepConfig {
                    timer_mins: 45,
                    fade_out_secs: 60,
                    schedule: DailySchedule {
                        enabled: true,
                        on_minute: 17 * 60 + 30,
                        off_minute: 23 * 60,
                    },
                    low_battery_mv: 3250,
                    wake_on_button: true,
                    ble_wake_interval_secs: 20,
                },
            },
            Command::SleepNow { fade_out_secs: 15 },
            Command::Wake,
            Command::SyncClock {
                local_minute_of_day: 1080,
                unix_secs: 1_766_174_400,
            },
            Command::SetName {
                name: BulbName::from_str_trunc("Porch Left"),
            },
            Command::SavePreset { slot: 3 },
            Command::RecallPreset { slot: 1 },
            Command::Identify,
            Command::SetPowerLimit { limit_ma: 400 },
            Command::SetBatteryCapacity { capacity_mah: 6000 },
            Command::RequestState,
        ];

        let mut buf = [0u8; MAX_PACKET_LEN];
        for cmd in commands {
            let n = encode_command(&cmd, &mut buf).unwrap();
            assert!(n <= MAX_PACKET_LEN);
            let decoded = decode_command(&buf[..n]).unwrap();
            assert_eq!(decoded, cmd);
        }

        // State & Telemetry roundtrip
        let mut sim = VirtualBulb::new("Porch Left");
        sim.apply_command(Command::SetBuiltinPattern {
            pattern: BuiltinPattern::Aurora,
            params: BuiltinPattern::Aurora.default_params(),
        });
        let n = sim.read_state_gatt(&mut buf).unwrap();
        assert_eq!(decode_state(&buf[..n]).unwrap(), sim.state);

        let n = sim.read_telemetry_gatt(&mut buf).unwrap();
        assert_eq!(decode_telemetry(&buf[..n]).unwrap(), sim.telemetry());
    }

    #[test]
    fn power_limiter_caps_led_rail_current() {
        let mut frame = [Rgbw::new(255, 255, 255, 255); LED_COUNT];
        // Nine LEDs at 3 x 8 mA + 16.5 mA.
        assert_eq!(estimate_led_current_ma(&frame), 367);
        let full = frame;
        apply_power_limit(&mut frame, hardware::MAX_POWER_LIMIT_MA);
        assert_eq!(frame, full, "the highest limit dims nothing");
        apply_power_limit(&mut frame, 367);
        assert_eq!(frame, full, "a frame at the limit stays unchanged");
        apply_power_limit(&mut frame, 366);
        assert!(estimate_led_current_ma(&frame) <= 366);
        frame = full;
        apply_power_limit(&mut frame, 200);
        assert!((195..=200).contains(&estimate_led_current_ma(&frame)));
    }

    #[test]
    fn sleep_timer_fade_and_low_battery_cutoff() {
        let mut sim = VirtualBulb::new("Test");
        let mut cfg = sim.state.sleep;
        cfg.timer_mins = 1;
        cfg.fade_out_secs = 10;
        sim.apply_command(Command::SetSleepConfig { sleep: cfg });
        assert_eq!(sim.telemetry().sleep_remaining_secs, 60);

        // Advance 65s => halfway through 10s fade-out
        sim.tick(65_000);
        assert!(!sim.is_sleeping);
        assert!(sim.current_fade_scale() < 160 && sim.current_fade_scale() > 90);

        // Finish fade-out => deep sleep
        sim.tick(6_000);
        assert!(sim.is_sleeping);
        assert!(!sim.state.power);
        assert_eq!(sim.render_frame(), [Rgbw::BLACK; LED_COUNT]);

        // Button press wakes it back up
        sim.press_button();
        assert!(!sim.is_sleeping);
        assert!(sim.state.power);

        // Low-battery protection puts it into deep sleep
        sim.set_battery_mv(3150);
        sim.tick(1000);
        assert!(sim.is_sleeping);

        // Multi-minute tick crosses scheduled wake/sleep minutes cleanly & 16ms 60fps ticks drain battery
        sim.set_battery_mv(4050);
        sim.apply_command(Command::SyncClock {
            local_minute_of_day: 16 * 60 + 55,
            unix_secs: 0,
        });
        let mut sched_cfg = sim.state.sleep;
        sched_cfg.timer_mins = 0;
        sched_cfg.fade_out_secs = 0;
        sched_cfg.schedule = DailySchedule {
            enabled: true,
            on_minute: 17 * 60,
            off_minute: 23 * 60,
        };
        sim.apply_command(Command::SetSleepConfig { sleep: sched_cfg });
        sim.tick(10 * 60_000); // crosses 17:00 -> wakes
        assert!(!sim.is_sleeping);
        assert!(sim.state.power);

        let before_uv = sim.battery_uv;
        for _ in 0..60 {
            sim.tick(16); // 60fps ticks must accumulate drain instead of truncating to 0
        }
        assert!(sim.battery_uv < before_uv);
    }

    /// The estimate used to follow every pulse of a pattern, and climb during a sleep fade.
    #[test]
    fn runtime_follows_the_mode_and_not_the_frame() {
        let mut stops = [CustomStop::default(); MAX_CUSTOM_STOPS];
        stops[0] = CustomStop {
            color: Rgbw::rgb(255, 255, 255),
            duration_ds: 10,
        };
        stops[1] = CustomStop {
            color: Rgbw::BLACK,
            duration_ds: 50,
        };
        let sequence = LightMode::Custom {
            custom: CustomPattern::Sequence {
                stops,
                len: 2,
                transition: TransitionMode::Snap,
                speed: 200,
            },
        };
        let builtins = BuiltinPattern::ALL.map(|pattern| LightMode::Builtin {
            pattern,
            params: pattern.default_params(),
        });
        for mode in builtins.into_iter().chain([sequence]) {
            let mut sim = VirtualBulb::default();
            sim.state.mode = mode;
            let first = sim.telemetry().estimated_runtime_mins;
            let mut live_ma = 0;
            for _ in 0..1200 {
                sim.tick(100);
                let t = sim.telemetry();
                live_ma += u32::from(t.estimated_ma);
                assert!(t.estimated_runtime_mins.abs_diff(first) <= first / 50);
            }
            let live_ma = live_ma / 1200;
            let mean_ma = battery_current_ma(PatternEngine::average_led_current_ma(&sim.state));
            assert!(
                u32::from(mean_ma).abs_diff(live_ma) <= live_ma / 10,
                "{mode:?}: expected {mean_ma} mA, drew {live_ma} mA"
            );
        }

        let mut sim = VirtualBulb::default();
        let lit = sim.telemetry().estimated_runtime_mins;
        sim.apply_command(Command::SleepNow { fade_out_secs: 60 });
        sim.tick(50_000);
        assert!(sim.telemetry().estimated_runtime_mins.abs_diff(lit) <= lit / 50);
    }

    #[test]
    fn simulated_charge_takes_as_long_as_it_says() {
        let mut sim = VirtualBulb::default();
        assert_eq!(sim.telemetry().full_in_mins, None);
        sim.set_battery_mv(3_700);
        sim.set_charging(true);
        let mins = sim.telemetry().full_in_mins.unwrap();
        sim.tick(u64::from(mins - 1) * 60_000);
        assert_eq!(sim.telemetry().full_in_mins, Some(1));
        sim.tick(60_000);
        let full = sim.telemetry();
        assert_eq!((full.full_in_mins, full.charge_ma), (Some(0), Some(0)));
    }

    #[test]
    fn deep_sleep_suppresses_new_and_in_flight_identify_pulses() {
        let mut sim = VirtualBulb::default();
        sim.apply_command(Command::SetPower { on: false });
        sim.apply_command(Command::Identify);
        assert_ne!(sim.render_frame(), [Rgbw::BLACK; LED_COUNT]);
        assert!(sim.telemetry().estimated_ma > CONTROLLER_ACTIVE_MA);
        sim.set_battery_mv(3100);
        sim.tick(1);
        assert!(sim.is_sleeping);
        assert_eq!(sim.render_frame(), [Rgbw::BLACK; LED_COUNT]);
        sim.apply_command(Command::Identify);
        assert_eq!(sim.render_frame(), [Rgbw::BLACK; LED_COUNT]);
    }

    #[test]
    fn schedule_times_countdown_and_fade_from_their_own_boundaries() {
        let mut sim = VirtualBulb::default();
        sim.apply_command(Command::SyncClock {
            local_minute_of_day: 960,
            unix_secs: 0,
        });
        sim.state.sleep.schedule = DailySchedule {
            enabled: true,
            on_minute: 1020,
            off_minute: 1030,
        };
        sim.state.sleep.timer_mins = 15;
        sim.state.sleep.fade_out_secs = 30;
        sim.apply_command(Command::SetPower { on: false });
        sim.tick(3_600_000);
        assert!(sim.state.power);
        assert_eq!(sim.sleep_remaining_ms, 900_000);
        sim.tick(500);
        sim.tick(609_500);
        assert_eq!(sim.fade_remaining_ms, 20_000);
        sim.tick(20_000);
        assert!(sim.is_sleeping);
    }

    #[test]
    fn sync_clock_preserves_sub_minute_seconds() {
        let mut sim = VirtualBulb::default();
        sim.apply_command(Command::SetPower { on: false });
        sim.state.sleep.schedule = DailySchedule {
            enabled: true,
            on_minute: 17 * 60,
            off_minute: 23 * 60,
        };
        sim.apply_command(Command::SyncClock {
            local_minute_of_day: 16 * 60 + 59,
            unix_secs: 1_766_200_000, // :40 past the minute
        });
        sim.tick(19_000);
        assert!(!sim.state.power);
        sim.tick(1_000);
        assert!(sim.state.power);
        assert_eq!(sim.local_minute_of_day, 17 * 60);
    }

    #[test]
    fn fire_pattern_has_spatial_variation_across_rows() {
        let mut state = BulbState {
            mode: LightMode::Builtin {
                pattern: BuiltinPattern::Fire,
                params: BuiltinPattern::Fire.default_params(),
            },
            ..BulbState::default()
        };
        let frame = PatternEngine::render_frame(&state, 1234, false, 255);
        // Should not be all identical or all black
        assert!(frame.iter().any(|p| p.r > 50));
        assert!(frame.iter().any(|p| *p != frame[0]));

        // Exercise every built-in pattern & custom pattern mode across timestamps without panics
        for pat in BuiltinPattern::ALL {
            state.mode = LightMode::Builtin {
                pattern: pat,
                params: pat.default_params(),
            };
            for t in [0u64, 17, 500, 1234, 99_999] {
                let f = PatternEngine::render_frame(&state, t, false, 255);
                assert!(estimate_led_current_ma(&f) <= state.power_limit_ma);
            }
        }
        for motion in [
            PaintMotion::Static,
            PaintMotion::Breathe,
            PaintMotion::Shimmer,
            PaintMotion::Rotate,
        ] {
            state.mode = LightMode::Custom {
                custom: CustomPattern::Paint3x3 {
                    leds: [Rgbw::new(120, 40, 200, 30); LED_COUNT],
                    motion,
                    speed: 180,
                },
            };
            let _ = PatternEngine::render_frame(&state, 4321, false, 255);
        }
        for trans in [
            TransitionMode::Snap,
            TransitionMode::Fade,
            TransitionMode::Ripple,
            TransitionMode::Sparkle,
        ] {
            let mut stops = [CustomStop::default(); MAX_CUSTOM_STOPS];
            stops[0] = CustomStop {
                color: Rgbw::rgb(255, 0, 0),
                duration_ds: 10,
            };
            stops[1] = CustomStop {
                color: Rgbw::rgb(0, 255, 0),
                duration_ds: 10,
            };
            state.mode = LightMode::Custom {
                custom: CustomPattern::Sequence {
                    stops,
                    len: 2,
                    transition: trans,
                    speed: 150,
                },
            };
            let _ = PatternEngine::render_frame(&state, 4321, false, 255);
        }
    }

    #[cfg(feature = "alloc")]
    #[test]
    fn text_command_interface_end_to_end() {
        let mut sim = VirtualBulb::new("Tree Top");
        let r = text_cmd::execute_text_on_sim(&mut sim, "pattern fire speed=160 intensity=220")
            .unwrap();
        assert!(r.ok);
        assert!(r.gatt_hex.is_some());
        assert!(matches!(
            r.state.mode,
            LightMode::Builtin {
                pattern: BuiltinPattern::Fire,
                ..
            }
        ));

        let r2 = text_cmd::execute_text_on_sim(
            &mut sim,
            "custom sequence ripple 800 #ff0000 #00ff00 gold",
        )
        .unwrap();
        assert!(matches!(
            r2.state.mode,
            LightMode::Custom {
                custom: CustomPattern::Sequence { len: 3, .. }
            }
        ));

        let r3 = text_cmd::execute_text_on_sim(&mut sim, "sleep timer 30m fade=20").unwrap();
        assert_eq!(r3.state.sleep.timer_mins, 30);
        assert_eq!(r3.state.sleep.fade_out_secs, 20);

        let r4 = text_cmd::execute_text_on_sim(&mut sim, "ble color warm").unwrap();
        assert!(r4.message.contains("gatt (6 bytes)"));
    }
}
