//! Bluetooth packets from earlier versions. See `bulb-testkit/fixtures/README.md`.

use bulb_core::*;
use bulb_testkit::fixtures::{cases, color, entry, paint, save, sequence, sleep, values, Report};
use serde::Serialize;
use serde_json::{json, Value};

type Encode<T> = fn(&T, &mut [u8]) -> Result<usize, ProtocolError>;
type Decode<T> = fn(&[u8]) -> Result<T, ProtocolError>;

fn packet<T>(encode: Encode<T>, value: &T) -> Vec<u8> {
    let mut buf = [0u8; MAX_PACKET_LEN];
    let n = encode(value, &mut buf).unwrap();
    buf[..n].to_vec()
}

fn check<T: Serialize + PartialEq>(kind: &str, encode: Encode<T>, decode: Decode<T>) {
    let mut report = Report::default();
    for case in cases("bluetooth.json", kind) {
        let value = match decode(&case.bytes) {
            Ok(value) => value,
            Err(e) => {
                report.fail(&case.name, format!("is refused: {e}"));
                continue;
            }
        };
        report.compare(&case.name, &case.value, &json!(value));

        // Earlier versions read the fields they know from the start of the packet.
        let mut sent = packet(encode, &value);
        if !sent.starts_with(&case.bytes) {
            let hex = text_cmd::bytes_to_hex(&sent);
            report.fail(&case.name, format!("is now sent as {hex}"));
        }
        // This version has to do the same when it is the earlier one.
        sent.extend([0x5A; 3]);
        if decode(&sent) != Ok(value) {
            report.fail(&case.name, "is misread when a later version adds to it");
        }
    }
    report.finish();
}

#[test]
fn commands_keep_their_meaning() {
    check("commands", encode_command, decode_command);
}

#[test]
fn states_keep_their_meaning() {
    check("states", encode_state, decode_state);
}

#[test]
fn telemetry_keeps_its_meaning() {
    check("telemetry", encode_telemetry, decode_telemetry);
}

#[test]
fn frames_keep_their_meaning() {
    check("frames", encode_frame, decode_frame);
}

/// An installed app looks for these IDs, so it can't find a bulb that changes them.
#[test]
fn bulbs_stay_discoverable() {
    let mut report = Report::default();
    let ids: Value = UUIDS.into_iter().collect();
    for (name, old) in values("bluetooth.json", "uuids") {
        report.compare(&name, &old, &ids);
    }
    report.finish();
}

const UUIDS: [(&str, &str); 5] = [
    ("service", SERVICE_UUID),
    ("command", CHAR_COMMAND_UUID),
    ("state", CHAR_STATE_UUID),
    ("telemetry", CHAR_TELEMETRY_UUID),
    ("frame", CHAR_FRAME_UUID),
];

