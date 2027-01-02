//! High-level `VirtualBoard` driver wrapping `FirmwareApp<VirtualPcbHal>` with time stepping,
//! cold reboot simulation, BLE GATT loopback, and USB Serial/JTAG console execution.

use bulb_core::{
    decode_command, decode_frame, decode_state, decode_telemetry, encode_command, BulbState,
    Command, DeviceTelemetry, ProtocolError, Rgbw, LED_COUNT, MAX_PACKET_LEN,
};
use bulb_fw_core::{
    execute_console_line, CrashRecord, FirmwareApp, FixedResponse, ResetReason, StepOutcome,
    CONSOLE_RESPONSE_BYTES,
};

use crate::nor_flash::VirtualNorFlash;
use crate::virtual_pcb::{PcbTelemetrySnapshot, VirtualPcbHal};

/// Complete virtual Rev A Christmas Bulb running the exact `bulb-fw-core` firmware.
pub struct VirtualBoard {
    pub app: FirmwareApp<VirtualPcbHal>,
    now_ms: u64,
}

impl Default for VirtualBoard {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualBoard {
    /// Boot a fresh Virtual Rev A PCB with erased 16 KiB NOR flash (`bulb_cfg` partition).
    pub fn new() -> Self {
        Self::boot_with_hal(VirtualPcbHal::new(VirtualNorFlash::new(4)), 0)
    }

    /// Boot against a custom-configured [`VirtualPcbHal`].
    pub fn boot_with_hal(mut hal: VirtualPcbHal, start_ms: u64) -> Self {
        hal.now_ms = start_ms;
        let app = FirmwareApp::boot(hal, start_ms);
        Self {
            app,
            now_ms: start_ms,
        }
    }

    pub fn now_ms(&self) -> u64 {
        self.now_ms
    }

    /// Advance simulated wall time by `delta_ms` in increments of `step_ms`, running both
    /// analog board model and `FirmwareApp::step` at every tick. The firmware does not run during
    /// sleep. Only light sleep ends early when `SW1` is pressed, and deep sleep ends in a restart.
    pub fn advance(&mut self, delta_ms: u64, step_ms: u64) -> StepOutcome {
        let step_ms = step_ms.max(1);
        let mut remaining = delta_ms;
        let mut last = StepOutcome::default();
        while remaining > 0 {
            let hal = self.app.hal();
            let asleep_ms = hal
                .deep_sleep_remaining_ms()
                .or(hal.light_sleep_remaining_ms());
            let chunk = remaining.min(step_ms).min(asleep_ms.unwrap_or(step_ms));
            self.now_ms = self.now_ms.saturating_add(chunk);
            self.app.hal_mut().advance_model(chunk);
            remaining -= chunk;
            match self.app.hal().deep_sleep_remaining_ms() {
                Some(0) => self.restart(ResetReason::DeepSleepWakeTimer, 0),
                Some(_) => continue,
                None if self.is_light_sleeping() => continue,
                None => {}
            }
            last = self.step_now();
        }
        last
    }

    /// Like [`Self::advance`], and also restart when the firmware asks for it. Tests use
    /// [`Self::reboot`] for that.
    pub fn run(&mut self, delta_ms: u64, step_ms: u64) {
        let end_ms = self.now_ms.saturating_add(delta_ms);
        while self.now_ms < end_ms {
            self.advance(step_ms.clamp(1, end_ms - self.now_ms), step_ms);
            // The USB task does this once its reply to `reboot` went out.
            self.app.execute_pending_reboot();
            if self.app.hal().reboot_count > 0 {
                self.restart(ResetReason::Software, 0);
            }
        }
    }

    /// Step once without advancing time (useful right after injecting a command or pin change).
    pub fn step_now(&mut self) -> StepOutcome {
        self.app.hal_mut().end_sleep();
        let outcome = self.app.step(self.now_ms);
        // The other tasks run once the chip is awake again.
        if !self.is_light_sleeping() && !self.is_deep_sleeping() {
            self.run_drivers();
        }
        outcome
    }

