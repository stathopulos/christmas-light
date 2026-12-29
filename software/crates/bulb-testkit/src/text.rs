//! Generated text commands (`bulb_core::text_cmd`) and the `Command` each one must produce.

use bulb_core::{
    xy_to_index, BulbState, Command, CustomPattern, CustomStop, LightMode, Rgbw, SleepConfig,
    LED_COUNT, MAX_CUSTOM_STOPS,
};
use proptest::collection::vec;
use proptest::option;
use proptest::prelude::*;

use crate::strategies::*;

/// One line typed against `state`. Many commands keep the settings they don't mention.
#[derive(Debug, Clone)]
pub struct Line {
    pub state: BulbState,
    pub text: String,
    pub command: Command,
}

impl Line {
    /// The same command under `ble`, which shows its packet. The whole command may be quoted.
    pub fn preview(&self, quoted: bool) -> String {
        if quoted && !self.text.contains('"') {
            format!("ble \"{}\"", self.text)
        } else {
            format!("ble {}", self.text)
        }
    }
}

/// A valid line for every command the grammar can express.
pub fn line() -> impl Strategy<Value = Line> {
    state().prop_flat_map(|state| {
        prop_oneof![
            4 => plain(),
            2 => pattern(state),
            1 => paint(state),
            2 => sleep(state.sleep),
        ]
        .prop_map(move |(text, command)| Line {
            state,
            text,
            command,
        })
    })
}

fn hex(c: Rgbw) -> String {
    format!("#{:02x}{:02x}{:02x}{:02x}", c.r, c.g, c.b, c.w)
}

fn hhmm(minute: u16) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

/// Lines whose meaning doesn't depend on the current state.
fn plain() -> impl Strategy<Value = (String, Command)> {
    prop_oneof![
        any::<bool>().prop_map(|on| {
            let text = if on { "on" } else { "off" };
            (text.into(), Command::SetPower { on })
        }),
        Just(("wake".into(), Command::Wake)),
        Just(("identify".into(), Command::Identify)),
        any::<u8>().prop_map(|brightness| (
            format!("brightness {brightness}"),
            Command::SetBrightness { brightness }
        )),
        rgbw().prop_map(|color| (
            format!("color {}", hex(color)),
            Command::SetSolidColor { color }
        )),
        rgbw().prop_map(|color| (
            format!("color {} {} {} {}", color.r, color.g, color.b, color.w),
            Command::SetSolidColor { color }
        )),
        (
            transition(),
            1..=6000u16,
            vec(rgbw(), 1..=MAX_CUSTOM_STOPS),
            any::<u8>()
        )
            .prop_map(|(transition, duration_ds, colors, speed)| {
                let ms = u32::from(duration_ds) * 100;
                let list: Vec<_> = colors.iter().copied().map(hex).collect();
                let stops: Vec<_> = colors
                    .into_iter()
                    .map(|color| CustomStop { color, duration_ds })
                    .collect();
                (
                    format!(
                        "custom sequence {} {ms} {} speed={speed}",
                        transition.slug(),
                        list.join(" ")
                    ),
                    Command::SetCustomPattern {
                        custom: sequence(&stops, transition, speed),
                    },
                )
            }),
        (0..=600u16).prop_map(|fade_out_secs| (
            format!("sleep now fade={fade_out_secs}"),
            Command::SleepNow { fade_out_secs }
        )),
        minute_of_day().prop_map(|local_minute_of_day| (
            format!("clock {}", hhmm(local_minute_of_day)),
            Command::SyncClock {
                local_minute_of_day,
                unix_secs: 0
            }
        )),
        // Quotes keep inner spacing. The grammar has no escape for a quote itself.
        name()
            .prop_filter("name must be typeable", |name| {
                !name.is_empty() && !name.as_str().contains('"')
            })
            .prop_map(|name| (format!("name \"{name}\""), Command::SetName { name })),
        preset_index().prop_map(|slot| (
            format!("preset save {}", slot + 1),
            Command::SavePreset { slot }
        )),
        preset_index().prop_map(|slot| (
            format!("preset load {}", slot + 1),
            Command::RecallPreset { slot }
        )),
        (50..=370u16).prop_map(|limit_ma| (
            format!("powerlimit {limit_ma}"),
            Command::SetPowerLimit { limit_ma }
        )),
        (500..=30_000u16).prop_map(|capacity_mah| (
            format!("batterycap {capacity_mah}"),
            Command::SetBatteryCapacity { capacity_mah }
        )),
    ]
}

