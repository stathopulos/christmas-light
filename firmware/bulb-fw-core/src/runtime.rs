//! Unified `no_std` firmware application runtime (`FirmwareApp<H: BoardHal>`).
//!
//! Connects `bulb_core::VirtualBulb` (canonical state machine + `PatternEngine` + binary GATT
//! protocol) to Rev A board peripherals: TPS61023 boost sequencer, SPI-DMA SK6812RGBW encoder,
//! IO4 RC-filtered battery ADC monitor, IO9 `SW1` debouncer/gestures, A/B CRC32 NOR flash store,
//! BLE advertising/GATT snapshot manager, and USB Serial/JTAG bringup/DVT console.

use bulb_core::{
    apply_power_limit, decode_command, decode_state, encode_command, encode_frame, encode_state,
    encode_telemetry, estimate_led_current_ma, BulbState, Command, DeviceTelemetry, PresetSlot,
    ProtocolError, Rgbw, VirtualBulb, LED_COUNT, MAX_PACKET_LEN, PRESET_COUNT,
};

use crate::adc::{BatteryMonitor, BatteryReading, BATT_PLAUSIBLE_MAX_MV, BATT_PLAUSIBLE_MIN_MV};
use crate::ble::{
    build_adv_data, build_scan_response, parse_advertising_packets, BleGattSnapshot, BleStats,
    ADV_FLAGS_LE_ONLY,
};
use crate::button::{ButtonEvent, ButtonStateMachine};
use crate::hal::{
    BoardHal, FlashError, ResetReason, SleepMode, WakeEvent, FW_VERSION_MAJOR, FW_VERSION_MINOR,
    FW_VERSION_PATCH, HW_REV_A,
};
use crate::power::{select_sleep_mode, BoostOverride, BoostRailState, PowerAction, PowerSequencer};
use crate::sk6812::{
    decode_and_verify_spi_waveform, encode_black_spi, encode_frame_spi, SK6812_SPI_BUF_LEN,
    SK6812_SPI_HZ,
};
use crate::storage::{PersistedConfig, StorageManager, StorageStats};

/// Target LED refresh cadence (~60 FPS).
pub const LED_FRAME_INTERVAL_MS: u64 = 16;
/// Telemetry GATT notification refresh cadence (1 Hz).
pub const TELEMETRY_NOTIFY_INTERVAL_MS: u64 = 1_000;
/// Step interval for the `hw led walk` serpentine verification pattern.
pub const DVT_WALK_STEP_MS: u64 = 350;
/// Grace window (ms) after entering sleep while a BLE central is connected so final
/// ATT write responses and `is_sleeping = true` notifications flush over the air before radio sleep.
pub const BLE_SLEEP_FLUSH_GRACE_MS: u64 = 250;

/// Built-in DVT LED override modes for board bringup (`hw led ...`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DvtLedMode {
    /// Set all 9 LEDs to a constant RGBW color (power-limited).
    All(Rgbw),
    /// Light one specific wire index (`0..9` = LED9..LED1) to verify soldering & coordinates.
    Single { index: usize, color: Rgbw },
    /// Walk a warm-white / colored marker sequentially from `LED9` (idx 0) to `LED1` (idx 8).
    SerpentineWalk { started_ms: u64 },
}

/// Summary returned by each [`FirmwareApp::step`] iteration so platform tasks know what changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StepOutcome {
    pub led_frame_sent: bool,
    pub state_changed: bool,
    pub telemetry_updated: bool,
    pub adv_name_changed: bool,
    pub flash_committed: bool,
    pub sleep_entered: Option<SleepMode>,
    pub wake_event: Option<WakeEvent>,
    pub button_event: Option<ButtonEvent>,
}

/// Structured firmware/hardware self-check result returned by `dvt selfcheck`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelfCheckReport {
    pub adc_mv: u16,
    pub battery_mv: u16,
    pub adc_plausible: bool,
    pub led_encoder_ok: bool,
    pub protocol_ok: bool,
    pub power_limit_ok: bool,
    pub storage_ok: bool,
    pub adv_packet_ok: bool,
}

