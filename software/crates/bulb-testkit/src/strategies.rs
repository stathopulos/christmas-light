//! Generators for the types in `bulb_core::{color, state, protocol}`.
//!
//! Unless a name says `unchecked`, values are in the form a peer decodes from the wire: minutes
//! below 1440, preset slots below 8, and unused sequence stops and empty preset slots at their
//! defaults. Limits that the bulb itself applies (power, capacity, timers) are left unclamped.
//!
//! Large generators are boxed because nesting them by value overflows a debug test thread's stack.

use bulb_core::{
    BuiltinPattern, BulbName, BulbState, Command, CustomPattern, CustomStop, DailySchedule,
    DeviceTelemetry, LightMode, PaintMotion, PatternParams, PresetSlot, Rgbw, SleepConfig,
    TransitionMode, LED_COUNT, MAX_CUSTOM_STOPS, PRESET_COUNT,
};
use proptest::array::{uniform2, uniform8, uniform9};
use proptest::collection::vec;
use proptest::option;
use proptest::prelude::*;
use proptest::sample::select;

pub fn rgbw() -> impl Strategy<Value = Rgbw> {
    prop_oneof![
        4 => any::<[u8; 4]>().prop_map(|[r, g, b, w]| Rgbw::new(r, g, b, w)),
        1 => select(vec![
            Rgbw::BLACK,
            Rgbw::WARM_WHITE,
            Rgbw::COOL_WHITE,
            Rgbw::new(255, 255, 255, 255),
        ]),
    ]
}

pub fn frame() -> impl Strategy<Value = [Rgbw; LED_COUNT]> {
    uniform9(rgbw())
}

/// Text a person could type or paste as a name, often padded, multi-byte or too long.
pub fn name_text() -> impl Strategy<Value = String> {
    let ch = prop_oneof![
        6 => proptest::char::range('!', '~'),
        2 => Just(' '),
        2 => any::<char>(),
    ];
    vec(ch, 0..32).prop_map(String::from_iter)
}

pub fn name() -> impl Strategy<Value = BulbName> {
    name_text().prop_map(|s| BulbName::from_str_trunc(&s))
}

pub fn builtin_pattern() -> impl Strategy<Value = BuiltinPattern> {
    select(BuiltinPattern::ALL.to_vec())
}

pub fn pattern_params() -> impl Strategy<Value = PatternParams> {
    (any::<u8>(), any::<u8>(), rgbw(), rgbw()).prop_map(|(speed, intensity, primary, secondary)| {
        PatternParams {
            speed,
            intensity,
            primary,
            secondary,
        }
    })
}

pub fn transition() -> impl Strategy<Value = TransitionMode> {
    (0..4u8).prop_map(|v| TransitionMode::from_u8(v).unwrap())
}

pub fn motion() -> impl Strategy<Value = PaintMotion> {
    (0..4u8).prop_map(|v| PaintMotion::from_u8(v).unwrap())
}

fn custom_stop() -> impl Strategy<Value = CustomStop> {
    let duration = prop_oneof![0..=50u16, any::<u16>()];
    (rgbw(), duration).prop_map(|(color, duration_ds)| CustomStop { color, duration_ds })
}

/// Build a sequence from its active stops, leaving the rest at their defaults.
pub fn sequence(active: &[CustomStop], transition: TransitionMode, speed: u8) -> CustomPattern {
    let mut stops = [CustomStop::default(); MAX_CUSTOM_STOPS];
    stops[..active.len()].copy_from_slice(active);
    CustomPattern::Sequence {
        stops,
        len: active.len() as u8,
        transition,
        speed,
    }
}

pub fn custom_pattern() -> BoxedStrategy<CustomPattern> {
    prop_oneof![
        (
            vec(custom_stop(), 1..=MAX_CUSTOM_STOPS),
            transition(),
            any::<u8>()
        )
            .prop_map(|(active, transition, speed)| sequence(&active, transition, speed)),
        (frame(), motion(), any::<u8>()).prop_map(|(leds, motion, speed)| {
            CustomPattern::Paint3x3 {
                leds,
                motion,
                speed,
            }
        }),
    ]
    .boxed()
}

pub fn light_mode() -> BoxedStrategy<LightMode> {
    prop_oneof![
        rgbw().prop_map(|color| LightMode::Solid { color }),
        (builtin_pattern(), pattern_params())
            .prop_map(|(pattern, params)| LightMode::Builtin { pattern, params }),
        custom_pattern().prop_map(|custom| LightMode::Custom { custom }),
    ]
    .boxed()
}

pub fn minute_of_day() -> impl Strategy<Value = u16> {
    0..1440u16
}

pub fn schedule() -> impl Strategy<Value = DailySchedule> {
    (any::<bool>(), minute_of_day(), minute_of_day()).prop_map(
        |(enabled, on_minute, off_minute)| DailySchedule {
            enabled,
            on_minute,
            off_minute,
        },
    )
}

/// Fade lengths, weighted toward ones a simulated run can finish.
pub fn fade_secs() -> impl Strategy<Value = u16> {
    prop_oneof![2 => Just(0), 4 => 1..=90u16, 1 => any::<u16>()]
}

