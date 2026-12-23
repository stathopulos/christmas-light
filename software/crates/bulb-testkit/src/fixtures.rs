//! What earlier versions of the software wrote. `fixtures/README.md` has the rules.

use std::env;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use bulb_core::text_cmd::bytes_to_hex;
use bulb_core::{
    CustomPattern, CustomStop, DailySchedule, PaintMotion, PresetSlot, Rgbw, SleepConfig,
    TransitionMode,
};
use serde::Serialize;
use serde_json::Value;

use crate::strategies;

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures");
/// Erased flash is all ones. Longer runs of it are written as `ff*<count>`.
const LONG_RUN: usize = 8;

/// Bytes from an earlier version and the values that it meant by them.
pub struct Case {
    pub name: String,
    pub bytes: Vec<u8>,
    pub value: Value,
}

/// What each version wrote to `file`, with a name for it.
pub fn files(file: &str) -> Vec<(String, Value)> {
    let mut found = Vec::new();
    for version in fs::read_dir(DIR).unwrap() {
        let name = format!("{}/{file}", version.unwrap().file_name().display());
        if let Ok(text) = fs::read_to_string(Path::new(DIR).join(&name)) {
            found.push((name, serde_json::from_str(&text).unwrap()));
        }
    }
    assert!(!found.is_empty(), "no {DIR}/*/{file}");
    found
}

/// The entries of the list `key` in each `file`.
pub fn values(file: &str, key: &str) -> Vec<(String, Value)> {
    let mut found = Vec::new();
    for (name, mut json) in files(file) {
        if let Value::Array(list) = json[key].take() {
            let entry = |(i, value)| (format!("{name} {key}[{i}]"), value);
            found.extend((0..).zip(list).map(entry));
        }
    }
    assert!(!found.is_empty(), "no {key} in {DIR}/*/{file}");
    found
}

pub fn cases(file: &str, key: &str) -> Vec<Case> {
    let case = |(name, mut entry): (String, Value)| Case {
        name: match entry["about"].as_str() {
            Some(about) => format!("{name}, {about}"),
            None => name,
        },
        bytes: from_hex(entry["hex"].as_str().unwrap()),
        value: entry["value"].take(),
    };
    values(file, key).into_iter().map(case).collect()
}

fn from_hex(text: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    for word in text.split_whitespace() {
        if let Some(count) = word.strip_prefix("ff*") {
            bytes.resize(bytes.len() + count.parse::<usize>().unwrap(), 0xFF);
        } else {
            let pairs = (0..word.len()).step_by(2);
            bytes.extend(pairs.map(|i| u8::from_str_radix(&word[i..i + 2], 16).unwrap()));
        }
    }
    bytes
}

fn to_hex(bytes: &[u8]) -> String {
    let mut words = vec![];
    for run in bytes.chunk_by(|a, b| a == b) {
        if run[0] == 0xFF && run.len() >= LONG_RUN {
            words.push(format!("ff*{}", run.len()));
            words.push(String::new());
        } else {
            match words.last_mut() {
                Some(word) => word.push_str(&bytes_to_hex(run)),
                None => words.push(bytes_to_hex(run)),
            }
        }
    }
    words.join(" ").trim_end().to_string()
}

/// Everything this version gets wrong, so that one run shows the whole effect of a change.
#[derive(Default)]
pub struct Report(Vec<String>);

impl Report {
    pub fn fail(&mut self, name: &str, problem: impl std::fmt::Display) {
        self.0.push(format!("{name}\n    {problem}"));
    }

    /// Everything in `old` must still be in `new`. Later versions may add fields to an object and
    /// entries to the end of a list.
    pub fn compare(&mut self, name: &str, old: &Value, new: &Value) {
        let mut changes = Vec::new();
        compare("", old, new, &mut changes);
        if !changes.is_empty() {
            self.fail(name, changes.join("\n    "));
        }
    }