impl SelfCheckReport {
    pub const fn all_passed(&self) -> bool {
        self.adc_plausible
            && self.led_encoder_ok
            && self.protocol_ok
            && self.power_limit_ok
            && self.storage_ok
            && self.adv_packet_ok
    }
}

/// Main firmware controller driving the Rev A ESP32-C3 Christmas Bulb.
pub struct FirmwareApp<H: BoardHal> {
    hal: H,
    bulb: VirtualBulb,
    battery: BatteryMonitor,
    button: ButtonStateMachine,
    power: PowerSequencer,
    storage: StorageManager,
    gatt: BleGattSnapshot,
    ble_stats: BleStats,
    dvt_led_override: Option<DvtLedMode>,
    boot_count: u32,
    clean_prev_shutdown: bool,
    last_fault_code: u16,
    last_tick_ms: u64,
    last_frame_tx_ms: Option<u64>,
    last_telemetry_ms: u64,
    last_rendered_frame: [Rgbw; LED_COUNT],
    spi_buf: [u8; SK6812_SPI_BUF_LEN],
    frames_transmitted: u32,
    led_tx_errors: u32,
    adc_errors: u32,
    flash_errors: u32,
    pending_sleep_test: Option<SleepMode>,
    sleep_entered_at_ms: Option<u64>,
    reboot_requested: bool,
    force_frame_tx: bool,
}

impl<H: BoardHal> FirmwareApp<H> {
    /// Construct and boot the firmware application against `hal`.
    ///
    /// Performs safe startup sequencing:
    /// 1. Forces `IO7` LOW and `IO6` (`BOOST_EN`) LOW before anything else.
    /// 2. Loads CRC-verified state & presets from NOR flash.
    /// 3. Takes an initial calibrated ADC reading on `IO4`.
    /// 4. Populates initial GATT snapshots.
    pub fn boot(mut hal: H, now_ms: u64) -> Self {
        hal.set_led_data_idle_low();
        hal.set_boost_enable(false);

        let mut storage = StorageManager::new();
        let mut flash_errors = 0u32;
        let persisted = match storage.load(hal.flash()) {
            Ok(cfg) => cfg,
            Err(_) => {
                flash_errors += 1;
                None
            }
        };

        let mut bulb = VirtualBulb::default();
        let (boot_count, adc_gain_permille, clean_prev_shutdown, last_fault_code) =
            if let Some(cfg) = persisted {
                bulb.state = cfg.state;
                bulb.presets = cfg.presets;
                (
                    cfg.boot_count.saturating_add(1),
                    cfg.adc_gain_permille,
                    cfg.clean_shutdown,
                    cfg.last_fault_code,
                )
            } else {
                (1, 1000, true, 0)
            };

        let mut battery = BatteryMonitor::new(adc_gain_permille);
        let mut adc_errors = 0u32;
        let usb = hal.is_usb_connected();
        match hal.read_vbatt_adc_mv() {
            Ok(adc_mv) => {
                let reading =
                    battery.push_sample(adc_mv, now_ms, bulb.state.sleep.low_battery_mv, usb);
                bulb.set_battery_mv(reading.battery_mv);
                bulb.set_charging(reading.charging_detected);
            }
            Err(_) => {
                adc_errors += 1;
            }
        }

        // Persist incremented boot_count lazily after debounce
        storage.mark_dirty(now_ms);

        let mut app = Self {
            hal,
            bulb,
            battery,
            button: ButtonStateMachine::new(),
            power: PowerSequencer::new(),
            storage,
            gatt: BleGattSnapshot::new(),
            ble_stats: BleStats::default(),
            dvt_led_override: None,
            boot_count,
            clean_prev_shutdown,
            last_fault_code,
            last_tick_ms: now_ms,
            last_frame_tx_ms: None,
            last_telemetry_ms: now_ms,
            last_rendered_frame: [Rgbw::BLACK; LED_COUNT],
            spi_buf: [0u8; SK6812_SPI_BUF_LEN],
            frames_transmitted: 0,
            led_tx_errors: 0,
            adc_errors,
            flash_errors,
            pending_sleep_test: None,
            sleep_entered_at_ms: None,
            reboot_requested: false,
            force_frame_tx: true,
        };
        app.refresh_gatt_state();
        app.refresh_gatt_telemetry();
        app.refresh_gatt_frame();
        app
    }

