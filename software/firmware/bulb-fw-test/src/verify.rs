//! Exercise the exact images passed by the caller. Compilation and packaging belong to Nix.

use std::{fs, path::Path};

use crate::{
    bench_suite, ble_suite, build_id, crash_suite, elf_audit, qemu_suite, report::TestReport,
    update_suite, virtual_suite,
};

type Result = std::result::Result<bool, Box<dyn std::error::Error>>;

fn record(dir: &Path, name: &str, report: TestReport) -> Result {
    report.print_table();
    report.write_outputs(
        Some(&dir.join(format!("{name}.json"))),
        Some(&dir.join(format!("{name}.md"))),
    )?;
    Ok(report.passed)
}

// Everything after the app, up to the settings, must still contain erased flash.
fn check_images(app: &[u8], merged: &[u8]) -> std::result::Result<(), &'static str> {
    if merged.len() != qemu_suite::QEMU_FLASH_SIZE_BYTES {
        return Err("merged.bin must be a complete 4 MiB flash image");
    }
    if app.len() > elf_audit::APP_SLOT_BYTES as usize {
        return Err("app.bin exceeds the first app slot");
    }
    let slots = &merged[0x10000..0x3f0000];
    if app.is_empty()
        || !slots
            .strip_prefix(app)
            .is_some_and(|padding| padding.iter().all(|&byte| byte == 0xff))
    {
        return Err("app.bin does not match the application in merged.bin");
    }
    Ok(())
}

/// Audit and boot the production image. Only the UART and peripheral tests use the QEMU build.
pub async fn run_verify(
    firmware: &Path,
    qemu_image: &Path,
    qemu_bin: Option<&Path>,
    reports: &Path,
) -> Result {
    let merged = firmware.join("merged.bin");
    let app = fs::read(firmware.join("app.bin"))?;
    check_images(&app, &fs::read(&merged)?)?;
    if build_id::in_app(&app)? != build_id::of_bundle(firmware)? {
        return Err("the build ID in app.bin is not the SHA-256 of firmware.elf".into());
    }
    let qemu = qemu_suite::find_esp_qemu(qemu_bin)?;
    let elf = elf_audit::run_elf_audit(&firmware.join("firmware.elf"))?;
    if !record(reports, "elf-audit", elf)?
        || !record(reports, "virtual-test", virtual_suite::run_virtual_tests())?
    {
        return Ok(false);
    }

    let server = bulb_fw_sim::spawn_ephemeral_sim_server().await?;
    let ble = ble_suite::run_ble_tests(None, Some(&server.ws_url()), 6).await?;
    drop(server);
    if !record(reports, "gatt-ws-test", ble)? {
        return Ok(false);
    }

    let report = qemu_suite::run_qemu_tests(&qemu, qemu_image, Some(firmware))?;
    if !record(reports, "qemu-test", report)? {
        return Ok(false);
    }
    let qemu_elf = qemu_image.with_file_name("firmware.elf");
    let report = crash_suite::run_crash_tests(&qemu, qemu_image, &qemu_elf);
    if !record(reports, "crash-test", report)? {
        return Ok(false);
    }
    let report = update_suite::run(&qemu, qemu_image, false).await?;
    if !record(reports, "update-test", report)? {
        return Ok(false);
    }
    run_benchmarks(Some(firmware), qemu_image, Some(&qemu), reports)
}

/// Compare the images with the recorded benchmarks and write both reports.
pub fn run_benchmarks(
    firmware: Option<&Path>,
    qemu_image: &Path,
    qemu_bin: Option<&Path>,
    reports: &Path,
) -> Result {
    let qemu = qemu_suite::find_esp_qemu(qemu_bin)?;
    let measured = bench_suite::measure(&qemu, qemu_image, firmware)?;
    let passed = record(reports, "benchmarks", bench_suite::compare(&measured)?)?;
    let path = reports.join(bench_suite::CANDIDATE_FILE);
    fs::write(&path, serde_json::to_string_pretty(&measured)? + "\n")?;
    println!("Wrote measurements: {}", path.display());
    Ok(passed)
}

#[test]
fn reject_mixed_or_incomplete_images_before_emulation() {
    let mut flash = vec![0xff; qemu_suite::QEMU_FLASH_SIZE_BYTES];
    flash[0x10000..0x10003].copy_from_slice(b"app");
    assert!(check_images(b"app", &flash).is_ok());
    assert!(check_images(b"old", &flash).is_err());
    assert!(check_images(b"ap", &flash).is_err());
    assert!(check_images(b"", &flash).is_err());
    assert!(check_images(b"app", &flash[..0x10003]).is_err());

    let end = 0x10000 + elf_audit::APP_SLOT_BYTES as usize;
    assert!(check_images(&flash[0x10000..end], &flash).is_ok());
    assert!(check_images(&flash[0x10000..=end], &flash).is_err());
}