    pub fn finish(self) {
        assert!(
            self.0.is_empty(),
            "bulbs, apps or saved data from an earlier version no longer work:\n\n{}\n\n\
             Don't edit the fixture. See software/crates/bulb-testkit/fixtures/README.md\n",
            self.0.join("\n")
        );
    }
}

fn compare(path: &str, old: &Value, new: &Value, changes: &mut Vec<String>) {
    let mut entry = |key: &str, old: &Value, new: Option<&Value>| {
        let path = format!("{path}{}{key}", if path.is_empty() { "" } else { "." });
        match new {
            Some(new) => compare(&path, old, new, changes),
            // Leaving out a null is the same to every reader.
            None if old.is_null() => {}
            None => changes.push(format!("{path} is gone, was {old}")),
        }
    };
    match (old, new) {
        (Value::Object(old), Value::Object(new)) => {
            for (key, value) in old {
                entry(key, value, new.get(key));
            }
        }
        (Value::Array(old), Value::Array(new)) => {
            for (i, value) in old.iter().enumerate() {
                entry(&i.to_string(), value, new.get(i));
            }
        }
        _ if old != new => changes.push(format!("{path} was {old}, now {new}")),
        _ => {}
    }
}

/// The same message as a later version might send it, with a new field in every object.
pub fn with_new_fields(message: &Value) -> String {
    message.to_string().replace('{', r#"{"added_later":[1],"#)
}

/// Values to record. No two bytes in a color or setting are equal, so that they can't trade places
/// unnoticed.
pub fn color(seed: u8) -> Rgbw {
    Rgbw::new(seed, seed + 1, seed + 2, seed + 3)
}

pub fn sequence(len: u8, transition: TransitionMode) -> CustomPattern {
    let stop = |i| CustomStop {
        color: color(0x10 * (i + 1)),
        duration_ds: 0x0104 + u16::from(i),
    };
    let stops: Vec<_> = (0..len).map(stop).collect();
    strategies::sequence(&stops, transition, 0xA0 + len)
}

pub fn paint(motion: PaintMotion) -> CustomPattern {
    CustomPattern::Paint3x3 {
        leds: std::array::from_fn(|i| color(0x10 * i as u8 + 4)),
        motion,
        speed: 0xB0 + motion as u8,
    }
}

pub fn sleep(schedule: bool, wake_on_button: bool) -> SleepConfig {
    SleepConfig {
        timer_mins: 0x0102,
        fade_out_secs: 0x0203,
        schedule: DailySchedule {
            enabled: schedule,
            on_minute: 0x0304,
            off_minute: 0x0405,
        },
        low_battery_mv: 0x0C06,
        wake_on_button,
        ble_wake_interval_secs: 0x0607,
    }
}

/// One line of a new fixture. Leaves out sequence stops and presets that aren't in use.
pub fn entry(about: Option<&str>, bytes: &[u8], value: &impl Serialize) -> String {
    let value = to_json(value)
        .replace(&format!(",{}", to_json(&CustomStop::default())), "")
        .replace(&to_json(&PresetSlot::default()), r#"{"occupied":false}"#);
    let about = about.map_or(String::new(), |about| format!(r#""about": "{about}", "#));
    format!(r#"{{{about}"hex": "{}", "value": {value}}}"#, to_hex(bytes))
}

fn to_json(value: &impl Serialize) -> String {
    serde_json::to_string(value).unwrap()
}

/// Write a new fixture for the commit named in `CAPTURE`. Never replaces one.
pub fn save(file: &str, lists: &[(&str, Vec<String>)]) {
    let commit = env::var("CAPTURE").expect("set CAPTURE to the commit that you are capturing");
    let dir = Path::new(DIR).join(commit);
    fs::create_dir_all(&dir).unwrap();
    let lists = lists
        .iter()
        .map(|(key, list)| format!("  \"{key}\": [\n    {}\n  ]", list.join(",\n    ")));
    let text = format!("{{\n{}\n}}\n", lists.collect::<Vec<_>>().join(",\n"));
    let mut out = File::create_new(dir.join(file)).expect("an existing fixture must not change");
    out.write_all(text.as_bytes()).unwrap();
}