    /// Borrow underlying HAL (useful for tests and platform instrumentation).
    pub fn hal(&self) -> &H {
        &self.hal
    }

    /// Mutably borrow underlying HAL (useful for virtual board fault/input injection).
    pub fn hal_mut(&mut self) -> &mut H {
        &mut self.hal
    }

    pub fn state(&self) -> &BulbState {
        &self.bulb.state
    }

    pub fn presets(&self) -> &[PresetSlot; PRESET_COUNT] {
        &self.bulb.presets
    }

    pub fn is_sleeping(&self) -> bool {
        self.bulb.is_sleeping
    }

    pub fn boot_count(&self) -> u32 {
        self.boot_count
    }

    pub fn clean_prev_shutdown(&self) -> bool {
        self.clean_prev_shutdown
    }

    pub fn last_fault_code(&self) -> u16 {
        self.last_fault_code
    }

    pub fn reset_reason(&self) -> ResetReason {
        self.hal.reset_reason()
    }

    pub fn boost_enabled(&self) -> bool {
        self.hal.boost_enabled()
    }

    pub fn boost_rail_state(&self) -> BoostRailState {
        self.power.state()
    }

    pub fn boost_override(&self) -> BoostOverride {
        self.power.override_mode()
    }

    pub fn set_boost_override(&mut self, mode: BoostOverride) {
        self.power.set_override(mode);
        self.force_frame_tx = true;
    }

    pub fn dvt_led_override(&self) -> Option<DvtLedMode> {
        self.dvt_led_override
    }

    pub fn set_dvt_led_override(&mut self, mode: Option<DvtLedMode>) {
        self.dvt_led_override = mode;
        self.force_frame_tx = true;
    }

    pub fn adc_gain_permille(&self) -> u16 {
        self.battery.gain_permille()
    }

    pub fn set_adc_gain_permille(&mut self, gain_permille: u16, now_ms: u64) {
        self.battery.set_gain_permille(gain_permille);
        self.storage.mark_dirty(now_ms);
    }

    pub fn battery_reading(&self) -> BatteryReading {
        self.battery.reading(self.hal.is_usb_connected())
    }

    pub fn is_button_pressed_raw(&self) -> bool {
        self.hal.is_button_pressed()
    }

    pub fn is_button_pressed_debounced(&self) -> bool {
        self.button.is_pressed()
    }

    pub fn button_press_count(&self) -> u32 {
        self.button.press_count()
    }

    pub fn is_usb_connected(&self) -> bool {
        self.hal.is_usb_connected()
    }

    pub fn storage_stats(&self) -> StorageStats {
        self.storage.stats()
    }

    pub fn ble_stats(&self) -> BleStats {
        self.ble_stats
    }

    pub fn set_ble_connection_state(&mut self, connected: bool, advertising: bool) {
        self.ble_stats.connected = connected;
        self.ble_stats.advertising = advertising;
    }

    pub fn frames_transmitted(&self) -> u32 {
        self.frames_transmitted
    }

    pub fn led_tx_errors(&self) -> u32 {
        self.led_tx_errors
    }

    pub fn adc_errors(&self) -> u32 {
        self.adc_errors
    }

    pub fn flash_errors(&self) -> u32 {
        self.flash_errors
    }

    pub fn last_rendered_frame(&self) -> [Rgbw; LED_COUNT] {
        self.last_rendered_frame
    }

    pub fn reboot_requested(&self) -> bool {
        self.reboot_requested
    }

    pub fn request_reboot(&mut self) {
        self.reboot_requested = true;
        self.hal.request_reboot();
    }