/// Options left out keep their current value, or the pattern's default after a switch.
fn pattern(state: BulbState) -> impl Strategy<Value = (String, Command)> {
    let pattern = match state.mode {
        LightMode::Builtin { pattern, .. } => {
            prop_oneof![3 => Just(pattern), 1 => builtin_pattern()].boxed()
        }
        _ => builtin_pattern().boxed(),
    };
    (
        pattern,
        option::weighted(0.3, any::<u8>()),
        option::weighted(0.3, any::<u8>()),
        option::weighted(0.3, rgbw()),
        option::weighted(0.3, rgbw()),
    )
        .prop_map(move |(pattern, speed, intensity, primary, secondary)| {
            let mut params = match state.mode {
                LightMode::Builtin { pattern: p, params } if p == pattern => params,
                _ => pattern.default_params(),
            };
            let mut text = format!("pattern {}", pattern.slug());
            if let Some(v) = speed {
                params.speed = v;
                text += &format!(" speed={v}");
            }
            if let Some(v) = intensity {
                params.intensity = v;
                text += &format!(" intensity={v}");
            }
            if let Some(c) = primary {
                params.primary = c;
                text += &format!(" primary={}", hex(c));
            }
            if let Some(c) = secondary {
                params.secondary = c;
                text += &format!(" secondary={}", hex(c));
            }
            (text, Command::SetBuiltinPattern { pattern, params })
        })
}

#[derive(Debug, Clone, Copy)]
enum Target {
    All,
    Index(usize),
    Xy(u8, u8),
}

/// Strokes apply in order on top of the current canvas, or on black in any other mode.
fn paint(state: BulbState) -> impl Strategy<Value = (String, Command)> {
    let target = prop_oneof![
        1 => Just(Target::All),
        3 => (0..LED_COUNT).prop_map(Target::Index),
        3 => (0..3u8, 0..3u8).prop_map(|(x, y)| Target::Xy(x, y)),
    ];
    (motion(), any::<u8>(), vec((target, rgbw()), 1..12)).prop_map(
        move |(motion, speed, strokes)| {
            let mut leds = match state.mode {
                LightMode::Custom {
                    custom: CustomPattern::Paint3x3 { leds, .. },
                } => leds,
                _ => [Rgbw::BLACK; LED_COUNT],
            };
            let mut text = format!("custom paint {} speed={speed}", motion.slug());
            for (target, color) in strokes {
                let at = match target {
                    Target::All => {
                        leds = [color; LED_COUNT];
                        "all".to_string()
                    }
                    Target::Index(i) => {
                        leds[i] = color;
                        i.to_string()
                    }
                    Target::Xy(x, y) => {
                        leds[xy_to_index(x, y).unwrap()] = color;
                        format!("{x},{y}")
                    }
                };
                text += &format!(" {at}:{}", hex(color));
            }
            (
                text,
                Command::SetCustomPattern {
                    custom: CustomPattern::Paint3x3 {
                        leds,
                        motion,
                        speed,
                    },
                },
            )
        },
    )
}

/// Each line edits one part of the current sleep settings.
fn sleep(current: SleepConfig) -> impl Strategy<Value = (String, Command)> {
    prop_oneof![
        (0..=1440u16, option::of(0..=600u16)).prop_map(move |(mins, fade)| {
            let mut sleep = current;
            sleep.timer_mins = mins;
            let mut text = format!("sleep timer {mins}");
            if let Some(secs) = fade {
                sleep.fade_out_secs = secs;
                text += &format!(" fade={secs}");
            }
            (text, sleep)
        }),
        (0..=600u16).prop_map(move |secs| {
            let mut sleep = current;
            sleep.fade_out_secs = secs;
            (format!("sleep fade {secs}s"), sleep)
        }),
        any::<bool>().prop_map(move |enabled| {
            let mut sleep = current;
            sleep.wake_on_button = enabled;
            let value = if enabled { "on" } else { "off" };
            (format!("sleep button {value}"), sleep)
        }),
        any::<u16>().prop_map(move |secs| {
            let mut sleep = current;
            sleep.ble_wake_interval_secs = secs;
            (format!("sleep blewake {secs}"), sleep)
        }),
        (minute_of_day(), minute_of_day()).prop_map(move |(on, off)| {
            let mut sleep = current;
            sleep.schedule.enabled = true;
            sleep.schedule.on_minute = on;
            sleep.schedule.off_minute = off;
            (format!("sleep schedule {} {}", hhmm(on), hhmm(off)), sleep)
        }),
        any::<u16>().prop_map(move |mv| {
            let mut sleep = current;
            sleep.low_battery_mv = mv;
            (format!("sleep lowbatt {mv}"), sleep)
        }),
        Just(current).prop_map(|mut sleep| {
            sleep.schedule.enabled = false;
            ("sleep schedule off".to_string(), sleep)
        }),
        Just(current).prop_map(|mut sleep| {
            sleep.schedule.enabled = false;
            sleep.timer_mins = 0;
            ("sleep off".to_string(), sleep)
        }),
    ]
    .prop_map(|(text, sleep)| (text, Command::SetSleepConfig { sleep }))
}
