//! Settings must survive losing power at any byte of any flash operation.

use bulb_fw_core::{
    FlashError, GaugeCheckpoint, NorFlash, PersistedConfig, SleepRetention, StorageManager,
    GAUGE_CHECKPOINT_BYTES, MIN_STORAGE_BYTES, RECORD_SIZE, SLEEP_RETENTION_BYTES,
};
use bulb_fw_sim::{FlashFault, VirtualNorFlash};
use bulb_testkit::strategies::*;
use proptest::collection::vec;
use proptest::prelude::*;

/// Storage must not care what the gauge saved.
fn checkpoint() -> impl Strategy<Value = Option<GaugeCheckpoint>> {
    let bytes = vec(any::<u8>(), GAUGE_CHECKPOINT_BYTES);
    proptest::option::of(bytes.prop_map(|b| GaugeCheckpoint(b.try_into().unwrap())))
}

fn config() -> impl Strategy<Value = PersistedConfig> {
    (
        state(),
        presets(),
        any::<u32>(),
        850..=1150u16,
        any::<bool>(),
        checkpoint(),
    )
        .prop_map(
            |(state, presets, boot_count, adc_gain_permille, clean_shutdown, battery)| {
                PersistedConfig {
                    state,
                    presets,
                    boot_count,
                    adc_gain_permille,
                    clean_shutdown,
                    battery,
                }
            },
        )
}

#[derive(Debug, Clone)]
enum Event {
    Save,
    SaveInterruptedAt(usize),
    EraseInterrupted,
    /// The byte doesn't hold its value, which read-back has to catch.
    WeakCell(usize, u8),
    Reboot,
}

fn event() -> impl Strategy<Value = Event> {
    prop_oneof![
        6 => Just(Event::Save),
        3 => (0..=RECORD_SIZE).prop_map(Event::SaveInterruptedAt),
        2 => Just(Event::EraseInterrupted),
        1 => (0..RECORD_SIZE, 0..8u8).prop_map(|(at, bit)| Event::WeakCell(at, 1 << bit)),
        2 => Just(Event::Reboot),
    ]
}

fn boot(flash: &mut VirtualNorFlash) -> (StorageManager, Option<PersistedConfig>) {
    let mut storage = StorageManager::new();
    let loaded = storage.load(flash).unwrap();
    (storage, loaded)
}

proptest! {
    #![proptest_config(bulb_testkit::config())]

    #[test]
    fn the_last_completed_save_always_loads(steps in vec((event(), config()), 1..24)) {
        let mut flash = VirtualNorFlash::new(2);
        let (mut storage, mut current) = boot(&mut flash);
        prop_assert_eq!(&current, &None);

        for (event, next) in steps {
            let fault = match event {
                Event::Save | Event::Reboot => None,
                Event::SaveInterruptedAt(bytes_before_cut) => {
                    Some(FlashFault::PowerLossDuringWrite { bytes_before_cut })
                }
                Event::EraseInterrupted => Some(FlashFault::PowerLossDuringErase),
                Event::WeakCell(byte_offset, bit_mask) => {
                    Some(FlashFault::BitFlipAfterWrite { byte_offset, bit_mask })
                }
            };
            let mut reboot = matches!(event, Event::Reboot);
            if !reboot {
                if let Some(fault) = fault {
                    flash.inject_fault(fault);
                }
                match storage.save(&mut flash, &next) {
                    Ok(_) => current = Some(next.clone()),
                    Err(FlashError::PowerLoss) => reboot = true,
                    Err(e) => prop_assert_eq!(e, FlashError::IoError),
                }
                flash.clear_fault();
            }
            if reboot {
                let (rebooted, loaded) = boot(&mut flash);
                // A cut in the last bytes can still leave a complete record.
                let finished = matches!(event, Event::SaveInterruptedAt(_)) && loaded.as_ref() == Some(&next);
                prop_assert!(finished || loaded == current, "lost settings after {event:?}");
                storage = rebooted;
                current = loaded;
            }
            prop_assert_eq!(flash.nor_violations(), 0, "wrote to flash that wasn't erased");
        }

        prop_assert_eq!(boot(&mut flash).1, current);
    }

    #[test]
    fn unrelated_flash_contents_are_never_loaded(noise in vec(any::<u8>(), 64), cfg in config()) {
        let mut flash = VirtualNorFlash::new(2);
        for (byte, noise) in flash.raw_bytes_mut().iter_mut().zip(noise.iter().cycle()) {
            *byte = *noise;
        }
        let (mut storage, loaded) = boot(&mut flash);
        prop_assert_eq!(loaded, None);
        storage.save(&mut flash, &cfg).unwrap();
        prop_assert_eq!(boot(&mut flash).1, Some(cfg));
        prop_assert!(flash.capacity() >= MIN_STORAGE_BYTES);
    }

    /// Sleep state is kept in RAM that decays if the battery is disconnected.
    #[test]
    fn retained_sleep_state_is_exact_or_absent(
        flags in any::<[bool; 3]>(), minute in 0..1440u16, ms in 0..60_000u16, duration in any::<u32>(),
        battery in checkpoint(), byte in 0..SLEEP_RETENTION_BYTES, bit in 0..8u8,
    ) {
        let retained = SleepRetention {
            is_sleeping: flags[0],
            low_battery_cutoff: flags[1],
            clock_synced: flags[2],
            local_minute_of_day: minute,
            sub_minute_ms: ms,
            sleep_duration_ms: duration,
            stop_timer: ms,
            battery,
        };
        let mut raw = retained.encode();
        prop_assert_eq!(SleepRetention::decode(&raw), Some(retained));
        raw[byte] ^= 1u8 << bit;
        prop_assert_eq!(SleepRetention::decode(&raw), None);
    }
}
