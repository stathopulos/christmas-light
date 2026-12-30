//! How updates fit into the rest of the firmware.

use bulb_core::update::{UpdateError, UpdateStatus, PUBLIC_KEY_LEN};

use super::owner::{OwnerError, OwnerState};
use super::{UpdateAction, UpdateLink};
use crate::hal::{BoardHal, FlashError};
use crate::runtime::FirmwareApp;

/// Charge that a bulb on battery needs before it accepts an update.
pub const MIN_UPDATE_BATTERY_PCT: u8 = 20;

impl<H: BoardHal> FirmwareApp<H> {
    /// Handle an update message from Bluetooth or the serial console.
    pub fn handle_update(
        &mut self,
        raw: &[u8],
        link: UpdateLink,
        now_ms: u64,
    ) -> Result<(), UpdateError> {
        let battery = self.battery_reading();
        let battery_ok = self.is_usb_connected()
            || (!battery.low_battery_cutoff
                && (battery.charging_detected || battery.battery_pct >= MIN_UPDATE_BATTERY_PCT));
        let trial = self.update.on_trial();
        self.update
            .handle(self.hal.update_hal(), raw, link, battery_ok, now_ms)?;
        if trial && !self.update.on_trial() {
            // Confirmation can be followed immediately by a software reset.
            self.note_clock(now_ms);
        }
        Ok(())
    }

    pub fn update_status(&mut self, max_message: usize) -> UpdateStatus {
        let slot = self.hal.update_hal().map_or(0, |hal| hal.running_slot());
        self.update.status(slot, max_message)
    }

    pub fn owner(&self) -> OwnerState {
        self.update.owner()
    }

    /// Only code behind the USB port may call this. Whoever holds the board can replace its
    /// firmware anyway.
    pub fn set_owner(&mut self, key: Option<&[u8; PUBLIC_KEY_LEN]>) -> Result<(), OwnerError> {
        self.update.set_owner(self.hal.update_hal(), key)
    }

    /// Part of a factory reset, so that whoever had the bulb before cannot update it any more.
    pub(crate) fn release_owner(&mut self) -> Result<(), FlashError> {
        if self.owner() == OwnerState::None {
            return Ok(());
        }
        self.set_owner(None).map_err(|_| FlashError::IoError)
    }

    #[cold]
    pub(crate) fn tick_update(&mut self, now_ms: u64) {
        if self.update.tick(now_ms) == UpdateAction::Restart {
            if !self.update.on_trial() {
                let _ = self.flush_storage_now(true);
            }
            self.hal.request_reboot();
        }
    }
}
