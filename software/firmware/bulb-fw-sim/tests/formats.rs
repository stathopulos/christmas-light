//! What earlier firmware left in the bulb. See `bulb-testkit/fixtures/README.md`.

use bulb_core::{
    BuiltinPattern, BulbName, BulbState, LightMode, PaintMotion, PatternParams, PresetSlot,
    TransitionMode, PRESET_COUNT,
};
use bulb_fw_core::{
    FuelGauge, GaugeCheckpoint, GaugeSample, PersistedConfig, SleepRetention, StorageManager,
    SLEEP_RETENTION_BYTES,
};
use bulb_fw_sim::VirtualNorFlash;
use bulb_testkit::fixtures::{cases, color, entry, paint, save, sequence, sleep, Case, Report};
use serde::Serialize;
use serde_json::json;

const CAPACITY_MAH: u16 = 6200;

/// What the gauge makes of a checkpoint. It has no names or units in its raw form.
#[derive(Serialize)]
struct Battery {
    percent: u8,
    on_usb_power: bool,
    minutes_left_at_100_ma: u16,
    resistance_mohm: u16,
    charge_current_ma: u16,
    learned_capacity_mah: u16,
}

fn battery(checkpoint: &GaugeCheckpoint) -> Option<Battery> {
    let gauge = FuelGauge::resume(CAPACITY_MAH, checkpoint)?;
    Some(Battery {
        percent: gauge.percent(),
        on_usb_power: gauge.on_usb_power(),
        minutes_left_at_100_ma: gauge.runtime_mins(0, 0.1),
        resistance_mohm: gauge.resistance_mohm(),
        charge_current_ma: gauge.charge_current_ma(),
        learned_capacity_mah: gauge.learned_capacity_mah(),
    })
}

#[derive(Serialize)]
struct Settings {
    state: BulbState,
    presets: [PresetSlot; PRESET_COUNT],
    boot_count: u32,
    adc_gain_permille: u16,
    clean_shutdown: bool,
    battery: Option<Battery>,
}

fn settings(config: &PersistedConfig) -> Settings {
    Settings {
        state: config.state,
        presets: config.presets,
        boot_count: config.boot_count,
        adc_gain_permille: config.adc_gain_permille,
        clean_shutdown: config.clean_shutdown,
        battery: config.battery.as_ref().and_then(battery),
    }
}

#[derive(Serialize)]
struct Asleep {
    is_sleeping: bool,
    low_battery_cutoff: bool,
    clock_synced: bool,
    local_minute_of_day: u16,
    sub_minute_ms: u16,
    sleep_duration_ms: u32,
    battery: Option<Battery>,
}

fn asleep(retained: &SleepRetention) -> Asleep {
    Asleep {
        is_sleeping: retained.is_sleeping,
        low_battery_cutoff: retained.low_battery_cutoff,
        clock_synced: retained.clock_synced,
        local_minute_of_day: retained.local_minute_of_day,
        sub_minute_ms: retained.sub_minute_ms,
        sleep_duration_ms: retained.sleep_duration_ms,
        battery: retained.battery.as_ref().and_then(battery),
    }
}

/// Firmware like 901da6e counted about twice the real LED current. The resistance and capacity it
/// learned that way would mislead this one for days, so it only keeps the level.
fn only_level_counts(case: &mut Case) {
    if case.name.starts_with("901da6e/") {
        if let Some(battery) = case.value["battery"].as_object_mut() {
            battery.retain(|field, _| ["percent", "on_usb_power"].contains(&field.as_str()));
        }
    }
}

/// The new firmware starts from the settings that the old one saved.
#[test]
fn settings_survive_an_update() {
    let mut report = Report::default();
    for mut case in cases("flash.json", "settings") {
        only_level_counts(&mut case);
        let mut flash = VirtualNorFlash::new(2);
        flash.raw_bytes_mut().copy_from_slice(&case.bytes);
        match StorageManager::new().load(&mut flash).unwrap() {
            Some(config) => report.compare(&case.name, &case.value, &json!(settings(&config))),
            None => report.fail(
                &case.name,
                "is refused, so updating a bulb would erase its name, light, presets and schedule",
            ),
        }
    }
    report.finish();
}

/// Installing firmware resets the chip, and any boot except a timed wake clears this memory. A new
/// layout may therefore refuse the old one, but must not mistake it for something else.
#[test]
fn sleep_state_is_exact_or_refused() {
    let mut report = Report::default();
    for mut case in cases("sleep.json", "retained") {
        only_level_counts(&mut case);
        case.bytes.resize(SLEEP_RETENTION_BYTES, 0);
        if let Some(retained) = SleepRetention::decode(&case.bytes.try_into().unwrap()) {
            report.compare(&case.name, &case.value, &json!(asleep(&retained)));
        }
    }
    report.finish();
}

/// A gauge that has watched a pack for an hour.
fn gauge(on_usb_power: bool) -> GaugeCheckpoint {
    let mut gauge = FuelGauge::new(CAPACITY_MAH);
    for second in 0..3600u16 {
        let load_a = if second % 60 < 30 { 0.1 } else { 0.45 };
        let hours = f32::from(second) / 3600.0;
        let volts = if on_usb_power {
            3.86 + 0.08 * hours
        } else {
            3.93 - 0.02 * hours - 0.14 * load_a
        };
        let sample = GaugeSample {
            volts,
            load_a,
            mean_load_a: load_a,
            elapsed_s: 1.0,
            usb_host: on_usb_power,
        };
        gauge.update(&sample, 3310);
    }
    gauge.checkpoint()
}

fn preset(brightness: u8, mode: LightMode) -> PresetSlot {
    PresetSlot {
        occupied: true,
        mode,
        brightness,
    }
}

