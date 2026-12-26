//! Installing this firmware over a later one, which saved light modes that this one can't play.

use bulb_core::hardware::{MAX_POWER_LIMIT_MA, MIN_POWER_LIMIT_MA};
use bulb_core::protocol::decode_mode;
use bulb_core::{Command, LightMode, PresetSlot, Rgbw, PRESET_COUNT};
use bulb_fw_core::storage::crc32;
use bulb_fw_core::{BoardHal, PersistedConfig, ResetReason, StorageManager, RECORD_SIZE};
use bulb_fw_sim::{VirtualBoard, VirtualNorFlash, VirtualPcbHal};
use bulb_testkit::newer::{newer_mode, NewerMode};
use bulb_testkit::strategies::*;
use proptest::array::uniform8;
use proptest::option;
use proptest::prelude::*;

/// Stands for the light mode of preset `i`, or of the bulb itself, until its bytes are replaced.
fn placeholder(i: usize) -> LightMode {
    let color = Rgbw::new(0xF0 + i as u8, 0x5A, 0xA5, 0xC3);
    LightMode::Solid { color }
}

/// The flash after a later version saved `config` with these modes, which it encodes as `newer`.
fn saved_by_newer(config: &PersistedConfig, newer: &[(LightMode, &NewerMode)]) -> VirtualNorFlash {
    let mut flash = VirtualNorFlash::new(4);
    let mut storage = StorageManager::new();
    storage.load(&mut flash).unwrap();
    // This one can still read these older records, but must not go back to them.
    for older in [&PersistedConfig::default(); 2] {
        storage.save(&mut flash, older).unwrap();
    }
    storage.save(&mut flash, config).unwrap();

    // The layout is described in storage.rs.
    let record = &mut flash.raw_bytes_mut()[2 * RECORD_SIZE..3 * RECORD_SIZE];
    let len = usize::from(u16::from_le_bytes([record[6], record[7]]));
    let mut payload = record[20..20 + len].to_vec();
    for (placeholder, mode) in newer {
        let LightMode::Solid { color } = placeholder else {
            unreachable!()
        };
        let old = [0, color.r, color.g, color.b, color.w];
        let at = payload.windows(5).position(|w| w == old).unwrap();
        payload.splice(at..at + 5, mode.bytes.iter().copied());
        if at < usize::from(payload[0]) {
            payload[0] = payload[0] - 5 + mode.bytes.len() as u8;
        }
    }
    record[6..8].copy_from_slice(&(payload.len() as u16).to_le_bytes());
    record[20..20 + payload.len()].copy_from_slice(&payload);
    let checksum = crc32(&record[..RECORD_SIZE - 4]).to_le_bytes();
    record[RECORD_SIZE - 4..].copy_from_slice(&checksum);
    flash
}

fn boot(flash: VirtualNorFlash) -> VirtualBoard {
    VirtualBoard::boot_with_hal(VirtualPcbHal::new(flash), 0)
}

fn slot_bytes(record: &[u8]) -> Vec<&[u8]> {
    let payload_len = usize::from(u16::from_le_bytes([record[6], record[7]]));
    let payload = &record[20..20 + payload_len];
    let mut pos = 1 + usize::from(payload[0]);
    let mut slots = Vec::with_capacity(PRESET_COUNT);
    for _ in 0..PRESET_COUNT {
        let start = pos;
        let occupied = payload[pos] != 0;
        pos += 1;
        if occupied {
            pos += 1; // brightness
            let (_, len) = decode_mode(&payload[pos..]).unwrap();
            pos += len;
        }
        slots.push(&payload[start..pos]);
    }
    slots
}

