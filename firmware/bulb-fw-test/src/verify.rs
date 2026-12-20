//! Typed, testable Rust firmware verification pipeline (`bulb-fw-test verify`).
//!
//! Replaces brittle shell scripts with a structured verification runner covering:
//! 1. Rust formatting (`cargo fmt --all -- --check`) on host & ESP32-C3 crates
//! 2. `bulb-fw-core` `no_std` feature matrix (host + `riscv32imc-unknown-none-elf`)
//! 3. Clippy (`-D warnings`) on host workspace, production ESP32-C3, and QEMU ESP32-C3 builds
//! 4. Unit, simulated board, NOR crash-recovery, GATT, and 24-hour simulated runs
//! 5. Release ESP32-C3 ELF builds + `espflash save-image` packaging (production + QEMU)
//! 6. In-process 12-case Virtual Rev A PCB Tests + 3-case ESP32-C3 ELF Memory Audit
//! 7. In-process 4-case live WebSocket BLE/GATT test against an ephemeral `FirmwareSimServer`
//! 8. Espressif open-source QEMU (`qemu-system-riscv32 -M esp32c3`) emulation test

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{ble_suite, elf_audit, qemu_suite, virtual_suite};

/// Resolved filesystem layout of the `firmware/` tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirmwarePaths {
    pub firmware_dir: PathBuf,
    pub esp_dir: PathBuf,
    pub partitions_csv: PathBuf,
    pub prod_elf: PathBuf,
    pub prod_merged_bin: PathBuf,
    pub prod_app_bin: PathBuf,
    pub qemu_merged_bin: PathBuf,
    pub report_dir: PathBuf,
}

impl FirmwarePaths {
    /// Resolve paths from an explicit `firmware/` directory or auto-detect from CWD / crate root.
    pub fn discover(
        explicit_firmware_dir: Option<&Path>,
        explicit_report_dir: Option<&Path>,
    ) -> Result<Self, String> {
        let firmware_dir = match explicit_firmware_dir {
            Some(p) => p.to_path_buf(),
            None => detect_firmware_dir()?,
        };
        let esp_dir = firmware_dir.join("bulb-fw-esp32c3");
        let release_dir = esp_dir
            .join("target")
            .join("riscv32imc-unknown-none-elf")
            .join("release");
        let report_dir = explicit_report_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| firmware_dir.join("test-reports"));

        Ok(Self {
            partitions_csv: esp_dir.join("partitions.csv"),
            prod_elf: release_dir.join("bulb-fw-esp32c3"),
            prod_merged_bin: release_dir.join("bulb-fw-esp32c3-merged.bin"),
            prod_app_bin: release_dir.join("bulb-fw-esp32c3-app.bin"),
            qemu_merged_bin: release_dir.join("bulb-fw-esp32c3-qemu-merged.bin"),
            firmware_dir,
            esp_dir,
            report_dir,
        })
    }
}

fn detect_firmware_dir() -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.clone());
        candidates.push(cwd.join("firmware"));
    }
    if let Some(manifest_parent) = Path::new(env!("CARGO_MANIFEST_DIR")).parent() {
        candidates.push(manifest_parent.to_path_buf());
    }
    for dir in candidates {
        if dir.join("bulb-fw-core/Cargo.toml").is_file()
            && dir.join("bulb-fw-esp32c3/Cargo.toml").is_file()
        {
            return Ok(dir);
        }
    }
    Err("could not locate `firmware/` directory; pass `--firmware-dir <path>`".into())
}

/// Configuration options for `bulb-fw-test verify`.
#[derive(Debug, Clone)]
pub struct VerifyOptions {
    pub firmware_dir: Option<PathBuf>,
    pub report_dir: Option<PathBuf>,
    pub qemu_bin: Option<PathBuf>,
    pub require_qemu: bool,
    pub skip_qemu: bool,
}

/// A single external build/check invocation in the verification plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandStep {
    pub stage: &'static str,
    pub cwd: PathBuf,
    pub program: String,
    pub args: Vec<String>,
}