    /// Return canonical live [`DeviceTelemetry`] with firmware version & Rev A hardware revision.
    pub fn telemetry(&self) -> DeviceTelemetry {
        let mut t = self.bulb.telemetry();
        t.fw_major = FW_VERSION_MAJOR;
        t.fw_minor = FW_VERSION_MINOR;
        t.fw_patch = FW_VERSION_PATCH;
        t.hw_rev = HW_REV_A;
        t
    }

    /// Borrow the latest encoded BLE GATT buffers & dirty flags.
    pub fn gatt_snapshot(&self) -> &BleGattSnapshot {
        &self.gatt
    }

    /// Clear dirty flags after the platform BLE server has notified subscribed centrals.
    pub fn acknowledge_gatt_notifications(&mut self, state: bool, telemetry: bool, frame: bool) {
        if state {
            self.gatt.state_dirty = false;
            self.ble_stats.state_notifications =
                self.ble_stats.state_notifications.saturating_add(1);
        }
        if telemetry {
            self.gatt.telemetry_dirty = false;
            self.ble_stats.telemetry_notifications =
                self.ble_stats.telemetry_notifications.saturating_add(1);
        }
        if frame {
            self.gatt.frame_dirty = false;
            self.ble_stats.frame_notifications =
                self.ble_stats.frame_notifications.saturating_add(1);
        }
    }

    pub fn acknowledge_adv_name_updated(&mut self) {
        self.gatt.adv_name_dirty = false;
    }

    /// Decode and apply a raw BLE GATT Command characteristic write (`CHAR_COMMAND_UUID`).
    pub fn handle_gatt_command(
        &mut self,
        bytes: &[u8],
        now_ms: u64,
    ) -> Result<Command, ProtocolError> {
        match decode_command(bytes) {
            Ok(cmd) => {
                self.ble_stats.record_command(&cmd);
                self.apply_command(cmd, now_ms);
                Ok(cmd)
            }
            Err(err) => {
                self.ble_stats.command_errors = self.ble_stats.command_errors.saturating_add(1);
                Err(err)
            }
        }
    }

    /// Apply a decoded [`Command`] from BLE, USB console, or local button gesture.
    pub fn apply_command(&mut self, cmd: Command, now_ms: u64) {
        let prev_name = self.bulb.state.name;
        let persists = !matches!(
            cmd,
            Command::RequestState | Command::Identify | Command::SyncClock { .. }
        );

        // User-initiated command cancels any DVT LED test override so normal lighting responds
        if !matches!(cmd, Command::RequestState | Command::SyncClock { .. }) {
            self.dvt_led_override = None;
        }

        if matches!(cmd, Command::Wake | Command::SetPower { on: true }) {
            self.battery.clear_low_cutoff();
        }

        self.bulb.apply_command(cmd);

        if self.bulb.state.name != prev_name {
            self.gatt.adv_name_dirty = true;
        }
        if persists {
            self.storage.mark_dirty(now_ms);
        }

        self.force_frame_tx = true;
        self.refresh_gatt_state();
        self.refresh_gatt_telemetry();
        self.refresh_gatt_frame();
    }

    /// Immediately sample `IO4` (`/VBATT_ADC`) and update filtered battery telemetry.
    pub fn sample_adc_now(&mut self, now_ms: u64) -> BatteryReading {
        let usb = self.hal.is_usb_connected();
        match self.hal.read_vbatt_adc_mv() {
            Ok(adc_mv) => {
                let reading = self.battery.push_sample(
                    adc_mv,
                    now_ms,
                    self.bulb.state.sleep.low_battery_mv,
                    usb,
                );
                self.bulb.set_battery_mv(reading.battery_mv);
                self.bulb.set_charging(reading.charging_detected);
                self.refresh_gatt_telemetry();
                reading
            }
            Err(_) => {
                self.adc_errors = self.adc_errors.saturating_add(1);
                self.battery.reading(usb)
            }
        }
    }

    /// Flush the current configuration immediately to NOR flash.
    pub fn flush_storage_now(&mut self, clean_shutdown: bool) -> Result<u32, FlashError> {
        let cfg = self.build_persisted_config(clean_shutdown);
        match self.storage.save(self.hal.flash(), &cfg) {
            Ok(seq) => Ok(seq),
            Err(err) => {
                self.flash_errors = self.flash_errors.saturating_add(1);
                Err(err)
            }
        }
    }

