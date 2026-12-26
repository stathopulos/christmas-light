//! Also runs as a standalone integration test at 977156c, before event IDs.

use std::fmt::Write;

use bulb_core::text_cmd::bytes_to_hex;
use bulb_fw_core::{CrashKind, CrashRecord, FirmwareApp, ResetReason};
use bulb_fw_sim::{VirtualNorFlash, VirtualPcbHal};
use bulb_testkit::fixtures::{cases, entry, save, Report};
use serde_json::{json, Value};

const OFFSET: usize = 2 * 4096;

fn value(record: &CrashRecord) -> Value {
    json!({
        "kind": record.kind.as_str(),
        "uptime_ms": record.uptime_ms,
        "in_a_row": record.in_a_row,
        "reported": record.reported,
        "build_id": bytes_to_hex(&record.build_id),
        "frames": record.frames(),
        "text": record.text.as_str(),
    })
}

pub fn boot(sector: &[u8]) -> FirmwareApp<VirtualPcbHal> {
    let mut flash = VirtualNorFlash::new(3);
    flash.raw_bytes_mut()[OFFSET..].copy_from_slice(sector);
    FirmwareApp::boot(VirtualPcbHal::new(flash), 0)
}

#[test]
fn crash_records_survive_an_update() {
    let mut report = Report::default();
    for case in cases("crash.json", "sectors") {
        let app = boot(&case.bytes);
        report.compare(
            &case.name,
            &case.value["record"],
            &json!(app.last_crash().map(value)),
        );
    }
    report.finish();
}

pub fn saved_sector(record: CrashRecord) -> Vec<u8> {
    let mut hal = VirtualPcbHal::new(VirtualNorFlash::new(3));
    hal.reset_reason = ResetReason::Crash;
    hal.rtc_crash = Some(record);
    let app = FirmwareApp::boot(hal, 0);
    app.hal().flash_ref().raw_bytes()[OFFSET..].to_vec()
}

#[test]
#[ignore = "records crash sectors, see bulb-testkit/fixtures/README.md"]
fn capture_crash() {
    let mut panic = CrashRecord::new(
        CrashKind::Panic,
        0x0102_0304_0506,
        std::array::from_fn(|i| i as u8),
    );
    panic.in_a_row = 4;
    panic.reported = true;
    panic.push_frame(0x4201_2346);
    panic.push_frame(0x4038_5678);
    panic
        .text
        .write_str("test.rs:42: temperature 23 °C")
        .unwrap();
    let records = [
        panic,
        CrashRecord::new(CrashKind::Exception, 123, [0xab; 32]),
        CrashRecord::new(CrashKind::Hang, 456, [0; 32]),
    ];
    let mut sectors = Vec::new();
    for record in records {
        let sector = saved_sector(record);
        let mut expected = json!({"record": value(&record)});
        // The original 296-byte record ends here. Older writers left the trailer erased.
        if sector[296..308] != [0xff; 12] {
            expected["event_id"] = json!(bytes_to_hex(&sector[296..304]));
        }
        sectors.push(entry(None, &sector, &expected));
    }
    save("crash.json", &[("sectors", sectors)]);
}