/// A command, pattern or mode is only protected once its bytes are recorded.
#[test]
fn everything_that_can_be_sent_is_recorded() {
    let commands = cases("bluetooth.json", "commands");
    let values: String = commands.iter().map(|c| c.value.to_string()).collect();
    let mut missing = Vec::new();
    for id in 0..=u8::MAX {
        let known =
            decode_command(&[PROTOCOL_VERSION, id]) != Err(ProtocolError::InvalidOpcode(id));
        if known && !commands.iter().any(|c| c.bytes[1] == id) {
            missing.push(format!("opcode {id:#04x}"));
        }
        let names = [
            BuiltinPattern::from_u8(id).map(|v| ("pattern", v.slug())),
            TransitionMode::from_u8(id).map(|v| ("transition", v.slug())),
            PaintMotion::from_u8(id).map(|v| ("motion", v.slug())),
        ];
        for (key, name) in names.into_iter().flatten() {
            if !values.contains(&format!(r#""{key}":"{name}""#)) {
                missing.push(format!("{key} {name}"));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "add a fixture with {} as described in crates/bulb-testkit/fixtures/README.md",
        missing.join(", ")
    );
}

fn commands() -> Vec<Command> {
    let mut commands = vec![
        Command::SetPower { on: true },
        Command::SetPower { on: false },
        Command::SetBrightness { brightness: 141 },
        Command::SetSolidColor { color: color(0x21) },
    ];
    commands.extend(
        BuiltinPattern::ALL.map(|pattern| Command::SetBuiltinPattern {
            pattern,
            params: PatternParams {
                speed: 0x51 + pattern.id(),
                intensity: 0x61 + pattern.id(),
                primary: color(0x71),
                secondary: color(0x81),
            },
        }),
    );
    let custom = [
        sequence(1, TransitionMode::Snap),
        sequence(2, TransitionMode::Fade),
        sequence(3, TransitionMode::Ripple),
        sequence(8, TransitionMode::Sparkle),
        paint(PaintMotion::Static),
        paint(PaintMotion::Breathe),
        paint(PaintMotion::Shimmer),
        paint(PaintMotion::Rotate),
    ];
    commands.extend(custom.map(|custom| Command::SetCustomPattern { custom }));
    commands.extend([
        Command::SetSleepConfig {
            sleep: sleep(true, false),
        },
        Command::SetSleepConfig {
            sleep: sleep(false, true),
        },
        Command::SleepNow {
            fade_out_secs: 0x0123,
        },
        Command::Wake,
        Command::SyncClock {
            local_minute_of_day: 0x0432,
            unix_secs: 0x0102_0304_0506_0708,
        },
        Command::SetName {
            name: BulbName::from_str_trunc("Tannenbäumchen 🎄"),
        },
        Command::SavePreset { slot: 0 },
        Command::RecallPreset { slot: 7 },
        Command::Identify,
        Command::SetPowerLimit { limit_ma: 0x0159 },
        Command::SetBatteryCapacity {
            capacity_mah: 0x1838,
        },
        Command::RequestState,
    ]);
    commands
}

fn states() -> Vec<BulbState> {
    let state = |mode, active_preset: Option<u8>, name| BulbState {
        brightness: 0x8D,
        mode,
        sleep: sleep(active_preset.is_none(), active_preset.is_some()),
        active_preset,
        power_limit_ma: 0x0159,
        battery_capacity_mah: 0x1838,
        name: BulbName::from_str_trunc(name),
        ..BulbState::default()
    };
    let solid = LightMode::Solid { color: color(0x21) };
    let builtin = LightMode::Builtin {
        pattern: BuiltinPattern::Aurora,
        params: PatternParams {
            speed: 0x51,
            intensity: 0x61,
            primary: color(0x71),
            secondary: color(0x81),
        },
    };
    let [short, long, paint] = [
        sequence(2, TransitionMode::Ripple),
        sequence(8, TransitionMode::Sparkle),
        paint(PaintMotion::Rotate),
    ]
    .map(|custom| LightMode::Custom { custom });
    let mut states = vec![
        state(solid, None, "Porch"),
        state(builtin, Some(0), "Tree Top"),
        state(short, Some(7), "Süßer Baum"),
        state(long, None, "exactly twenty-four char"),
        state(paint, Some(3), ""),
    ];
    states[0].power = false;
    states
}

fn telemetry(charging: bool, is_sleeping: bool, clock_synced: bool) -> DeviceTelemetry {
    DeviceTelemetry {
        battery_mv: 0x0F1E,
        battery_pct: 87,
        charging,
        estimated_ma: 0x0123,
        estimated_runtime_mins: 0x0456,
        uptime_secs: 0x0102_0304,
        sleep_remaining_secs: 0x0506_0708,
        is_sleeping,
        clock_synced,
        local_minute_of_day: 0x0432,
        fw_major: 2,
        fw_minor: 7,
        fw_patch: 13,
        charge_ma: charging.then_some(0x0612),
        full_in_mins: charging.then_some(0x0047),
        ..DeviceTelemetry::default()
    }
}

fn entries<T: Serialize>(encode: Encode<T>, values: impl IntoIterator<Item = T>) -> Vec<String> {
    let values = values.into_iter();
    values
        .map(|value| entry(None, &packet(encode, &value), &value))
        .collect()
}

#[test]
#[ignore = "records new fixtures, see bulb-testkit/fixtures/README.md"]
fn capture() {
    let flags = [
        telemetry(false, false, false),
        telemetry(true, false, false),
        telemetry(false, true, false),
        telemetry(false, false, true),
        DeviceTelemetry {
            standby_runtime: true,
            estimated_runtime_mins: u16::MAX,
            ..telemetry(false, false, false)
        },
    ];
    let uuids = UUIDS.map(|(key, id)| format!(r#"{{"{key}": "{id}"}}"#));
    save(
        "bluetooth.json",
        &[
            ("uuids", uuids.to_vec()),
            ("commands", entries(encode_command, commands())),
            ("states", entries(encode_state, states())),
            ("telemetry", entries(encode_telemetry, flags)),
            (
                "frames",
                entries(
                    encode_frame,
                    [std::array::from_fn(|i| color(0x14 * i as u8 + 9))],
                ),
            ),
        ],
    );
}

fn diagnostics_value(d: &diagnostics::Diagnostics) -> Value {
    json!({
        "recovery":d.recovery,
        "record":d.crash.as_ref().map(ToString::to_string),
        "event_id":d.crash.as_ref().map(|c|text_cmd::bytes_to_hex(&c.event_id)),
    })
}

#[test]
#[ignore = "records new fixtures, see bulb-testkit/fixtures/README.md"]
fn capture_diagnostics() {
    use diagnostics::*;
    let mut frames = [0; MAX_FRAMES];
    frames[..2].copy_from_slice(&[0x42012342, 0x40381234]);
    let entries = [
        Diagnostics {
            recovery: false,
            crash: None,
        },
        Diagnostics {
            recovery: true,
            crash: None,
        },
        Diagnostics {
            recovery: true,
            crash: Some(CrashReport {
                kind: 2,
                in_a_row: 3,
                event_id: [1, 2, 3, 4, 5, 6, 7, 8],
                uptime_ms: 12345,
                build_id: std::array::from_fn(|i| i as u8),
                frames,
                count: 2,
            }),
        },
    ]
    .map(|d| {
        entry(
            None,
            d.encode(&mut [0; MAX_DIAGNOSTICS_LEN]),
            &diagnostics_value(&d),
        )
    });
    save(
        "diagnostics.json",
        &[
            ("uuid", vec![json!(CHAR_DIAGNOSTICS_UUID).to_string()]),
            ("diagnostics", entries.to_vec()),
        ],
    );
}

#[test]
fn diagnostics_tokens_are_local_to_a_crash_even_on_older_records() {
    use diagnostics::Diagnostics;
    let mut raw = vec![0; 53];
    raw[..4].copy_from_slice(&[1, 0, 1, 2]);
    let token = |bytes: &[u8]| Diagnostics::decode(bytes).unwrap().token();
    assert_eq!(token(&[1, 1, 0]), None);
    let legacy = token(&raw).unwrap();
    raw[1] = 1;
    raw.extend([0xde, 0xad]);
    assert_eq!(token(&raw).unwrap(), legacy);
    raw[12] = 1;
    assert_ne!(token(&raw).unwrap(), legacy);
    raw[4..12].copy_from_slice(&[0xab; 8]);
    assert_eq!(token(&raw).unwrap(), "abababababababab");
    raw[5] = 0;
    assert_eq!(token(&raw).unwrap(), "ab00abababababab");
}

#[test]
fn diagnostics_keep_their_meaning() {
    use diagnostics::*;
    for (_, uuid) in values("diagnostics.json", "uuid") {
        assert_eq!(uuid, CHAR_DIAGNOSTICS_UUID);
    }
    for case in cases("diagnostics.json", "diagnostics") {
        let mut raw = case.bytes;
        let d = Diagnostics::decode(&raw).unwrap();
        assert_eq!(diagnostics_value(&d), case.value);
        assert!(d.encode(&mut [0; MAX_DIAGNOSTICS_LEN]).starts_with(&raw));
        for len in 0..raw.len() {
            assert!(Diagnostics::decode(&raw[..len]).is_none());
        }
        raw[1] |= 0x80;
        raw.extend([0xaa; 4]);
        assert_eq!(Diagnostics::decode(&raw), Some(d));
        raw[0] = 2;
        assert!(Diagnostics::decode(&raw).is_none());
    }
    let mut invalid = [1; MAX_DIAGNOSTICS_LEN];
    for (kind, streak, count) in [(4, 1, 1), (1, 0, 1), (1, 1, 21)] {
        invalid[2] = kind;
        invalid[3] = streak;
        invalid[52] = count;
        assert!(Diagnostics::decode(&invalid).is_none());
    }
}