    /// The firmware is stopped in light sleep.
    pub fn is_light_sleeping(&self) -> bool {
        let hal = self.app.hal();
        !hal.button_pressed && hal.light_sleep_remaining_ms().is_some_and(|ms| ms > 0)
    }

    /// The chip is switched off until its timer restarts it. Nothing can reach it.
    pub fn is_deep_sleeping(&self) -> bool {
        self.app.hal().deep_sleep_remaining_ms().is_some()
    }

    /// What the radio and USB tasks of `bulb-fw-esp32c3` do after each step.
    fn run_drivers(&mut self) {
        let wanted = self.app.drivers_wanted();
        self.app.hal_mut().set_drivers(wanted);
        let stats = self.app.ble_stats();
        let advertising = self.app.hal().radio_up() && self.app.should_ble_advertise();
        if !stats.connected && stats.advertising != advertising {
            self.app.set_ble_connection_state(false, advertising);
        }
    }

    /// Connect a BLE client. Fails unless the bulb advertises, as for a real one.
    pub fn connect_ble(&mut self) -> bool {
        let found = !self.is_light_sleeping()
            && !self.is_deep_sleeping()
            && self.app.ble_stats().advertising;
        if found {
            self.app.set_ble_connection_state(true, false);
        }
        found
    }

    pub fn disconnect_ble(&mut self) {
        self.app.set_ble_connection_state(false, false);
    }

    /// Model the chip's crash handler and first boot, without the physical restart delay.
    pub fn crash(mut self, mut record: CrashRecord) -> Self {
        let previous = if matches!(
            self.app.reset_reason(),
            ResetReason::Crash | ResetReason::Watchdog
        ) {
            self.app.hal().rtc_crash.map_or(0, |c| c.in_a_row)
        } else {
            0
        };
        record.follow(previous, record.uptime_ms);
        record.reported = false;
        self.app.hal_mut().rtc_crash = Some(record);
        self.reboot(if record.kind == bulb_fw_core::CrashKind::Hang {
            ResetReason::Watchdog
        } else {
            ResetReason::Crash
        })
    }

    /// Simulate a full cold power-cycle / reset, preserving NOR flash contents and battery voltage!
    /// A wake from deep sleep first waits for the timer.
    pub fn reboot(self, reason: ResetReason) -> Self {
        self.reboot_for(reason, 0)
    }

    /// Like [`Self::reboot`], for a restart that takes `ms`.
    pub fn reboot_for(mut self, reason: ResetReason, ms: u64) -> Self {
        self.restart(reason, ms);
        self
    }

    fn restart(&mut self, reason: ResetReason, ms: u64) {
        if reason == ResetReason::DeepSleepWakeTimer {
            while let Some(left @ 1..) = self.app.hal().deep_sleep_remaining_ms() {
                let chunk = left.min(1_000);
                self.now_ms += chunk;
                self.app.hal_mut().advance_model(chunk);
            }
        }
        let rtc_retention = if matches!(
            reason,
            ResetReason::DeepSleepWakeTimer
                | ResetReason::DeepSleepWakeGpio
                | ResetReason::Software
        ) {
            self.app.hal().rtc_retention
        } else {
            None
        };
        // A bare watchdog reset has no new trace. Never present a previous
        // boot's already reported RTC record as the cause of this reset.
        let rtc_crash = match reason {
            ResetReason::PowerOn => None,
            ResetReason::Crash | ResetReason::Watchdog => self
                .app
                .hal()
                .rtc_crash
                .filter(|r| !r.reported)
                .map(|mut r| {
                    r.reported = true;
                    r
                }),
            _ => self.app.hal().rtc_crash,
        };
        let now = self.now_ms;

        // Extract the HAL flash by replacing with an empty dummy flash inside a fresh boot
        let flash = self.app.hal().flash_ref().clone();
        let mut updates = self.app.hal().updates.clone();
        updates.power_on();
        let mut hal = VirtualPcbHal::new(flash);
        hal.updates = updates;
        hal.reset_reason = reason;
        hal.rtc_retention = rtc_retention;
        hal.rtc_crash = rtc_crash;
        hal.rtc_drift_pct = self.app.hal().rtc_drift_pct;
        hal.clock_note = self.app.hal().clock_note;
        if matches!(reason, ResetReason::PowerOn | ResetReason::Brownout) {
            // Resets the RTC timer and this register. The memory may still hold the note.
            hal.clock_note.checksum = 0;
        } else {
            hal.rtc_ticks = self.app.hal().rtc_ticks;
        }
        hal.advance_rtc(ms);
        hal.keep_power_from(self.app.hal());
        *self = Self::boot_with_hal(hal, now + ms);
    }