    /// Verify flash persistence roundtrip by saving and reloading the latest record.
    pub fn verify_storage_roundtrip(&mut self) -> Result<u32, FlashError> {
        let expected = self.build_persisted_config(true);
        let seq = self.storage.save(self.hal.flash(), &expected)?;
        let mut verifier = StorageManager::new();
        let loaded = verifier.load(self.hal.flash())?;
        if loaded.as_ref() == Some(&expected) {
            Ok(seq)
        } else {
            self.flash_errors = self.flash_errors.saturating_add(1);
            Err(FlashError::IoError)
        }
    }

    /// Erase both NOR flash persistence sectors.
    pub fn erase_storage_all(&mut self) -> Result<(), FlashError> {
        self.storage.erase_all(self.hal.flash())
    }

    /// Restore factory default state & presets, erase flash, and commit clean defaults.
    pub fn factory_reset(&mut self, now_ms: u64) {
        self.bulb.state = BulbState::default();
        self.bulb.presets = bulb_core::default_presets();
        self.bulb.is_sleeping = false;
        self.bulb.state.power = true;
        self.dvt_led_override = None;
        self.battery.set_gain_permille(1000);
        self.battery.clear_low_cutoff();
        let _ = self.storage.erase_all(self.hal.flash());
        let _ = self.flush_storage_now(true);
        self.apply_command(Command::Identify, now_ms);
        self.gatt.adv_name_dirty = true;
    }

    /// Compute the sleep mode the power manager will use when entering sleep.
    pub fn planned_sleep_mode(&self) -> SleepMode {
        let low_batt = self.battery_reading().low_battery_cutoff;
        select_sleep_mode(
            &self.bulb.state.sleep,
            self.bulb.clock_synced,
            self.bulb.local_minute_of_day,
            low_batt,
        )
    }

    /// Schedule a one-shot DVT hardware sleep test (`hw sleep light|deep <secs>`).
    pub fn schedule_test_sleep(&mut self, mode: SleepMode) {
        self.pending_sleep_test = Some(mode);
        self.bulb
            .apply_command(Command::SleepNow { fade_out_secs: 0 });
    }

