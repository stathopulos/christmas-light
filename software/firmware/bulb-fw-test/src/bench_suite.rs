//! Firmware benchmarks that repeat exactly: instruction counts, stack, heap and image size.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use serde_json::json;

use crate::{
    elf_audit,
    qemu_suite::{QemuSession, BOOT_BANNER},
    report::{TestCaseResult, TestReport},
};

const BASELINE_FILE: &str = "bench-baseline.json";
/// New measurements, to review before they replace the baseline.
pub const CANDIDATE_FILE: &str = "bench-candidate.json";
const BASELINE: &str = include_str!("../../bench-baseline.json");
const IMAGE: &str = "image";
/// Count instructions instead of time, and skip through idle waits.
const ICOUNT: [&str; 2] = ["-icount", "shift=3,sleep=off"];

type Metrics = BTreeMap<String, u64>;
/// Metrics of each benchmark.
type Measurements = BTreeMap<String, Metrics>;

/// Highest value that passes without a new baseline.
fn limit(metric: &str, baseline: u64) -> u64 {
    match metric {
        "flash_bytes" | "ram_bytes" => baseline * 102 / 100,
        // One more saved register can be 10% of a shallow stack.
        "stack_bytes" => (baseline * 110 / 100).max(baseline + 256),
        _ => baseline * 103 / 100,
    }
}

fn parse_bench_output(output: &str) -> Result<Measurements, String> {
    output
        .lines()
        .filter_map(|line| line.trim().strip_prefix("BENCH "))
        .filter(|line| *line != "end")
        .map(|line| {
            let fields: Vec<_> = line.split(' ').collect();
            let [name, instructions, stack, heap] = fields[..] else {
                return Err(format!("malformed benchmark line {line:?}"));
            };
            let metrics = [
                ("instructions", instructions),
                ("stack_bytes", stack),
                ("heap_bytes", heap),
            ]
            .into_iter()
            .map(|(metric, value)| match value.parse() {
                Ok(value) => Ok((metric.to_string(), value)),
                Err(err) => Err(format!("{metric} in {line:?}: {err}")),
            })
            .collect::<Result<_, _>>()?;
            Ok((name.to_string(), metrics))
        })
        .collect()
}

/// Build the QEMU image from this checkout, so a local run cannot measure an old build.
pub fn build_qemu_image() -> Result<PathBuf, String> {
    let device = Path::new(env!("CARGO_MANIFEST_DIR")).join("../bulb-fw-esp32c3");
    let build =
        "build --locked --release --no-default-features --features qemu --target-dir target";
    let package = "save-image --chip esp32c3 --flash-size 4mb --partition-table partitions.csv \
                   --bootloader bootloader/bootloader.bin \
                   --merge target/riscv32imc-unknown-none-elf/release/bulb-fw-esp32c3 target/qemu.bin";
    for (program, args) in [("cargo", build), ("espflash", package)] {
        let status = Command::new(program)
            .args(args.split_whitespace())
            .current_dir(&device)
            .status()
            .map_err(|err| format!("{program} in {}: {err}", device.display()))?;
        if !status.success() {
            return Err(format!("{program} failed to build the QEMU image"));
        }
    }
    Ok(device.join("target/qemu.bin"))
}

/// Run the `bench` command of the QEMU image and size the production `firmware`, if given.
pub fn measure(
    qemu: &Path,
    qemu_image: &Path,
    firmware: Option<&Path>,
) -> Result<Measurements, String> {
    let mut session = QemuSession::spawn(qemu, qemu_image, "bench", &ICOUNT)?;
    session.read_until(BOOT_BANNER, Duration::from_secs(20))?;
    let output = session.exec_until("bench", "BENCH end", Duration::from_secs(60))?;
    let mut measured = parse_bench_output(&output)?;
    if let Some(firmware) = firmware {
        let app = firmware.join("app.bin");
        let flash = fs::metadata(&app)
            .map_err(|err| format!("{}: {err}", app.display()))?
            .len();
        let ram = elf_audit::static_ram_bytes(&firmware.join("firmware.elf"))?;
        let image = [("flash_bytes", flash), ("ram_bytes", ram)];
        measured.insert(
            IMAGE.into(),
            image.map(|(name, value)| (name.into(), value)).into(),
        );
    }
    Ok(measured)
}