    /// Test inputs can interrupt sleep even though real drivers are off. Charge
    /// the elapsed time to the old state before a command can start a new timer.
    fn wake_for_input(&mut self) {
        if self.app.hal().light_sleep_remaining_ms().is_some() {
            // Hold a driver's wake lock for this step so it cannot start a second
            // sleep before processing the input. step_now restores the driver policy.
            self.app.hal_mut().set_drivers(true);
            self.step_now();
        } else {
            self.app.hal_mut().end_sleep();
        }
    }

    /// Send a typed [`Command`] through the real binary BLE GATT encoder -> decoder path. It ends a
    /// light sleep, although a real bulb hears nothing then. [`Self::connect_ble`] checks that.
    pub fn send_ble_command(&mut self, cmd: &Command) -> Result<Vec<u8>, ProtocolError> {
        let mut buf = [0u8; MAX_PACKET_LEN];
        let n = encode_command(cmd, &mut buf)?;
        self.write_gatt_raw(&buf[..n])?;
        Ok(buf[..n].to_vec())
    }

    /// Send raw bytes directly to `CHAR_COMMAND_UUID`.
    pub fn write_gatt_raw(&mut self, bytes: &[u8]) -> Result<Command, ProtocolError> {
        // A malformed packet only increments the firmware's error counter. Check it
        // before interrupting a simulated sleep, keeping the awake path single-pass.
        if self.app.hal().light_sleep_remaining_ms().is_none() || decode_command(bytes).is_ok() {
            self.wake_for_input();
        }
        self.app.handle_gatt_command(bytes, self.now_ms)
    }

    /// Read and decode `CHAR_STATE_UUID` exactly as a BLE client would.
    pub fn read_ble_state(&self) -> Result<BulbState, ProtocolError> {
        decode_state(self.app.gatt_snapshot().state_bytes())
    }

    /// Read and decode `CHAR_TELEMETRY_UUID` exactly as a BLE client would.
    pub fn read_ble_telemetry(&self) -> Result<DeviceTelemetry, ProtocolError> {
        decode_telemetry(&self.app.gatt_snapshot().telemetry_buf)
    }

    /// Read and decode `CHAR_FRAME_UUID` exactly as a BLE client would.
    pub fn read_ble_frame(&self) -> Result<[Rgbw; LED_COUNT], ProtocolError> {
        decode_frame(&self.app.gatt_snapshot().frame_buf)
    }

    /// Execute a USB Serial/JTAG console command line and return `(ok, response_text)`.
    pub fn console_cmd(&mut self, line: &str) -> (bool, String) {
        if !line.trim().is_empty() {
            self.wake_for_input();
        }
        let mut out = FixedResponse::<CONSOLE_RESPONSE_BYTES>::new();
        let ok = execute_console_line(&mut self.app, line, self.now_ms, &mut out);
        (ok, out.as_str().to_string())
    }

    /// Snapshot physical PCB rail, LED, ADC, flash, and violation diagnostics.
    pub fn pcb_snapshot(&self) -> PcbTelemetrySnapshot {
        self.app.hal().snapshot()
    }
}