    /// Execute one deterministic firmware loop iteration at monotonic timestamp `now_ms`.
    pub fn step(&mut self, now_ms: u64) -> StepOutcome {
        self.hal.feed_watchdog();
        let mut outcome = StepOutcome::default();

        let delta_ms = now_ms.saturating_sub(self.last_tick_ms);
        self.last_tick_ms = now_ms;

        // 1. Sample and debounce SW1 (IO9)
        let raw_btn = self.hal.is_button_pressed();
        if let Some(ev) = self.button.update(raw_btn, now_ms) {
            outcome.button_event = Some(ev);
            self.handle_button_event(ev, now_ms);
            outcome.state_changed = true;
        }

        // 2. Sample battery ADC at <= 1 Hz (respects R15||R16 = 500 kΩ, C15 = 100 nF RC time constant)
        if self.battery.should_sample(now_ms) {
            let reading = self.sample_adc_now(now_ms);
            outcome.telemetry_updated = true;
            if reading.low_battery_cutoff && !self.bulb.is_sleeping {
                self.bulb
                    .apply_command(Command::SleepNow { fade_out_secs: 0 });
                outcome.state_changed = true;
            }
        }

        // 3. Advance VirtualBulb timers, schedule, fade-out, and identify pulses while keeping
        //    real BatteryMonitor authoritative for battery voltage and low-batt cutoff.
        let was_sleeping = self.bulb.is_sleeping;
        let prev_power = self.bulb.state.power;
        let batt = self.battery_reading();
        if delta_ms > 0 {
            let low_mv = self.bulb.state.sleep.low_battery_mv;
            if !batt.low_battery_cutoff && low_mv > 0 {
                // Prevent VirtualBulb's un-debounced single-tick low-batt check from preempting BatteryMonitor
                let floor = low_mv.saturating_add(50);
                if batt.battery_mv <= floor {
                    self.bulb.set_battery_mv(floor);
                }
            }
            self.bulb.tick(delta_ms);
            self.bulb.set_battery_mv(batt.battery_mv);
            self.bulb.set_charging(batt.charging_detected);
        }
        if self.bulb.is_sleeping != was_sleeping || self.bulb.state.power != prev_power {
            outcome.state_changed = true;
            self.refresh_gatt_state();
            self.force_frame_tx = true;
        }

        // 4. Advance TPS61023 5 V boost power sequencer
        let need_leds = self.needs_led_rail();
        match self.power.step(need_leds, now_ms) {
            PowerAction::None => {}
            PowerAction::EnableBoost => {
                self.hal.set_led_data_idle_low();
                self.hal.set_boost_enable(true);
                self.force_frame_tx = true;
            }
            PowerAction::BlackoutBeforeBoostOff => {
                encode_black_spi(&mut self.spi_buf);
                if self.hal.transmit_led_spi(&self.spi_buf, LED_COUNT).is_err() {
                    self.led_tx_errors = self.led_tx_errors.saturating_add(1);
                } else {
                    self.frames_transmitted = self.frames_transmitted.saturating_add(1);
                    self.last_rendered_frame = [Rgbw::BLACK; LED_COUNT];
                    outcome.led_frame_sent = true;
                }
                self.hal.set_led_data_idle_low();
                self.refresh_gatt_frame();
            }
            PowerAction::DisableBoost => {
                self.hal.set_led_data_idle_low();
                self.hal.set_boost_enable(false);
                self.last_rendered_frame = [Rgbw::BLACK; LED_COUNT];
                self.refresh_gatt_frame();
            }
        }

        // 5. Render and transmit SK6812RGBW frame over SPI-DMA when 5 V rail is settled
        let frame_due = match self.last_frame_tx_ms {
            None => true,
            Some(prev) => now_ms.saturating_sub(prev) >= LED_FRAME_INTERVAL_MS,
        };
        if self.power.can_transmit_leds() && (self.force_frame_tx || frame_due) {
            let frame = self.compute_active_frame(now_ms);
            encode_frame_spi(&frame, &mut self.spi_buf);
            match self.hal.transmit_led_spi(&self.spi_buf, LED_COUNT) {
                Ok(()) => {
                    self.frames_transmitted = self.frames_transmitted.saturating_add(1);
                    if frame != self.last_rendered_frame {
                        self.last_rendered_frame = frame;
                        self.refresh_gatt_frame();
                    }
                    self.last_frame_tx_ms = Some(now_ms);
                    self.force_frame_tx = false;
                    outcome.led_frame_sent = true;
                }
                Err(_) => {
                    self.led_tx_errors = self.led_tx_errors.saturating_add(1);
                }
            }
        }

        // 6. Refresh Telemetry GATT snapshot at 1 Hz
        if now_ms.saturating_sub(self.last_telemetry_ms) >= TELEMETRY_NOTIFY_INTERVAL_MS
            || outcome.state_changed
        {
            self.last_telemetry_ms = now_ms;
            self.refresh_gatt_telemetry();
            outcome.telemetry_updated = true;
        }

        // 7. Debounced NOR flash persistence commit
        if self.storage.should_flush(now_ms) && self.flush_storage_now(false).is_ok() {
            outcome.flash_committed = true;
        }

        // 8. Enter hardware Light/Deep sleep once sleeping AND TPS61023 boost rail is fully off.
        //    If a BLE client is connected (and this isn't an emergency low-battery cutoff), allow
        //    BLE_SLEEP_FLUSH_GRACE_MS so ATT responses & state notifications go out before radio sleep.
        if self.bulb.is_sleeping {
            let entered_at = *self.sleep_entered_at_ms.get_or_insert(now_ms);
            let mode = self
                .pending_sleep_test
                .unwrap_or_else(|| self.planned_sleep_mode());
            let urgent = matches!(
                mode,
                SleepMode::Deep {
                    low_battery_cutoff: true,
                    ..
                }
            );
            let ble_grace_done = !self.ble_stats.connected
                || urgent
                || now_ms.saturating_sub(entered_at) >= BLE_SLEEP_FLUSH_GRACE_MS;

            if self.power.is_rail_off() && ble_grace_done {
                let mode = self.pending_sleep_test.take().unwrap_or(mode);
                if (self.storage.stats().dirty || matches!(mode, SleepMode::Deep { .. }))
                    && self.flush_storage_now(true).is_ok()
                {
                    outcome.flash_committed = true;
                }
                let wake = self.hal.enter_sleep(mode);
                outcome.sleep_entered = Some(mode);
                outcome.wake_event = Some(wake);
                if wake == WakeEvent::Button && self.bulb.state.sleep.wake_on_button {
                    self.sleep_entered_at_ms = None;
                    self.apply_command(Command::Wake, now_ms);
                    outcome.state_changed = true;
                }
            }
        } else {
            self.sleep_entered_at_ms = None;
        }

        outcome.adv_name_changed = self.gatt.adv_name_dirty;
        outcome
    }