impl CommandStep {
    fn new(stage: &'static str, cwd: &Path, program: &str, args: &[&str]) -> Self {
        Self {
            stage,
            cwd: cwd.to_path_buf(),
            program: program.to_string(),
            args: args.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    fn execute(&self) -> Result<(), String> {
        let status = Command::new(&self.program)
            .args(&self.args)
            .current_dir(&self.cwd)
            .status()
            .map_err(|e| format!("failed to launch `{}`: {e}", self.program))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!(
                "step `{}` failed (`{} {}` exited with {status})",
                self.stage,
                self.program,
                self.args.join(" ")
            ))
        }
    }
}

/// Build the ordered list of Cargo + `espflash` verification steps.
///
/// Crucially, when building both the QEMU image and the production hardware image, the QEMU
/// image is built and packaged FIRST and the production build runs SECOND so `prod_elf` on disk
/// is always the unmodified production hardware binary for `elf-audit` and release artifacts.
pub fn build_verify_steps(
    paths: &FirmwarePaths,
    has_espflash: bool,
    build_qemu_image: bool,
) -> Vec<CommandStep> {
    let fw = &paths.firmware_dir;
    let esp = &paths.esp_dir;
    let prod_elf = paths.prod_elf.to_string_lossy().into_owned();
    let prod_merged = paths.prod_merged_bin.to_string_lossy().into_owned();
    let prod_app = paths.prod_app_bin.to_string_lossy().into_owned();
    let qemu_merged = paths.qemu_merged_bin.to_string_lossy().into_owned();

    let mut steps = vec![
        // 1. Formatting
        CommandStep::new("fmt-host", fw, "cargo", &["fmt", "--all", "--", "--check"]),
        CommandStep::new(
            "fmt-esp32c3",
            esp,
            "cargo",
            &["fmt", "--all", "--", "--check"],
        ),
        // 2. bulb-fw-core no_std feature matrix
        CommandStep::new(
            "nostd-host",
            fw,
            "cargo",
            &["check", "-p", "bulb-fw-core", "--no-default-features"],
        ),
        CommandStep::new(
            "nostd-host-alloc",
            fw,
            "cargo",
            &[
                "check",
                "-p",
                "bulb-fw-core",
                "--no-default-features",
                "--features",
                "alloc",
            ],
        ),
        CommandStep::new(
            "nostd-riscv32",
            fw,
            "cargo",
            &[
                "check",
                "-p",
                "bulb-fw-core",
                "--no-default-features",
                "--target",
                "riscv32imc-unknown-none-elf",
            ],
        ),
        CommandStep::new(
            "nostd-riscv32-alloc",
            fw,
            "cargo",
            &[
                "check",
                "-p",
                "bulb-fw-core",
                "--no-default-features",
                "--features",
                "alloc",
                "--target",
                "riscv32imc-unknown-none-elf",
            ],
        ),
        // 3. Clippy (-D warnings) across host workspace + production & QEMU ESP32-C3 builds
        CommandStep::new(
            "clippy-host",
            fw,
            "cargo",
            &[
                "clippy",
                "--workspace",
                "--all-targets",
                "--all-features",
                "--",
                "-D",
                "warnings",
            ],
        ),
        CommandStep::new(
            "clippy-esp32c3-qemu",
            esp,
            "cargo",
            &[
                "clippy",
                "--release",
                "--no-default-features",
                "--features",
                "qemu",
                "--",
                "-D",
                "warnings",
            ],
        ),
        CommandStep::new(
            "clippy-esp32c3-prod",
            esp,
            "cargo",
            &["clippy", "--release", "--", "-D", "warnings"],
        ),
        // 4. Host test suites
        CommandStep::new(
            "cargo-test",
            fw,
            "cargo",
            &["test", "--workspace", "--all-features"],
        ),
    ];

    // 5a. Build & package QEMU runtime image FIRST so production ELF overwrites `prod_elf` last.
    if build_qemu_image {
        steps.push(CommandStep::new(
            "build-esp32c3-qemu",
            esp,
            "cargo",
            &[
                "build",
                "--release",
                "--no-default-features",
                "--features",
                "qemu",
            ],
        ));
        if has_espflash {
            steps.push(CommandStep::new(
                "package-esp32c3-qemu",
                esp,
                "espflash",
                &[
                    "save-image",
                    "--chip",
                    "esp32c3",
                    "--partition-table",
                    "partitions.csv",
                    "--merge",
                    &prod_elf,
                    &qemu_merged,
                ],
            ));
        }
    }

    // 5b. Build & package production hardware ESP32-C3 image LAST.
    steps.push(CommandStep::new(
        "build-esp32c3-prod",
        esp,
        "cargo",
        &["build", "--release"],
    ));
    if has_espflash {
        steps.push(CommandStep::new(
            "package-esp32c3-prod-merged",
            esp,
            "espflash",
            &[
                "save-image",
                "--chip",
                "esp32c3",
                "--partition-table",
                "partitions.csv",
                "--merge",
                &prod_elf,
                &prod_merged,
            ],
        ));
        steps.push(CommandStep::new(
            "package-esp32c3-prod-app",
            esp,
            "espflash",
            &[
                "save-image",
                "--chip",
                "esp32c3",
                "--partition-table",
                "partitions.csv",
                &prod_elf,
                &prod_app,
            ],
        ));
    }

    steps
}