fn config(name: &str, mode: LightMode, presets: [PresetSlot; PRESET_COUNT]) -> PersistedConfig {
    PersistedConfig {
        state: BulbState {
            brightness: 0x8D,
            mode,
            sleep: sleep(true, false),
            active_preset: Some(5),
            power_limit_ma: 0x0159,
            battery_capacity_mah: CAPACITY_MAH,
            name: BulbName::from_str_trunc(name),
            ..BulbState::default()
        },
        presets,
        boot_count: 0x0102_0304,
        adc_gain_permille: 973,
        clean_shutdown: false,
        ..PersistedConfig::default()
    }
}

/// The storage area after saving each configuration in turn, and what the last one means.
fn saved(about: &str, configs: &[PersistedConfig]) -> String {
    let mut flash = VirtualNorFlash::new(2);
    let mut storage = StorageManager::new();
    storage.load(&mut flash).unwrap();
    for config in configs {
        storage.save(&mut flash, config).unwrap();
    }
    let newest = settings(configs.last().unwrap());
    entry(Some(about), flash.raw_bytes(), &newest)
}

#[test]
#[ignore = "records new fixtures, see bulb-testkit/fixtures/README.md"]
fn capture() {
    let solid = LightMode::Solid { color: color(0x21) };
    let builtin = |pattern: BuiltinPattern| LightMode::Builtin {
        pattern,
        params: PatternParams {
            speed: 0x51 + pattern.id(),
            intensity: 0x61 + pattern.id(),
            primary: color(0x71),
            secondary: color(0x81),
        },
    };
    let sequence = |len, transition| LightMode::Custom {
        custom: sequence(len, transition),
    };
    let paint = |motion| LightMode::Custom {
        custom: paint(motion),
    };
    let empty = PresetSlot::default();

    let mut first = PersistedConfig::default();
    first.boot_count += 1;
    let mut on_battery = config(
        "Süßer Baum",
        sequence(2, TransitionMode::Ripple),
        [
            preset(0x31, solid),
            preset(0x32, builtin(BuiltinPattern::Snowfall)),
            preset(0x33, sequence(1, TransitionMode::Snap)),
            preset(0x34, sequence(8, TransitionMode::Fade)),
            empty,
            preset(0x36, paint(PaintMotion::Static)),
            preset(0x37, paint(PaintMotion::Rotate)),
            empty,
        ],
    );
    on_battery.battery = Some(gauge(false));
    let mut charging = config(
        "exactly twenty-four char",
        paint(PaintMotion::Shimmer),
        [
            empty,
            preset(0x42, sequence(3, TransitionMode::Sparkle)),
            preset(0x43, sequence(2, TransitionMode::Ripple)),
            preset(0x44, paint(PaintMotion::Breathe)),
            preset(0x45, paint(PaintMotion::Shimmer)),
            preset(0x46, builtin(BuiltinPattern::Solid)),
            preset(0x47, builtin(BuiltinPattern::Fire)),
            preset(0x48, builtin(BuiltinPattern::Aurora)),
        ],
    );
    charging.clean_shutdown = true;
    charging.battery = Some(gauge(true));

    // Four saves fill the first sector, so the sixth is the second one in the other sector.
    let mut six = vec![first.clone(); 5];
    six.push(charging);
    let flash = [
        saved("first save, without fuel gauge data", &[first]),
        saved("custom presets, on battery", &[on_battery]),
        saved("sixth save, on USB power", &six),
    ];
    save("flash.json", &[("settings", flash.to_vec())]);

    let retained = SleepRetention {
        local_minute_of_day: 0x0432,
        sub_minute_ms: 0x1234,
        sleep_duration_ms: 0x0001_7318,
        ..SleepRetention::default()
    };
    let sleeping = SleepRetention {
        is_sleeping: true,
        ..retained
    };
    let low_battery = SleepRetention {
        low_battery_cutoff: true,
        battery: Some(gauge(false)),
        ..retained
    };
    let clock = SleepRetention {
        clock_synced: true,
        battery: Some(gauge(true)),
        ..retained
    };
    let retained =
        [sleeping, low_battery, clock].map(|state| entry(None, &state.encode(), &asleep(&state)));
    save("sleep.json", &[("retained", retained.to_vec())]);
}

#[path = "formats/crash.rs"]
mod crash;
#[path = "formats/retained.rs"]
mod retained;

#[test]
fn crash_trailer_is_optional_and_independently_checked() {
    use bulb_core::text_cmd::bytes_to_hex;

    for mut case in cases("crash.json", "sectors") {
        let app = crash::boot(&case.bytes);
        let id = app.diagnostics().crash.unwrap().event_id;
        let expected = case.value["event_id"]
            .as_str()
            .unwrap_or("0000000000000000");
        assert_eq!(bytes_to_hex(&id), expected, "{}", case.name);

        // The reader before event IDs consumes exactly this prefix.
        let written = crash::saved_sector(*app.last_crash().unwrap());
        assert_eq!(&written[..296], &case.bytes[..296], "{}", case.name);
        assert_eq!(
            &written[304..308],
            &bulb_fw_core::crc32(&written[296..304]).to_le_bytes()
        );

        case.bytes[296] ^= 1;
        let damaged = crash::boot(&case.bytes);
        assert_eq!(damaged.last_crash(), app.last_crash());
        assert_eq!(damaged.diagnostics().crash.unwrap().event_id, [0; 8]);

        case.bytes[8] ^= 1;
        assert!(
            crash::boot(&case.bytes).last_crash().is_none(),
            "{}",
            case.name
        );
    }
}