    /// Run a non-destructive built-in hardware & firmware self-check (exposed as `dvt selfcheck`).
    pub fn run_selfcheck(&mut self, now_ms: u64) -> SelfCheckReport {
        let batt = self.sample_adc_now(now_ms);
        let adc_plausible =
            batt.battery_mv >= BATT_PLAUSIBLE_MIN_MV && batt.battery_mv <= BATT_PLAUSIBLE_MAX_MV;

        // Verify SK6812 SPI encoder + timing decoder bit-for-bit
        let test_frame = [
            Rgbw::new(255, 0, 0, 0),
            Rgbw::new(0, 255, 0, 0),
            Rgbw::new(0, 0, 255, 0),
            Rgbw::new(0, 0, 0, 255),
            Rgbw::WARM_WHITE,
            Rgbw::COOL_WHITE,
            Rgbw::new(12, 34, 56, 78),
            Rgbw::BLACK,
            Rgbw::new(128, 64, 32, 16),
        ];
        let mut spi = [0u8; SK6812_SPI_BUF_LEN];
        encode_frame_spi(&test_frame, &mut spi);
        let led_encoder_ok = decode_and_verify_spi_waveform(&spi, SK6812_SPI_HZ)
            .map(|d| d.leds == test_frame)
            .unwrap_or(false);

        // Verify GATT command & state wire roundtrip
        let mut pkt = [0u8; MAX_PACKET_LEN];
        let cmd = Command::SetBrightness { brightness: 177 };
        let cmd_ok = encode_command(&cmd, &mut pkt)
            .ok()
            .and_then(|n| decode_command(&pkt[..n]).ok())
            == Some(cmd);
        let state_ok = encode_state(&self.bulb.state, &mut pkt)
            .ok()
            .and_then(|n| decode_state(&pkt[..n]).ok())
            == Some(self.bulb.state);
        let protocol_ok = cmd_ok && state_ok;

        // Verify LED current cap invariant
        let mut full_white = [Rgbw::new(255, 255, 255, 255); LED_COUNT];
        apply_power_limit(&mut full_white, self.bulb.state.power_limit_ma);
        let power_limit_ok = estimate_led_current_ma(&full_white) <= self.bulb.state.power_limit_ma;

        // Verify BLE advertising + scan response packet validity
        let adv = build_adv_data();
        let (sr, sr_len) = build_scan_response(&self.bulb.state.name);
        let adv_packet_ok = parse_advertising_packets(&adv, &sr[..sr_len])
            .map(|d| {
                d.flags == Some(ADV_FLAGS_LE_ONLY)
                    && d.service_uuid_be == Some(bulb_core::protocol::SERVICE_UUID_BYTES)
                    && d.local_name == Some(self.bulb.state.name)
            })
            .unwrap_or(false);

        // Verify NOR flash readability
        let storage_ok = {
            let mut probe = StorageManager::new();
            probe.load(self.hal.flash()).is_ok()
        };

        SelfCheckReport {
            adc_mv: batt.last_adc_mv,
            battery_mv: batt.battery_mv,
            adc_plausible,
            led_encoder_ok,
            protocol_ok,
            power_limit_ok,
            storage_ok,
            adv_packet_ok,
        }
    }