proptest! {
    #![proptest_config(bulb_testkit::slow_config())]

    #[test]
    fn newer_modes_cost_no_other_setting(
        state in state(), presets in presets(),
        playing in option::of(newer_mode()), saved in uniform8(option::of(newer_mode())),
    ) {
        let mut config = PersistedConfig { state, presets, ..PersistedConfig::default() };
        config.state.sleep.low_battery_mv = 0;
        config.adc_gain_permille = 1037;
        let mut newer = Vec::new();
        if let Some(mode) = &playing {
            config.state.mode = placeholder(PRESET_COUNT);
            newer.push((config.state.mode, mode));
        }
        for (i, mode) in saved.iter().enumerate() {
            if let Some(mode) = mode {
                let brightness = 70 + i as u8;
                let slot = PresetSlot { occupied: true, mode: placeholder(i), brightness };
                config.presets[i] = slot;
                newer.push((slot.mode, mode));
            }
        }
        let mut board = boot(saved_by_newer(&config, &newer));

        // It can't play the newer mode, so it falls back to one that it can.
        let mut expected = config.state;
        expected.power_limit_ma = expected.power_limit_ma.clamp(MIN_POWER_LIMIT_MA, MAX_POWER_LIMIT_MA);
        if playing.is_some() {
            expected.mode = LightMode::default();
            expected.active_preset = None;
        }
        prop_assert_eq!(board.read_ble_state(), Ok(expected));
        prop_assert!(board.console_cmd("hw adc").1.contains("1037"));

        // A preset that it can't play acts as an empty one.
        for (i, slot) in config.presets.iter().enumerate() {
            let shown = &board.app.presets()[i];
            if saved[i].is_none() {
                prop_assert_eq!(shown, slot);
                continue;
            }
            prop_assert!(!shown.occupied);
            board.send_ble_command(&Command::RecallPreset { slot: i as u8 }).unwrap();
            prop_assert_eq!(board.read_ble_state(), Ok(expected));
        }

        // Saving writes it back, for when the later version returns, through both flash sectors.
        // Replacing it is still possible.
        let replaced = 3;
        board.send_ble_command(&Command::SavePreset { slot: replaced as u8 }).unwrap();
        for brightness in 40..=52 {
            board.send_ble_command(&Command::SetBrightness { brightness }).unwrap();
            prop_assert!(board.console_cmd("hw flash save").0);
            if brightness > 49 {
                board = board.reboot(ResetReason::PowerOn);
            }
            let flash = board.app.hal().flash_ref().raw_bytes();
            let slots = slot_bytes(newest_record(flash));
            for (i, mode) in saved.iter().enumerate() {
                if let Some(mode) = mode {
                    let want = [&[1, 70 + i as u8], &mode.bytes[..]].concat();
                    prop_assert_eq!(slots[i] == want.as_slice(), i != replaced, "preset {}", i + 1);
                }
            }
        }
        expected.brightness = 52;
        expected.active_preset = Some(replaced as u8);
        prop_assert_eq!(board.read_ble_state(), Ok(expected));
        prop_assert!(board.app.presets()[replaced].occupied);

        // Erasing the flash ends that and clears stale unknown markers, so verify still passes.
        prop_assert!(board.console_cmd("hw flash erase").0);
        prop_assert!(board.console_cmd("hw flash verify").0);
        board = board.reboot(ResetReason::PowerOn);
        prop_assert_eq!(board.read_ble_state(), Ok(expected));
        for (i, slot) in board.app.presets().iter().enumerate() {
            if saved[i].is_some() && i != replaced {
                prop_assert_eq!(*slot, PresetSlot::default());
            }
        }
    }
}

/// The record that the bulb would start from.
fn newest_record(flash: &[u8]) -> &[u8] {
    let records = flash.chunks(RECORD_SIZE).filter(|r| r[0] != 0xFF);
    records
        .max_by_key(|r| u32::from_le_bytes([r[8], r[9], r[10], r[11]]))
        .unwrap()
}

#[test]
fn corrupted_source_record_fails_save_instead_of_dropping_newer_preset() {
    let mode = NewerMode {
        bytes: vec![1, 9, 10, 20, 1, 2, 3, 4, 5, 6, 7, 8],
        json: String::new(),
    };
    let mut config = PersistedConfig::default();
    config.presets[0] = PresetSlot {
        occupied: true,
        mode: placeholder(0),
        brightness: 70,
    };
    let mut board = boot(saved_by_newer(&config, &[(config.presets[0].mode, &mode)]));

    // Flip a byte in the stored record's payload (pattern ID 9 -> 1) without updating its CRC.
    let raw = board.app.hal_mut().flash().raw_bytes_mut();
    let rec = &mut raw[2 * RECORD_SIZE..3 * RECORD_SIZE];
    let pos = rec.windows(2).position(|w| w == [1, 9]).unwrap();
    rec[pos + 1] = 1;

    let (ok, _) = board.console_cmd("hw flash save");
    assert!(!ok, "saving with a corrupted source record must fail");
}