/// Compare with the recorded baseline. Growth past the limit fails.
pub fn compare(measured: &Measurements) -> Result<TestReport, String> {
    let mut baseline: Measurements =
        serde_json::from_str(BASELINE).map_err(|err| format!("{BASELINE_FILE}: {err}"))?;
    if !measured.contains_key(IMAGE) {
        baseline.remove(IMAGE);
    }
    Ok(TestReport::from_cases(
        "Firmware Benchmarks",
        format!("firmware/{BASELINE_FILE}, explained in docs/benchmarks.md"),
        compare_with(&baseline, measured),
    ))
}

fn compare_with(baseline: &Measurements, measured: &Measurements) -> Vec<TestCaseResult> {
    let mut names: Vec<_> = baseline.keys().chain(measured.keys()).collect();
    names.sort();
    names.dedup();
    let none = Metrics::new();
    names
        .into_iter()
        .enumerate()
        .map(|(i, name)| {
            let old = baseline.get(name).unwrap_or(&none);
            let new = measured.get(name).unwrap_or(&none);
            let mut metrics: Vec<_> = old.keys().chain(new.keys()).collect();
            metrics.sort();
            metrics.dedup();
            let (passed, details): (Vec<_>, Vec<_>) = metrics
                .into_iter()
                .map(|metric| compare_metric(metric, old.get(metric), new.get(metric)))
                .unzip();
            TestCaseResult {
                id: format!("BENCH-{:02}", i + 1),
                name: name.clone(),
                passed: passed.into_iter().all(|ok| ok),
                duration_ms: 0,
                detail: details.join(", "),
                metrics: Some(json!({ "baseline": old, "measured": new })),
            }
        })
        .collect()
}

fn compare_metric(metric: &str, old: Option<&u64>, new: Option<&u64>) -> (bool, String) {
    match (old, new) {
        (Some(&old), Some(&new)) => {
            let limit = limit(metric, old);
            let mut detail = match (new as f64 / old as f64 - 1.0) * 100.0 {
                _ if new == old => format!("{metric} {new}"),
                percent if percent.is_finite() => {
                    format!("{metric} {new} ({percent:+.1}% from {old})")
                }
                _ => format!("{metric} {new} (was {old})"),
            };
            if new > limit {
                detail += &format!(" OVER THE LIMIT OF {limit}");
            }
            (new <= limit, detail)
        }
        (None, Some(new)) => (false, format!("{metric} {new} is not in {BASELINE_FILE}")),
        (_, None) => (false, format!("{metric} was not measured")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(instructions: u64, stack_bytes: u64, heap_bytes: u64) -> Measurements {
        parse_bench_output(&format!(
            "noise\r\nBENCH frame {instructions} {stack_bytes} {heap_bytes}\r\nBENCH end\r\n"
        ))
        .unwrap()
    }

    fn passes(old: &Measurements, new: &Measurements) -> bool {
        compare_with(old, new).iter().all(|case| case.passed)
    }

    #[test]
    fn growth_past_the_limit_fails() {
        let old = frame(1_000, 400, 0);
        assert!(passes(&old, &frame(1_030, 656, 0)));
        assert!(!passes(&old, &frame(1_031, 400, 0)));
        assert!(!passes(&old, &frame(1_000, 657, 0)));
        assert!(passes(&old, &frame(10, 10, 0)));
        // A frame that starts to allocate has no percentage to hide behind.
        assert!(!passes(&old, &frame(1_000, 400, 1)));
    }

    #[test]
    fn added_and_removed_benchmarks_need_a_new_baseline() {
        assert!(!passes(&Measurements::new(), &frame(1_000, 400, 0)));
        assert!(!passes(&frame(1_000, 400, 0), &Measurements::new()));
    }

    #[test]
    fn truncated_output_is_an_error() {
        assert!(parse_bench_output("BENCH frame 1000 40").is_err());
        assert!(parse_bench_output("BENCH frame 1000 40 x").is_err());
    }
}