pub fn espflash_available() -> bool {
    Command::new("espflash")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Execute the full verification pipeline and write JSON/Markdown test reports.
pub async fn run_verify(opts: &VerifyOptions) -> Result<bool, Box<dyn std::error::Error>> {
    if opts.skip_qemu && opts.require_qemu {
        return Err("`--skip-qemu` and `--require-qemu` cannot be used together".into());
    }

    let paths = FirmwarePaths::discover(opts.firmware_dir.as_deref(), opts.report_dir.as_deref())?;
    fs::create_dir_all(&paths.report_dir)?;

    let has_espflash = espflash_available();
    let qemu_bin = if opts.skip_qemu {
        None
    } else {
        match qemu_suite::find_esp_qemu(opts.qemu_bin.as_deref()) {
            Ok(bin) => Some(bin),
            Err(err) if opts.require_qemu => return Err(err.into()),
            Err(_) => None,
        }
    };

    if qemu_bin.is_some() && !has_espflash {
        return Err(
            "Espressif QEMU verification requires `espflash` to package 4 MiB merged flash images"
                .into(),
        );
    }

    let steps = build_verify_steps(&paths, has_espflash, qemu_bin.is_some());
    let total_steps = steps.len() + 3 + usize::from(qemu_bin.is_some());
    let mut step_idx = 0usize;

    for step in &steps {
        step_idx += 1;
        println!(
            "==> [{step_idx}/{total_steps}] {}: {} {}",
            step.stage,
            step.program,
            step.args.join(" ")
        );
        step.execute()?;
    }

    if !has_espflash {
        println!("note: `espflash` not installed; skipped .bin image packaging");
    }

    // In-process 12-case Virtual Rev A PCB Tests
    step_idx += 1;
    println!("==> [{step_idx}/{total_steps}] Running 12-case Virtual Rev A PCB Tests");
    let virtual_report = virtual_suite::run_virtual_tests();
    virtual_report.print_table();
    virtual_report.write_outputs(
        Some(&paths.report_dir.join("virtual-test.json")),
        Some(&paths.report_dir.join("virtual-test.md")),
    )?;
    if !virtual_report.passed {
        return Ok(false);
    }

    // In-process 3-case ESP32-C3 ELF Memory Audit (on production ELF)
    step_idx += 1;
    println!("==> [{step_idx}/{total_steps}] Running ESP32-C3 ELF Memory Audit");
    let elf_report = elf_audit::run_elf_audit(&paths.prod_elf)?;
    elf_report.print_table();
    elf_report.write_outputs(
        Some(&paths.report_dir.join("elf-audit.json")),
        Some(&paths.report_dir.join("elf-audit.md")),
    )?;
    if !elf_report.passed {
        return Ok(false);
    }

    // In-process 4-case live WebSocket BLE/GATT Protocol test against an ephemeral server
    step_idx += 1;
    println!(
        "==> [{step_idx}/{total_steps}] Running live BLE/GATT Protocol test against in-process virtual firmware bridge"
    );
    let sim_server = bulb_fw_sim::spawn_ephemeral_sim_server().await?;
    let ws_url = sim_server.ws_url();
    let ble_report = ble_suite::run_ble_tests(None, Some(&ws_url), 6).await?;
    drop(sim_server);
    ble_report.print_table();
    ble_report.write_outputs(
        Some(&paths.report_dir.join("gatt-ws-test.json")),
        Some(&paths.report_dir.join("gatt-ws-test.md")),
    )?;
    if !ble_report.passed {
        return Ok(false);
    }

    // Espressif open-source QEMU (`qemu-system-riscv32 -M esp32c3`) emulation test
    if let Some(qemu) = &qemu_bin {
        step_idx += 1;
        println!(
            "==> [{step_idx}/{total_steps}] Running Espressif QEMU (esp32c3) Emulation test ({})",
            qemu.display()
        );
        let qemu_report =
            qemu_suite::run_qemu_tests(qemu, &paths.qemu_merged_bin, Some(&paths.prod_merged_bin))?;
        qemu_report.print_table();
        qemu_report.write_outputs(
            Some(&paths.report_dir.join("qemu-test.json")),
            Some(&paths.report_dir.join("qemu-test.md")),
        )?;
        if !qemu_report.passed {
            return Ok(false);
        }
    } else if !opts.skip_qemu {
        println!(
            "\nnote: Espressif QEMU (`qemu-system-riscv32 -M esp32c3`) not found on PATH; \
             install from https://github.com/espressif/qemu/releases and pass `--qemu-bin` or set `ESP_QEMU_BIN` \
             to include RV32IMC emulation test."
        );
    }

    println!("\nAll firmware verification checks PASSED.");
    println!("Reports written to: {}", paths.report_dir.display());
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_build_always_runs_after_qemu_build() {
        let paths =
            FirmwarePaths::discover(Some(Path::new("/tmp/fw")), Some(Path::new("/tmp/reports")))
                .unwrap();
        let steps = build_verify_steps(&paths, true, true);
        let stages: Vec<&str> = steps.iter().map(|s| s.stage).collect();

        let qemu_build_idx = stages
            .iter()
            .position(|&s| s == "build-esp32c3-qemu")
            .unwrap();
        let qemu_pkg_idx = stages
            .iter()
            .position(|&s| s == "package-esp32c3-qemu")
            .unwrap();
        let prod_build_idx = stages
            .iter()
            .position(|&s| s == "build-esp32c3-prod")
            .unwrap();
        let prod_pkg_idx = stages
            .iter()
            .position(|&s| s == "package-esp32c3-prod-merged")
            .unwrap();

        assert!(qemu_build_idx < qemu_pkg_idx);
        assert!(qemu_pkg_idx < prod_build_idx);
        assert!(prod_build_idx < prod_pkg_idx);
    }

    #[test]
    fn skips_espflash_and_qemu_packaging_steps_when_disabled() {
        let paths =
            FirmwarePaths::discover(Some(Path::new("/tmp/fw")), Some(Path::new("/tmp/reports")))
                .unwrap();
        let steps = build_verify_steps(&paths, false, false);
        assert!(steps.iter().all(|s| s.program == "cargo"));
        assert!(!steps.iter().any(|s| s.stage == "build-esp32c3-qemu"));
        assert!(steps.iter().any(|s| s.stage == "clippy-esp32c3-qemu"));
        assert!(steps.iter().any(|s| s.stage == "build-esp32c3-prod"));
    }

    #[tokio::test]
    async fn rejects_skip_qemu_and_require_qemu_together() {
        let err = run_verify(&VerifyOptions {
            firmware_dir: None,
            report_dir: None,
            qemu_bin: None,
            require_qemu: true,
            skip_qemu: true,
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("cannot be used together"));
    }
}