pub fn sleep_config() -> BoxedStrategy<SleepConfig> {
    (
        prop_oneof![2 => Just(0), 4 => 1..=5u16, 1 => 0..=1440u16, 1 => any::<u16>()],
        fade_secs(),
        schedule(),
        prop_oneof![2 => Just(0), 6 => 2500..=3600u16, 1 => any::<u16>()],
        any::<bool>(),
        prop_oneof![Just(0), 1..=120u16, any::<u16>()],
    )
        .prop_map(
            |(
                timer_mins,
                fade_out_secs,
                schedule,
                low_battery_mv,
                wake_on_button,
                ble_wake_interval_secs,
            )| SleepConfig {
                timer_mins,
                fade_out_secs,
                schedule,
                low_battery_mv,
                wake_on_button,
                ble_wake_interval_secs,
            },
        )
        .boxed()
}

pub fn preset_index() -> impl Strategy<Value = u8> {
    0..PRESET_COUNT as u8
}

/// Any command a peer accepts, covering every opcode.
pub fn command() -> BoxedStrategy<Command> {
    prop_oneof![
        any::<bool>().prop_map(|on| Command::SetPower { on }),
        any::<u8>().prop_map(|brightness| Command::SetBrightness { brightness }),
        rgbw().prop_map(|color| Command::SetSolidColor { color }),
        (builtin_pattern(), pattern_params())
            .prop_map(|(pattern, params)| Command::SetBuiltinPattern { pattern, params }),
        custom_pattern().prop_map(|custom| Command::SetCustomPattern { custom }),
        sleep_config().prop_map(|sleep| Command::SetSleepConfig { sleep }),
        fade_secs().prop_map(|fade_out_secs| Command::SleepNow { fade_out_secs }),
        Just(Command::Wake),
        (minute_of_day(), any::<u64>()).prop_map(|(local_minute_of_day, unix_secs)| {
            Command::SyncClock {
                local_minute_of_day,
                unix_secs,
            }
        }),
        name().prop_map(|name| Command::SetName { name }),
        preset_index().prop_map(|slot| Command::SavePreset { slot }),
        preset_index().prop_map(|slot| Command::RecallPreset { slot }),
        Just(Command::Identify),
        any::<u16>().prop_map(|limit_ma| Command::SetPowerLimit { limit_ma }),
        any::<u16>().prop_map(|capacity_mah| Command::SetBatteryCapacity { capacity_mah }),
        Just(Command::RequestState),
    ]
    .boxed()
}

/// Any `Command` value the type can hold, such as one built by a UI or parsed from JSON.
/// Minutes, slots and sequence lengths may be out of range.
pub fn unchecked_command() -> BoxedStrategy<Command> {
    prop_oneof![
        4 => command(),
        1 => any::<u8>().prop_map(|slot| Command::SavePreset { slot }),
        1 => any::<u8>().prop_map(|slot| Command::RecallPreset { slot }),
        1 => (any::<u16>(), any::<u64>()).prop_map(|(local_minute_of_day, unix_secs)| {
            Command::SyncClock { local_minute_of_day, unix_secs }
        }),
        1 => (sleep_config(), any::<u16>(), any::<u16>()).prop_map(|(mut sleep, on, off)| {
            sleep.schedule.on_minute = on;
            sleep.schedule.off_minute = off;
            Command::SetSleepConfig { sleep }
        }),
        2 => (uniform8(custom_stop()), any::<u8>(), transition(), any::<u8>()).prop_map(
            |(stops, len, transition, speed)| Command::SetCustomPattern {
                custom: CustomPattern::Sequence { stops, len, transition, speed },
            }
        ),
    ]
    .boxed()
}

pub fn state() -> BoxedStrategy<BulbState> {
    (
        any::<bool>(),
        any::<u8>(),
        light_mode(),
        sleep_config(),
        option::of(preset_index()),
        any::<u16>(),
        any::<u16>(),
        name(),
    )
        .prop_map(
            |(
                power,
                brightness,
                mode,
                sleep,
                active_preset,
                power_limit_ma,
                battery_capacity_mah,
                name,
            )| BulbState {
                power,
                brightness,
                mode,
                sleep,
                active_preset,
                power_limit_ma,
                battery_capacity_mah,
                name,
            },
        )
        .boxed()
}

pub fn presets() -> impl Strategy<Value = [PresetSlot; PRESET_COUNT]> {
    let occupied = (light_mode(), any::<u8>()).prop_map(|(mode, brightness)| PresetSlot {
        occupied: true,
        mode,
        brightness,
    });
    uniform8(prop_oneof![1 => Just(PresetSlot::default()), 3 => occupied].boxed())
}

pub fn telemetry() -> impl Strategy<Value = DeviceTelemetry> {
    (
        any::<(u16, u8, u16, u16, u32, u32, u16)>(),
        any::<[bool; 4]>(),
        any::<[u8; 4]>(),
        // The largest value means "unknown" on the wire.
        uniform2(option::of(0..u16::MAX)),
    )
        .prop_map(|(numbers, flags, versions, battery)| DeviceTelemetry {
            battery_mv: numbers.0,
            battery_pct: numbers.1,
            estimated_ma: numbers.2,
            estimated_runtime_mins: numbers.3,
            uptime_secs: numbers.4,
            sleep_remaining_secs: numbers.5,
            local_minute_of_day: numbers.6,
            charging: flags[0],
            is_sleeping: flags[1],
            clock_synced: flags[2],
            standby_runtime: flags[3],
            fw_major: versions[0],
            fw_minor: versions[1],
            fw_patch: versions[2],
            hw_rev: versions[3],
            charge_ma: battery[0],
            full_in_mins: battery[1],
        })
}
