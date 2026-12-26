//! ESP32-C3-MINI-1-N4 ELF memory footprint & flash partition budget auditor.
//!
//! Runs `llvm-size -A` on a compiled `riscv32imc-unknown-none-elf`
//! binary and verifies:
//! 1. `.flash.appdesc` ESP-IDF application descriptor exists (256 bytes)
//! 2. Flash code + rodata fits comfortably in our 3.875 MiB `factory` partition (`0x3E0000`)
//! 3. IRAM + static DRAM + reclaimed heap leaves >= 64 KiB free stack/headroom in 400 KiB SRAM

use std::path::Path;
use std::process::Command;
use std::time::Instant;

use serde_json::json;

use crate::build_id;
use crate::report::{TestCaseResult, TestReport};

/// `factory` app partition size from `firmware/bulb-fw-esp32c3/partitions.csv` (3.875 MiB).
const FACTORY_PARTITION_BYTES: u64 = 0x3E_0000;
/// Maximum allowed flash utilization (80% leaves generous room for future features).
const MAX_FLASH_BYTES: u64 = (FACTORY_PARTITION_BYTES * 80) / 100;
/// Minimum free stack/RAM headroom required for Embassy + BLE tasks.
const MIN_STACK_HEADROOM_BYTES: u64 = 64 * 1024;

fn rustc_host_triple() -> Option<String> {
    let out = Command::new("rustc").arg("-vV").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .find_map(|line| line.strip_prefix("host:").map(|s| s.trim().to_string()))
}

pub fn find_llvm_size() -> Result<String, String> {
    if let Ok(path) = std::env::var("LLVM_SIZE") {
        return Ok(path);
    }
    if let (Ok(out), Some(host)) = (
        Command::new("rustc").args(["--print", "sysroot"]).output(),
        rustc_host_triple(),
    ) {
        if out.status.success() {
            let sysroot_raw = String::from_utf8_lossy(&out.stdout);
            let sysroot = sysroot_raw.trim();
            let bin_name = if cfg!(windows) {
                "llvm-size.exe"
            } else {
                "llvm-size"
            };
            let candidate = Path::new(sysroot)
                .join("lib")
                .join("rustlib")
                .join(&host)
                .join("bin")
                .join(bin_name);
            if candidate.exists() {
                return Ok(candidate.to_string_lossy().into_owned());
            }
        }
    }
    Ok("llvm-size".into())
}

/// Section sizes in bytes.
#[derive(Default)]
struct Sections {
    appdesc: u64,
    text: u64,
    rodata: u64,
    rwtext: u64,
    data: u64,
    iram: u64,
    dram_static: u64,
    dram_reclaimed: u64,
    stack_free: u64,
}

/// RAM taken by code and static data in bytes, which the stack cannot use.
pub fn static_ram_bytes(elf_path: &Path) -> Result<u64, String> {
    let sections = read_sections(elf_path)?;
    Ok(sections.iram + sections.dram_static)
}

fn read_sections(elf_path: &Path) -> Result<Sections, String> {
    if !elf_path.exists() {
        return Err(format!("ELF file not found: {}", elf_path.display()));
    }
    let llvm_size = find_llvm_size()?;
    let out = Command::new(&llvm_size)
        .args(["-A", elf_path.to_str().ok_or("invalid path")?])
        .output()
        .map_err(|e| format!("failed to run {llvm_size}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "llvm-size failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut sections = Sections::default();

    for line in stdout.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 2 {
            continue;
        }
        let Ok(sz) = cols[1].parse::<u64>() else {
            continue;
        };
        let sec = cols[0];
        match sec {
            ".flash.appdesc" => sections.appdesc += sz,
            ".text" => sections.text += sz,
            s if s.starts_with(".rodata") => sections.rodata += sz,
            ".trap" => {
                sections.iram += sz;
                sections.rwtext += sz;
            }
            s if s.starts_with(".rwtext") => {
                sections.iram += sz;
                sections.rwtext += sz;
            }
            s if s.starts_with(".data") => {
                sections.dram_static += sz;
                sections.data += sz;
            }
            s if s == ".bss"
                || s == ".uninit"
                || s == ".noinit"
                || s.starts_with(".uninit.")
                || s.starts_with(".noinit.") =>
            {
                sections.dram_static += sz;
            }
            ".dram2_uninit" => sections.dram_reclaimed += sz,
            ".stack" => sections.stack_free += sz,
            _ => {}
        }
    }
    Ok(sections)
}

pub fn run_elf_audit(elf_path: &Path) -> Result<TestReport, String> {
    let t0 = Instant::now();
    let Sections {
        appdesc,
        text,
        rodata,
        rwtext,
        data,
        iram,
        dram_static,
        dram_reclaimed,
        stack_free,
    } = read_sections(elf_path)?;

    let flash_total = appdesc + text + rodata + rwtext + data;
    let flash_pct = (flash_total as f64 / FACTORY_PARTITION_BYTES as f64) * 100.0;
    let dur = t0.elapsed().as_millis() as u64;

    let cases = vec![
        TestCaseResult {
            id: "ELF-01".into(),
            name: "ESP-IDF app descriptor (.flash.appdesc)".into(),
            passed: appdesc == 256,
            duration_ms: dur,
            detail: format!(".flash.appdesc = {appdesc} bytes (expected 256)"),
            metrics: Some(json!({"appdesc_bytes": appdesc})),
        },
        TestCaseResult {
            id: "ELF-02".into(),
            name: "Flash partition budget (< 80% of 3.875 MiB)".into(),
            passed: flash_total > 0 && flash_total <= MAX_FLASH_BYTES,
            duration_ms: dur,
            detail: format!(
                "{flash_total} B (.text={text} B, .rodata={rodata} B, .rwtext={rwtext} B, .data={data} B) = {flash_pct:.2}% of factory partition"
            ),
            metrics: Some(json!({
                "flash_total_bytes": flash_total,
                "text_bytes": text,
                "rodata_bytes": rodata,
                "rwtext_bytes": rwtext,
                "data_bytes": data,
                "partition_pct": (flash_pct * 100.0).round() / 100.0
            })),
        },
        TestCaseResult {
            id: "ELF-03".into(),
            name: "ESP32-C3 400 KiB SRAM & stack headroom".into(),
            passed: stack_free >= MIN_STACK_HEADROOM_BYTES,
            duration_ms: dur,
            detail: format!(
                "IRAM={iram} B, static DRAM={dram_static} B, reclaimed heap={dram_reclaimed} B, free stack={stack_free} B (>= {MIN_STACK_HEADROOM_BYTES} B)"
            ),
            metrics: Some(json!({
                "iram_bytes": iram,
                "dram_static_bytes": dram_static,
                "dram_reclaimed_bytes": dram_reclaimed,
                "stack_headroom_bytes": stack_free
            })),
        },
    ];

    Ok(TestReport::from_cases(
        "ESP32-C3 ELF Memory Audit",
        elf_path.display().to_string(),
        cases,
    )
    .with_build_id(Some(build_id::of_elf(elf_path)?)))
}