    fn needs_led_rail(&self) -> bool {
        if let Some(override_mode) = self.dvt_led_override {
            return !matches!(override_mode, DvtLedMode::All(c) if c == Rgbw::BLACK);
        }
        if self.bulb.is_sleeping {
            return false;
        }
        (self.bulb.state.power
            && self.bulb.state.brightness > 0
            && self.bulb.current_fade_scale() > 0)
            || self.bulb.identify_remaining_ms > 0
    }

    fn compute_active_frame(&self, now_ms: u64) -> [Rgbw; LED_COUNT] {
        if let Some(mode) = self.dvt_led_override {
            let mut frame = match mode {
                DvtLedMode::All(color) => [color; LED_COUNT],
                DvtLedMode::Single { index, color } => {
                    let mut f = [Rgbw::BLACK; LED_COUNT];
                    if index < LED_COUNT {
                        f[index] = color;
                    }
                    f
                }
                DvtLedMode::SerpentineWalk { started_ms } => {
                    let step = ((now_ms.saturating_sub(started_ms)) / DVT_WALK_STEP_MS) as usize
                        % LED_COUNT;
                    let mut f = [Rgbw::BLACK; LED_COUNT];
                    f[step] = Rgbw::new(0, 180, 0, 120);
                    f
                }
            };
            apply_power_limit(&mut frame, self.bulb.state.power_limit_ma);
            return frame;
        }
        self.bulb.render_frame()
    }

    fn handle_button_event(&mut self, ev: ButtonEvent, now_ms: u64) {
        match ev {
            ButtonEvent::ShortPress => {
                if self.bulb.is_sleeping {
                    if self.bulb.state.sleep.wake_on_button {
                        self.apply_command(Command::Wake, now_ms);
                    }
                } else {
                    let next = !self.bulb.state.power;
                    self.apply_command(Command::SetPower { on: next }, now_ms);
                }
            }
            ButtonEvent::CyclePreset => {
                let start = self
                    .bulb
                    .state
                    .active_preset
                    .map(|p| (p as usize + 1) % PRESET_COUNT)
                    .unwrap_or(0);
                for offset in 0..PRESET_COUNT {
                    let idx = (start + offset) % PRESET_COUNT;
                    if self.bulb.presets[idx].occupied {
                        self.apply_command(Command::RecallPreset { slot: idx as u8 }, now_ms);
                        break;
                    }
                }
            }
            ButtonEvent::LongHoldIdentify => {
                if self.bulb.is_sleeping {
                    self.apply_command(Command::Wake, now_ms);
                }
                self.apply_command(Command::Identify, now_ms);
            }
            ButtonEvent::FactoryReset => {
                self.factory_reset(now_ms);
            }
        }
    }

    fn build_persisted_config(&self, clean_shutdown: bool) -> PersistedConfig {
        PersistedConfig {
            state: self.bulb.state,
            presets: self.bulb.presets,
            boot_count: self.boot_count,
            adc_gain_permille: self.battery.gain_permille(),
            clean_shutdown,
            last_fault_code: self.last_fault_code,
        }
    }

    fn refresh_gatt_state(&mut self) {
        if let Ok(n) = encode_state(&self.bulb.state, &mut self.gatt.state_buf) {
            self.gatt.state_len = n;
            self.gatt.state_dirty = true;
        }
    }

    fn refresh_gatt_telemetry(&mut self) {
        let t = self.telemetry();
        if encode_telemetry(&t, &mut self.gatt.telemetry_buf).is_ok() {
            self.gatt.telemetry_dirty = true;
        }
    }

    fn refresh_gatt_frame(&mut self) {
        if encode_frame(&self.last_rendered_frame, &mut self.gatt.frame_buf).is_ok() {
            self.gatt.frame_dirty = true;
        }
    }
}
