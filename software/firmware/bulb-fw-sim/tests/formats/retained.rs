use bulb_core::text_cmd::bytes_to_hex;
use bulb_fw_core::{
    clock::{ClockNote, KeptClock},
    crc32,
    update::{
        owner::{self, OwnerState},
        UpdateArea::Owner,
    },
};
use bulb_fw_sim::{Tear, VirtualUpdateFlash};
use bulb_testkit::fixtures::{cases, entry, save, Report};
use serde_json::{json, Value};

// The three RTC words followed by the separate checksum register.
fn clock_bytes(note: ClockNote) -> Vec<u8> {
    note.memory
        .into_iter()
        .chain([note.checksum])
        .flat_map(u32::to_le_bytes)
        .collect()
}

const TICKS: u64 = 0x1234_ffff_ff00;
const PERIOD: u32 = 8 << 19; // 8 microseconds per tick

#[test]
fn clock_notes_survive_an_update() {
    let mut report = Report::default();
    for case in cases("clock.json", "notes") {
        let words: &[[u8; 4]; 4] = case.bytes.as_chunks().0.try_into().unwrap();
        let [time, low, high, checksum] = words.map(u32::from_le_bytes);
        let mut note = ClockNote {
            memory: [time, low, high],
            checksum,
        };
        // Cross the low word boundary during the restart.
        let (clock, elapsed) = note.read(TICKS + 125_000, PERIOD).expect(&case.name);
        assert_eq!(elapsed, 1000);
        report.compare(
            &case.name,
            &case.value,
            &json!({"ms_of_day": clock.ms_of_day, "lit": clock.lit, "ticks": TICKS}),
        );
        assert_eq!(clock_bytes(ClockNote::new(clock, TICKS)), case.bytes);

        note.checksum ^= 1;
        assert_eq!(note.read(TICKS, PERIOD), None);
        note.memory[2] ^= 1 << 16;
        note.checksum = crc32(note.memory.map(u32::to_le_bytes).as_flattened());
        assert_eq!(note.read(TICKS, PERIOD), None);
    }
    report.finish();
}

fn owner_value(state: OwnerState) -> Value {
    match state {
        OwnerState::Key(key) => json!({"public_key": bytes_to_hex(&key)}),
        OwnerState::None => json!({"public_key": null}),
        OwnerState::Damaged => json!("damaged"),
    }
}

#[test]
fn owner_survives_an_update() {
    let mut report = Report::default();
    for case in cases("owner.json", "partitions") {
        let mut flash = VirtualUpdateFlash::default();
        flash.raw_mut(Owner).copy_from_slice(&case.bytes);
        report.compare(
            &case.name,
            &case.value,
            &owner_value(owner::load(&mut flash)),
        );

        // After recovery only the winning record should remain, even for a release.
        let sector = flash
            .raw_mut(Owner)
            .as_chunks_mut::<4096>()
            .0
            .iter_mut()
            .find(|s| s[0] != 0xff)
            .unwrap();
        sector[6] = 1; // reserved, even with a matching checksum
        let sum = crc32(&sector[..44]);
        sector[44..48].copy_from_slice(&sum.to_le_bytes());
        assert_eq!(
            owner::load(&mut flash),
            OwnerState::Damaged,
            "{}",
            case.name
        );
    }
    report.finish();
}

#[test]
#[ignore = "records clock and owner fixtures, see bulb-testkit/fixtures/README.md"]
fn capture_retained() {
    let mut notes = Vec::new();
    for (ms_of_day, lit) in [(86_399_987, true), (123_456, false)] {
        let clock = KeptClock {
            ms_of_day,
            lit,
            asleep: false,
        };
        let note = ClockNote::new(clock, TICKS);
        notes.push(entry(
            None,
            &clock_bytes(note),
            &json!({ "ms_of_day": ms_of_day, "lit": lit, "ticks": TICKS }),
        ));
    }
    save("clock.json", &[("notes", notes)]);

    // Public Edwards25519 base point. No signing material or device identity.
    let mut key = [0x66; 32];
    key[0] = 0x58;
    let mut flash = VirtualUpdateFlash::default();
    owner::store(&mut flash, Some(&key)).unwrap();
    let claimed = entry(
        Some("claimed"),
        flash.raw_mut(Owner),
        &owner_value(OwnerState::Key(key)),
    );
    let released = owner_value(OwnerState::None);
    let mut interrupted = flash.clone();
    interrupted.cut_power_after(2, Tear::Skipped);
    owner::store(&mut interrupted, None).unwrap_err();
    let both = entry(
        Some("released before erasing the old owner"),
        interrupted.raw_mut(Owner),
        &released,
    );
    owner::store(&mut flash, None).unwrap();
    let done = entry(Some("released"), flash.raw_mut(Owner), &released);
    save("owner.json", &[("partitions", vec![claimed, both, done])]);
}
