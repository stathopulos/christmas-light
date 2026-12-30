//! Unified `no_std` firmware application runtime (`FirmwareApp<H: BoardHal>`).
//!
//! Connects `bulb_core::VirtualBulb` (canonical state machine + `PatternEngine` + binary GATT
//! protocol) to Rev A board peripherals: TPS61023 boost sequencer, SPI-DMA SK6812RGBW encoder,
//! IO4 RC-filtered battery ADC monitor, IO9 `SW1` debouncer/gestures, A/B CRC32 NOR flash store,
//! BLE advertising/GATT snapshot manager, and USB Serial/JTAG board test/diagnostic console.

use bulb_core::hardware::{MAX_POWER_LIMIT_MA, MIN_POWER_LIMIT_MA};
use bulb_core::{
    apply_power_limit, decode_command, decode_state, encode_command, encode_frame, encode_state,
    encode_telemetry, estimate_led_current_ma, BulbState, Command, DeviceTelemetry, LightMode,
    PatternEngine, PresetSlot, ProtocolError, Rgbw, VirtualBulb, LED_COUNT, MAX_PACKET_LEN,
    PRESET_COUNT,
};

use crate::adc::{
    BatteryMonitor, BatteryReading, BATT_PLAUSIBLE_MAX_MV, BATT_PLAUSIBLE_MIN_MV,
    LOW_BATT_HYSTERESIS_MV,
};
use crate::ble::{
    build_adv_data, build_scan_response, parse_advertising_packets, BleGattSnapshot, BleStats,
    ADV_FLAGS_LE_ONLY,
};
use crate::button::{ButtonEvent, ButtonStateMachine};
use crate::clock::{KeptClock, CLOCK_NOTE_INTERVAL_MS};
use crate::crash::{self, CrashRecord};
use crate::gauge::FuelGauge;
use crate::hal::{
    BoardHal, FlashError, ResetReason, SleepMode, SleepRetention, WakeEvent, FW_VERSION_MAJOR,
    FW_VERSION_MINOR, FW_VERSION_PATCH, HW_REV_A,
};
use crate::power::{
    compute_schedule_wake_ms, select_sleep_mode, BoostOverride, BoostRailState, PowerAction,
    PowerSequencer,
};
use crate::sk6812::{
    decode_and_verify_spi_waveform, encode_black_spi, encode_frame_spi, SK6812_SPI_BUF_LEN,
    SK6812_SPI_HZ,
};
use crate::standby::{
    Standby, MAX_WAKE_INTERVAL_MS, OFF_DELAY_MS, RADIO_START_TIMEOUT_MS, WAKE_INTERVAL_MS,
};
use crate::storage::{PersistedConfig, StorageManager, StorageStats};
use crate::update::{UpdateLink, Updater};

/// Target LED refresh cadence (~60 FPS).
pub const LED_FRAME_INTERVAL_MS: u64 = 16;
/// Loop interval of a sleeping bulb while the chip is awake. Short SW1 presses still pass the 30 ms
/// debounce.
pub const STANDBY_POLL_INTERVAL_MS: u64 = 20;
/// Telemetry GATT notification refresh cadence (1 Hz).
pub const TELEMETRY_NOTIFY_INTERVAL_MS: u64 = 1_000;
/// Step interval for the `hw led walk` serpentine verification pattern.
pub const TEST_WALK_STEP_MS: u64 = 350;
/// How long a sleeping bulb wakes up for, so that BLE centrals can discover it, connect, and send
/// `Command::Wake`.
pub const BLE_WAKE_WINDOW_MS: u64 = 5_000;
/// Brief delay (ms) before `hw sleep deep` so USB Serial/JTAG finishes flushing the acknowledgement
/// line when LEDs are already off.
pub const CONSOLE_SLEEP_FLUSH_GRACE_MS: u64 = 50;

/// Built-in test LED override modes for board test (`hw led ...`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestLedMode {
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

/// Time from when LED frames were due until the step that sent them ended, including waits for
/// other tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FrameTiming {
    pub frames: u32,
    pub total_us: u64,
    pub max_us: u64,
}

impl FrameTiming {
    pub fn average_us(&self) -> u64 {
        self.total_us / u64::from(self.frames.max(1))
    }
}

/// Structured firmware/hardware self-check result returned by `diag selfcheck`.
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

/// Change of the battery level that is worth a flash write. A full cycle costs about 20 of the
/// 800,000 writes the two sectors last for.
const BATTERY_SAVE_STEP_PCT: u8 = 10;

/// Everything the mean LED current depends on: power, brightness, current limit and mode.
type MeasuredMode = (bool, u8, u16, LightMode);

fn measured_mode(state: &BulbState) -> MeasuredMode {
    (
        state.power,
        state.brightness,
        state.power_limit_ma,
        state.mode,
    )
}

/// Main firmware controller driving the Rev A ESP32-C3 Christmas Bulb.
pub struct FirmwareApp<H: BoardHal> {
    pub(crate) hal: H,
    bulb: VirtualBulb,
    battery: BatteryMonitor,
    button: ButtonStateMachine,
    power: PowerSequencer,
    storage: StorageManager,
    gatt: BleGattSnapshot,
    ble_stats: BleStats,
    test_led_override: Option<TestLedMode>,
    boot_count: u32,
    clean_prev_shutdown: bool,
    last_crash: Option<CrashRecord>,
    crash_id: [u8; 8],
    recovery: bool,
    last_tick_ms: u64,
    last_frame_tx_ms: Option<u64>,
    last_telemetry_ms: u64,
    last_rendered_frame: [Rgbw; LED_COUNT],
    spi_buf: [u8; SK6812_SPI_BUF_LEN],
    frames_transmitted: u32,
    frame_timing: FrameTiming,
    led_tx_errors: u32,
    adc_errors: u32,
    flash_errors: u32,
    /// Deep sleep for `hw sleep deep`, and when to enter it.
    deep_sleep_test: Option<(SleepMode, u64)>,
    /// Until then, `hw sleep light` lets the bulb sleep although a computer is attached.
    ignore_usb_until_ms: u64,
    /// Shorten the first wait after `hw sleep light` until the USB reply has gone out.
    /// Subsequent advertising windows always get their full duration.
    light_sleep_test_pending: bool,
    standby: Standby,
    /// The radio has worked since boot. The emulator has none.
    radio_seen: bool,
    /// How long the radio has been silent although it should advertise.
    radio_silent_ms: u64,
    light_sleeps: u32,
    light_sleep_ms: u64,
    clock_sub_minute_ms: u16,
    /// When the clock was last saved for after a restart, and whether the bulb was lit.
    clock_noted: Option<(u64, bool)>,
    reboot_requested: bool,
    force_frame_tx: bool,
    /// Battery level in the last flash record.
    saved_battery_pct: u8,
    /// The charger had finished at the last sample, so that is already on its way to flash.
    charge_finished: bool,
    /// Light mode whose mean LED current the battery monitor has.
    measured_mode: MeasuredMode,
    /// The time until the next step was spent in light sleep.
    light_slept: bool,
    pub(crate) update: Updater,
}

impl<H: BoardHal> FirmwareApp<H> {
    /// Construct and boot the firmware application against `hal`.
    ///
    /// Performs safe startup sequencing:
    /// 1. Forces `IO7` LOW and `IO6` (`BOOST_EN`) LOW before anything else.
    /// 2. Loads CRC-verified durable state & presets from NOR flash.
    /// 3. Takes an initial calibrated ADC reading on `IO4` BEFORE evaluating wake/schedule policy.
    /// 4. Restores RTC-retained sleep, low-batt cutoff, and sub-minute wall clock on `DeepSleepWakeTimer`.
    pub fn boot(mut hal: H, now_ms: u64) -> Self {
        hal.set_led_data_idle_low();
        hal.set_boost_enable(false);

        // Before anything that takes time, because this is the clock at `now_ms`.
        let kept_clock = hal.load_clock();
        if kept_clock.is_none() {
            // What is wrong now must not look right after the next restart.
            hal.save_clock(None);
        }

        let mut storage = StorageManager::new();
        let mut flash_errors = 0u32;
        let rtc = hal.crash_record();
        let recovery = crash::needs_recovery(hal.reset_reason(), rtc.as_ref());
        // Skip even decoding suspect settings. Leaving the store uninitialized
        // disables dirty tracking and every save path until an explicit erase.
        let persisted = if recovery {
            None
        } else {
            match storage.load(hal.flash()) {
                Ok(cfg) => cfg,
                Err(_) => {
                    flash_errors += 1;
                    None
                }
            }
        };

        let history = crash::recover(&mut hal, rtc);
        flash_errors += u32::from(history.error);
        let mut bulb = VirtualBulb::default();
        let reset_reason = hal.reset_reason();

        let (boot_count, adc_gain_permille, clean_prev_shutdown, saved_gauge) =
            if let Some(cfg) = persisted {
                bulb.state = cfg.state;
                // Older firmware counted more current for the same light and allowed up to 720 mA.
                bulb.state.power_limit_ma = bulb
                    .state
                    .power_limit_ma
                    .clamp(MIN_POWER_LIMIT_MA, MAX_POWER_LIMIT_MA);
                bulb.presets = cfg.presets;
                (
                    cfg.boot_count.saturating_add(1),
                    cfg.adc_gain_permille,
                    cfg.clean_shutdown,
                    cfg.battery,
                )
            } else {
                (1, 1000, true, None)
            };

        // Sample IO4 ADC BEFORE evaluating schedule or BLE wake windows so a dead cell waking
        // from low-battery deep sleep never energizes BOOST_EN or runs BLE.
        let mut battery = BatteryMonitor::new(adc_gain_permille);
        let capacity_mah = bulb.state.battery_capacity_mah;
        battery.reset_gauge(capacity_mah);
        let retained = if reset_reason == ResetReason::DeepSleepWakeTimer {
            hal.load_sleep_retention()
        } else {
            None
        };
        if let Some(ret) = retained.filter(|ret| ret.battery.is_some()) {
            if let Some(gauge) = &ret.battery {
                battery.restore_gauge(capacity_mah, gauge, Some(ret.sleep_duration_ms));
                battery.resume_stop_timer(ret.stop_timer);
            }
        } else if let Some(gauge) = &saved_gauge {
            battery.restore_gauge(capacity_mah, gauge, None);
        }
        let charge_finished = battery.gauge().charge_finished();
        let measured_mode = measured_mode(&bulb.state);
        battery.set_mode_led_ma(PatternEngine::average_led_current_ma(&bulb.state));
        let mut adc_errors = 0u32;
        let adc_sample = hal.read_vbatt_adc_mv();
        let usb = hal.is_usb_connected();
        let boot_reading = match adc_sample {
            Ok(adc_mv) => {
                let reading =
                    battery.push_sample(adc_mv, now_ms, bulb.state.sleep.low_battery_mv, usb);
                bulb.set_battery_mv(reading.battery_mv);
                bulb.set_charging(reading.charging_detected);
                Some(reading)
            }
            Err(_) => {
                adc_errors += 1;
                battery.record_sample_error(now_ms);
                None
            }
        };

        let mut clock_sub_minute_ms = 0u16;

        if reset_reason == ResetReason::DeepSleepWakeTimer {
            if let Some(ret) = retained {
                let low_mv = bulb.state.sleep.low_battery_mv;
                let still_low_batt = ret.low_battery_cutoff
                    && low_mv > 0
                    && !usb
                    && boot_reading.is_none_or(|r| {
                        r.battery_mv < low_mv.saturating_add(LOW_BATT_HYSTERESIS_MV)
                    });

                if ret.clock_synced {
                    bulb.apply_command(Command::SyncClock {
                        local_minute_of_day: ret.local_minute_of_day,
                        unix_secs: 0,
                    });
                }

                if still_low_batt {
                    // Cell is still below recovery hysteresis: keep low-batt cutoff latched,
                    // advance clock only (never wake LEDs or arm BLE wake window), and return
                    // directly to low-battery deep sleep on the first step().
                    battery.latch_low_cutoff();
                    bulb.apply_command(Command::SleepNow { fade_out_secs: 0 });
                    if ret.clock_synced {
                        let total_ms =
                            (ret.sub_minute_ms as u64).saturating_add(ret.sleep_duration_ms as u64);
                        let mins = (total_ms / 60_000) % 1440;
                        bulb.local_minute_of_day = (bulb.local_minute_of_day + mins as u16) % 1440;
                        clock_sub_minute_ms = (total_ms % 60_000) as u16;
                        // Keep VirtualBulb's internal sub-minute accumulator in sync (cannot cross
                        // a minute/schedule boundary and is_sleeping is true so battery is untouched).
                        bulb.tick(clock_sub_minute_ms as u64);
                    }
                } else if ret.is_sleeping {
                    bulb.apply_command(Command::SleepNow { fade_out_secs: 0 });
                    let total_ms =
                        (ret.sub_minute_ms as u64).saturating_add(ret.sleep_duration_ms as u64);
                    if total_ms > 0 {
                        // Suppress VirtualBulb's synthetic discharge & low-batt cutoff while
                        // advancing schedule across long sleep intervals; BatteryMonitor is authoritative.
                        let saved_mv = boot_reading.map(|r| r.battery_mv).unwrap_or(4050);
                        let saved_charging =
                            boot_reading.map(|r| r.charging_detected).unwrap_or(usb);
                        bulb.set_charging(true);
                        bulb.tick(total_ms);
                        bulb.set_battery_mv(saved_mv);
                        bulb.set_charging(saved_charging);
                        if ret.clock_synced {
                            clock_sub_minute_ms = (total_ms % 60_000) as u16;
                        }
                    }
                }
            }
        } else {
            // Cold power-on / manual reset clears any prior RTC deep-sleep retention.
            hal.save_sleep_retention(None);
        }

        if let Some((clock, away_ms)) =
            kept_clock.filter(|_| !recovery && reset_reason != ResetReason::DeepSleepWakeTimer)
        {
            clock_sub_minute_ms = clock.resume(&mut bulb, away_ms);
        }

        // Persist incremented boot_count lazily on normal boots only when boot scan succeeded
        // (never burn flash wear on periodic deep-sleep timer wakes, and never write after a failed scan).
        if storage.is_initialized()
            && !(reset_reason == ResetReason::DeepSleepWakeTimer && bulb.is_sleeping)
        {
            storage.mark_dirty(now_ms);
        }

        let saved_battery_pct = battery.reading(usb).battery_pct;
        let update = Updater::boot(hal.update_hal(), now_ms);
        let mut app = Self {
            hal,
            bulb,
            battery,
            button: ButtonStateMachine::new(),
            power: PowerSequencer::new(),
            storage,
            gatt: BleGattSnapshot::new(),
            ble_stats: BleStats::default(),
            test_led_override: None,
            boot_count,
            clean_prev_shutdown,
            last_crash: history.record,
            crash_id: history.event_id,
            recovery,
            last_tick_ms: now_ms,
            last_frame_tx_ms: None,
            last_telemetry_ms: now_ms,
            last_rendered_frame: [Rgbw::BLACK; LED_COUNT],
            spi_buf: [0u8; SK6812_SPI_BUF_LEN],
            frames_transmitted: 0,
            frame_timing: FrameTiming::default(),
            led_tx_errors: 0,
            adc_errors,
            flash_errors,
            deep_sleep_test: None,
            ignore_usb_until_ms: 0,
            light_sleep_test_pending: false,
            standby: Standby::new(now_ms),
            radio_seen: false,
            radio_silent_ms: 0,
            light_sleeps: 0,
            light_sleep_ms: 0,
            clock_sub_minute_ms,
            clock_noted: None,
            reboot_requested: false,
            force_frame_tx: true,
            saved_battery_pct,
            charge_finished,
            measured_mode,
            light_slept: false,
            update,
        };
        // Starting the radio can crash before the first step.
        app.note_clock(now_ms);
        app.refresh_gatt_state();
        app.refresh_gatt_telemetry();
        app.refresh_gatt_frame_at(now_ms);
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

    pub fn reset_reason(&self) -> ResetReason {
        self.hal.reset_reason()
    }

    /// The last crash that nobody has cleared, even if the bulb lost power since.
    pub fn last_crash(&self) -> Option<&CrashRecord> {
        self.last_crash.as_ref()
    }

    pub fn diagnostics(&self) -> bulb_core::diagnostics::Diagnostics {
        bulb_core::diagnostics::Diagnostics {
            recovery: self.recovery,
            crash: self.last_crash().map(|c| c.public_report(self.crash_id)),
        }
    }

    pub fn clear_last_crash(&mut self) -> Result<(), FlashError> {
        crash::clear(&mut self.hal).inspect_err(|_| {
            self.flash_errors = self.flash_errors.saturating_add(1);
        })?;
        self.last_crash = None;
        Ok(())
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

    pub fn test_led_override(&self) -> Option<TestLedMode> {
        self.test_led_override
    }

    pub fn set_test_led_override(&mut self, mode: Option<TestLedMode>) {
        self.test_led_override = mode;
        self.force_frame_tx = true;
    }

    pub fn adc_gain_permille(&self) -> u16 {
        self.battery.gain_permille()
    }

    pub fn set_adc_gain_permille(&mut self, gain_permille: u16, now_ms: u64) {
        self.battery.set_gain_permille(gain_permille);
        self.storage.mark_dirty(now_ms);
    }

    pub fn fuel_gauge(&self) -> &FuelGauge {
        self.battery.gauge()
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
        if self.ble_stats.connected && !connected {
            self.update.link_lost(UpdateLink::Bluetooth);
        }
        self.ble_stats.connected = connected;
        self.ble_stats.advertising = advertising;
        self.radio_seen |= connected || advertising;
    }

    /// Record that a BLE peripheral task is running on this platform so the radio-silent watchdog
    /// also catches initial-boot hangs before the first successful advertisement.
    pub fn mark_radio_present(&mut self) {
        self.radio_seen = true;
    }

    /// The platform keeps the radio and the USB console running while this is `true`, and stops them
    /// otherwise.
    pub fn drivers_wanted(&self) -> bool {
        self.standby.is_awake()
    }

    /// Light sleeps since boot, and the time spent in them in milliseconds.
    pub fn light_sleep_stats(&self) -> (u32, u64) {
        (self.light_sleeps, self.light_sleep_ms)
    }

    /// True when the BLE peripheral should advertise. A sleeping bulb can be told not to,
    /// but its owner still has to reach new firmware on trial.
    pub fn should_ble_advertise(&self) -> bool {
        self.drivers_wanted()
            && !self.battery_reading().low_battery_cutoff
            && (!self.bulb.is_sleeping
                || self.bulb.state.sleep.ble_wake_interval_secs > 0
                || self.update.on_trial())
    }

    pub fn frames_transmitted(&self) -> u32 {
        self.frames_transmitted
    }

    /// Platform loops call this after a step that sent a frame.
    pub fn record_frame_time(&mut self, elapsed_us: u64) {
        let timing = &mut self.frame_timing;
        timing.frames = timing.frames.saturating_add(1);
        timing.total_us = timing.total_us.saturating_add(elapsed_us);
        timing.max_us = timing.max_us.max(elapsed_us);
    }

    /// Return the frame timing since the last call and start over.
    pub fn take_frame_timing(&mut self) -> FrameTiming {
        core::mem::take(&mut self.frame_timing)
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

    /// Save settings and defer the reset until the console has sent its reply.
    /// Recovery deliberately skips the settings scan. Discard its temporary changes
    /// on restart, but still surface a failed scan or save on a normal boot.
    pub fn schedule_reboot(&mut self) -> Result<(), FlashError> {
        if !self.recovery && !self.update.on_trial() {
            self.flush_storage_now(true)?;
        }
        self.reboot_requested = true;
        Ok(())
    }

    /// Execute a pending software reset if scheduled.
    pub fn execute_pending_reboot(&mut self) {
        if self.reboot_requested {
            self.reboot_requested = false;
            self.hal.request_reboot();
        }
    }

    /// Return canonical live [`DeviceTelemetry`] with firmware version & Rev A hardware revision.
    pub fn telemetry(&self) -> DeviceTelemetry {
        let mut t = self.bulb.telemetry_without_battery_estimates();
        let battery = self.battery_reading();
        t.battery_pct = battery.battery_pct;
        let gauge = self.battery.gauge();
        t.charge_ma = gauge.reported_charge_ma();
        t.full_in_mins = self.battery.full_in_mins();
        t.standby_runtime = !self.needs_led_rail() && !battery.low_battery_cutoff;
        t.estimated_runtime_mins = if t.standby_runtime {
            let (grace, interval) = self.standby_policy();
            gauge.standby_mins(self.bulb.state.sleep.low_battery_mv, grace, interval)
        } else if self.bulb.is_sleeping || battery.low_battery_cutoff {
            u16::MAX
        } else {
            battery.runtime_mins
        };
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

    /// Acknowledge completed GATT characteristic updates/notifications individually.
    /// Each tuple is `(snapshot_seq, notification_sent)`: clears the dirty flag only if no newer
    /// update arrived during transmission, and increments counters only on actual send success.
    pub fn acknowledge_gatt_notifications(
        &mut self,
        state: Option<(u32, bool)>,
        telemetry: Option<(u32, bool)>,
        frame: Option<(u32, bool)>,
    ) {
        if let Some((seq, sent)) = state {
            if self.gatt.state_seq == seq {
                self.gatt.state_dirty = false;
            }
            if sent {
                self.ble_stats.state_notifications =
                    self.ble_stats.state_notifications.saturating_add(1);
            }
        }
        if let Some((seq, sent)) = telemetry {
            if self.gatt.telemetry_seq == seq {
                self.gatt.telemetry_dirty = false;
            }
            if sent {
                self.ble_stats.telemetry_notifications =
                    self.ble_stats.telemetry_notifications.saturating_add(1);
            }
        }
        if let Some((seq, sent)) = frame {
            if self.gatt.frame_seq == seq {
                self.gatt.frame_dirty = false;
            }
            if sent {
                self.ble_stats.frame_notifications =
                    self.ble_stats.frame_notifications.saturating_add(1);
            }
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
        let prev_low_mv = self.bulb.state.sleep.low_battery_mv;
        let prev_capacity_mah = self.bulb.state.battery_capacity_mah;
        let persists = !matches!(
            cmd,
            Command::RequestState | Command::Identify | Command::SyncClock { .. }
        );

        // User-initiated command cancels any LED test override so normal lighting responds
        if !matches!(cmd, Command::RequestState | Command::SyncClock { .. }) {
            self.test_led_override = None;
        }

        if let Command::SyncClock { unix_secs, .. } = cmd {
            self.clock_sub_minute_ms = ((unix_secs % 60) * 1000) as u16;
            self.clock_noted = None;
        }
        // Clear low-voltage cutoff only on USB attachment or explicit threshold reconfiguration,
        // never on repeated Wake / SetPower(true) while the cell is still depleted.
        if self.hal.is_usb_connected() {
            self.battery.clear_low_cutoff();
        }
        if let Command::SetSleepConfig { sleep } = cmd {
            if sleep.low_battery_mv != prev_low_mv {
                self.battery.clear_low_cutoff();
            }
        }

        self.bulb.apply_command(cmd);
        if self.bulb.state.battery_capacity_mah != prev_capacity_mah {
            self.battery
                .set_capacity_mah(self.bulb.state.battery_capacity_mah);
        }

        if self.battery_reading().low_battery_cutoff && !self.bulb.is_sleeping {
            self.bulb
                .apply_command(Command::SleepNow { fade_out_secs: 0 });
        }
        if !self.bulb.is_sleeping {
            self.deep_sleep_test = None;
            self.ignore_usb_until_ms = 0;
        }

        if self.bulb.state.name != prev_name {
            self.gatt.adv_name_dirty = true;
        }
        if persists {
            self.storage.mark_dirty(now_ms);
        }

        self.force_frame_tx = true;
        self.refresh_gatt_state();
        self.refresh_gatt_telemetry();
        self.refresh_gatt_frame_at(now_ms);
        self.note_clock(now_ms);
    }

    /// Immediately sample `IO4` (`/VBATT_ADC`) and update filtered battery telemetry.
    pub fn sample_adc_now(&mut self, now_ms: u64) -> BatteryReading {
        let adc_sample = self.hal.read_vbatt_adc_mv();
        let usb = self.hal.is_usb_connected();
        self.refresh_mode_load();
        match adc_sample {
            Ok(adc_mv) => {
                let reading = self.battery.push_sample(
                    adc_mv,
                    now_ms,
                    self.bulb.state.sleep.low_battery_mv,
                    usb,
                );
                self.bulb.set_battery_mv(reading.battery_mv);
                self.bulb.set_charging(reading.charging_detected);
                // A finished charge also tells the gauge what "full" is, which a reset must not undo.
                let finished = self.battery.gauge().charge_finished();
                if reading.battery_pct.abs_diff(self.saved_battery_pct) >= BATTERY_SAVE_STEP_PCT
                    || (finished && !self.charge_finished)
                {
                    self.saved_battery_pct = reading.battery_pct;
                    // A save that is already pending includes the gauge. Don't postpone it.
                    if !self.storage.stats().dirty {
                        self.storage.mark_dirty(now_ms);
                    }
                }
                self.charge_finished = finished;
                self.refresh_gatt_telemetry();
                reading
            }
            Err(_) => {
                self.adc_errors = self.adc_errors.saturating_add(1);
                self.battery.record_sample_error(now_ms);
                self.battery.reading(usb)
            }
        }
    }

    /// Tell the battery monitor what the light mode draws. This renders a whole animation, so do
    /// it only for a mode that is new.
    fn refresh_mode_load(&mut self) {
        let mode = measured_mode(&self.bulb.state);
        if self.measured_mode != mode {
            self.measured_mode = mode;
            self.battery
                .set_mode_led_ma(PatternEngine::average_led_current_ma(&self.bulb.state));
        }
    }

    // Trial edits must not survive rollback, including explicit USB saves and erases.
    fn require_stable_settings(&self) -> Result<(), FlashError> {
        if self.update.on_trial() {
            Err(FlashError::FirmwareOnTrial)
        } else {
            Ok(())
        }
    }

    /// Flush the current configuration immediately to NOR flash.
    pub fn flush_storage_now(&mut self, clean_shutdown: bool) -> Result<u32, FlashError> {
        self.require_stable_settings()?;
        if self.recovery {
            return Err(FlashError::NotInitialized);
        }
        let cfg = self.build_persisted_config(clean_shutdown);
        match self.storage.save(self.hal.flash(), &cfg) {
            Ok(seq) => Ok(seq),
            Err(err) => {
                self.flash_errors = self.flash_errors.saturating_add(1);
                Err(err)
            }
        }
    }

    /// Save settings from the main loop. Returns `true` on success. A failed save is tried again later.
    fn save_deferred(&mut self, clean_shutdown: bool, now_ms: u64) -> bool {
        let saved = self.flush_storage_now(clean_shutdown).is_ok();
        if !saved {
            self.storage.note_failed_save(now_ms);
        }
        saved
    }

    /// Verify flash persistence roundtrip by saving and reloading the latest record.
    pub fn verify_storage_roundtrip(&mut self) -> Result<u32, FlashError> {
        self.require_stable_settings()?;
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
        self.require_stable_settings()?;
        match self.storage.erase_all(self.hal.flash()) {
            Ok(()) => {
                self.recovery = false;
                for slot in &mut self.bulb.presets {
                    if slot.mode == bulb_core::LightMode::Unknown {
                        *slot = bulb_core::PresetSlot::default();
                    }
                }
                Ok(())
            }
            Err(err) => {
                self.flash_errors = self.flash_errors.saturating_add(1);
                Err(err)
            }
        }
    }

    /// Restore factory default state & presets, erase flash, and commit clean defaults.
    pub fn factory_reset(&mut self, now_ms: u64) -> Result<u32, FlashError> {
        self.require_stable_settings()?;
        self.bulb.state = BulbState::default();
        self.bulb.presets = bulb_core::default_presets();
        // Also cancels any running sleep timer or fade, using the default sleep config above.
        self.bulb.apply_command(Command::Wake);
        self.test_led_override = None;
        self.power.set_override(BoostOverride::Auto);
        self.battery.set_gain_permille(1000);
        self.battery
            .reset_gauge(self.bulb.state.battery_capacity_mah);
        self.sample_adc_now(now_ms);
        self.battery.clear_low_cutoff();
        self.apply_command(Command::Identify, now_ms);
        self.gatt.adv_name_dirty = true;
        // If the erase fails, the next deferred save replaces the old settings instead.
        self.storage.mark_dirty(now_ms);
        let released = self.release_owner();
        self.erase_storage_all()?;
        let seq = self.flush_storage_now(true)?;
        released.map(|()| seq)
    }

    /// How long the bulb stays awake after it was last used, and how long it sleeps between two wake
    /// windows. Nobody asked a bulb that is only switched off to sleep, so its settings for sleep
    /// don't apply.
    fn standby_policy(&self) -> (u64, u64) {
        if !self.bulb.is_sleeping {
            return (OFF_DELAY_MS, WAKE_INTERVAL_MS);
        }
        let interval_ms = match self.bulb.state.sleep.ble_wake_interval_secs {
            0 => MAX_WAKE_INTERVAL_MS,
            secs => (u64::from(secs) * 1000).min(MAX_WAKE_INTERVAL_MS),
        };
        (BLE_WAKE_WINDOW_MS, interval_ms)
    }

    fn standby_times(&self, now_ms: u64) -> (u64, u64) {
        let (linger_ms, mut interval_ms) = self.standby_policy();
        if !self.bulb.is_sleeping {
            return (linger_ms, interval_ms);
        }
        if now_ms < self.ignore_usb_until_ms {
            interval_ms = interval_ms.min(self.ignore_usb_until_ms - now_ms);
        }
        let linger_ms = if self.light_sleep_test_pending && now_ms < self.ignore_usb_until_ms {
            CONSOLE_SLEEP_FLUSH_GRACE_MS
        } else {
            linger_ms
        };
        (linger_ms, interval_ms)
    }

    /// Compute the sleep mode the power manager will use when entering sleep.
    pub fn planned_sleep_mode(&self) -> SleepMode {
        let low_batt = self.battery_reading().low_battery_cutoff;
        select_sleep_mode(
            &self.bulb.state.sleep,
            self.bulb.clock_synced,
            self.bulb.local_minute_of_day,
            self.clock_sub_minute_ms,
            low_batt,
        )
    }

    /// Sleep as if no computer were attached, for `hw sleep light`.
    pub fn test_light_sleep(&mut self, ms: u64, now_ms: u64) {
        self.sleep_for_test(now_ms);
        self.ignore_usb_until_ms = now_ms.saturating_add(ms);
        self.light_sleep_test_pending = true;
    }

    fn sleep_for_test(&mut self, now_ms: u64) {
        if !self.bulb.is_sleeping {
            self.apply_command(Command::SleepNow { fade_out_secs: 0 }, now_ms);
        }
    }

    /// Enter deep sleep once, for `hw sleep deep`. Waits briefly (`CONSOLE_SLEEP_FLUSH_GRACE_MS`) so
    /// USB Serial/JTAG finishes transmitting the command acknowledgement.
    pub fn test_deep_sleep(&mut self, ms: u64, now_ms: u64) {
        self.sleep_for_test(now_ms);
        let mode = SleepMode::Deep {
            wake_after_ms: Some(ms),
            low_battery_cutoff: false,
        };
        self.deep_sleep_test = Some((mode, now_ms.saturating_add(CONSOLE_SLEEP_FLUSH_GRACE_MS)));
    }

    /// How long the platform loop waits before the next `step`.
    pub fn step_interval_ms(&self) -> u64 {
        if self.bulb.is_sleeping && !self.hal.is_button_pressed() && !self.button.is_pressed() {
            STANDBY_POLL_INTERVAL_MS
        } else {
            LED_FRAME_INTERVAL_MS
        }
    }

    /// Execute one deterministic firmware loop iteration at monotonic timestamp `now_ms`.
    pub fn step(&mut self, now_ms: u64) -> StepOutcome {
        self.hal.feed_watchdog();
        // No transfer, pending restart or trial means no update deadline to check.
        if self.update.keeps_awake() {
            self.tick_update(now_ms);
        }
        let mut outcome = StepOutcome::default();

        let delta_ms = now_ms.saturating_sub(self.last_tick_ms);
        self.last_tick_ms = now_ms;
        self.restart_if_radio_is_silent(delta_ms);

        // Account for the charge used since the last step, before anything changes the load.
        if core::mem::take(&mut self.light_slept) {
            self.battery.record_light_sleep(delta_ms);
            self.light_sleeps = self.light_sleeps.saturating_add(1);
            self.light_sleep_ms = self.light_sleep_ms.saturating_add(delta_ms);
        } else {
            let lit = self.hal.boost_enabled();
            let led_ma = estimate_led_current_ma(&self.last_rendered_frame);
            self.battery
                .record_load(if lit { led_ma } else { 0 }, delta_ms);
        }

        // 1. Sample and debounce SW1 (IO9)
        let raw_btn = self.hal.is_button_pressed();
        if let Some(ev) = self.button.update(raw_btn, now_ms) {
            outcome.button_event = Some(ev);
            if self.handle_button_event(ev, now_ms) {
                outcome.state_changed = true;
            }
        }

        // Steps 2 and 3 can both put the bulb to sleep, and BLE clients must hear about either.
        let was_sleeping = self.bulb.is_sleeping;
        let prev_power = self.bulb.state.power;

        // 2. Sample battery ADC at <= 1 Hz (respects R15||R16 = 500 kΩ, C15 = 100 nF RC time constant)
        if self.hal.is_usb_connected() {
            self.battery.clear_low_cutoff();
        }
        if self.battery.should_sample(now_ms) {
            let reading = self.sample_adc_now(now_ms);
            outcome.telemetry_updated = true;
            if reading.low_battery_cutoff {
                self.test_led_override = None;
                if !self.bulb.is_sleeping {
                    self.bulb
                        .apply_command(Command::SleepNow { fade_out_secs: 0 });
                    outcome.state_changed = true;
                }
            }
        }

        // 3. Advance VirtualBulb timers, schedule, fade-out, and identify pulses while keeping
        //    real BatteryMonitor authoritative for battery voltage and low-batt cutoff.
        let batt = self.battery_reading();
        if delta_ms > 0 {
            // Suppress VirtualBulb's synthetic discharge & low-batt cutoff; BatteryMonitor is authoritative.
            self.bulb.set_charging(true);
            self.bulb.tick(delta_ms);
            if self.bulb.clock_synced {
                self.clock_sub_minute_ms =
                    (((self.clock_sub_minute_ms as u64).saturating_add(delta_ms)) % 60_000) as u16;
            }
            self.bulb.set_battery_mv(batt.battery_mv);
            self.bulb.set_charging(batt.charging_detected);
        }
        if batt.low_battery_cutoff {
            self.test_led_override = None;
            if !self.bulb.is_sleeping {
                self.bulb
                    .apply_command(Command::SleepNow { fade_out_secs: 0 });
            }
        }
        if self.bulb.is_sleeping != was_sleeping || self.bulb.state.power != prev_power {
            outcome.state_changed = true;
            self.refresh_gatt_state();
            self.force_frame_tx = true;
        }

        self.note_clock(now_ms);

        // 4. Advance TPS61023 5 V boost power sequencer (low-battery cutoff overrides all manual overrides)
        let need_leds = self.needs_led_rail();
        match self.power.step(need_leds, batt.low_battery_cutoff, now_ms) {
            PowerAction::None if self.force_frame_tx && !need_leds && self.power.is_rail_off() => {
                // A wake command publishes its frame immediately. If it expires before
                // boost starts, no blackout or rail transition will clear that preview.
                self.refresh_gatt_frame_from(&[Rgbw::BLACK; LED_COUNT]);
                self.force_frame_tx = false;
            }
            PowerAction::None => {}
            PowerAction::EnableBoost => {
                self.hal.set_led_data_idle_low();
                self.hal.set_boost_enable(true);
                self.force_frame_tx = true;
            }
            PowerAction::BlackoutBeforeBoostOff => {
                encode_black_spi(&mut self.spi_buf);
                if self.hal.transmit_led_spi(&self.spi_buf).is_err() {
                    self.led_tx_errors = self.led_tx_errors.saturating_add(1);
                } else {
                    self.frames_transmitted = self.frames_transmitted.saturating_add(1);
                    self.last_rendered_frame = [Rgbw::BLACK; LED_COUNT];
                    outcome.led_frame_sent = true;
                }
                self.hal.set_led_data_idle_low();
                self.refresh_gatt_frame_from(&self.last_rendered_frame.clone());
            }
            PowerAction::DisableBoost => {
                self.hal.set_led_data_idle_low();
                self.hal.set_boost_enable(false);
                self.last_rendered_frame = [Rgbw::BLACK; LED_COUNT];
                self.refresh_gatt_frame_from(&self.last_rendered_frame.clone());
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
            match self.hal.transmit_led_spi(&self.spi_buf) {
                Ok(()) => {
                    self.frames_transmitted = self.frames_transmitted.saturating_add(1);
                    self.last_rendered_frame = frame;
                    self.refresh_gatt_frame_from(&frame);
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

        // 7. Debounced NOR flash persistence commit. Firmware on trial saves nothing, because the
        //    version it may go back to might not understand what it saved.
        if self.storage.should_flush(now_ms) && !self.update.on_trial() {
            outcome.flash_committed = self.save_deferred(false, now_ms);
        }

        // 8. Sleep if the LED rail is off and nobody uses the bulb.
        // Emergency low-battery cutoff always overrides any pending sleep test.
        let low_batt = self.battery_reading().low_battery_cutoff;
        if low_batt {
            self.deep_sleep_test = None;
            self.light_sleep_test_pending = false;
        }
        let planned = if low_batt {
            self.planned_sleep_mode()
        } else {
            match self.deep_sleep_test {
                Some((mode, at_ms)) if now_ms >= at_ms => mode,
                _ => self.planned_sleep_mode(),
            }
        };
        let button_busy = raw_btn || self.button.is_pressed();
        let mode = match planned {
            SleepMode::Deep { .. } => Some(planned),
            SleepMode::Light { .. } => {
                // Keep BLE/USB drivers off while SW1 is still debouncing/held (so BleConnector
                // init never stalls a short press from sleep, even across a scheduled window
                // boundary, and ignored presses under `sleep button off` never spin up drivers).
                // `button_busy` below keeps the chip out of sleep until press and release finish.
                let in_use = !self.power.is_rail_off()
                    || outcome.state_changed
                    || self.ble_stats.connected
                    || self.update.keeps_awake()
                    || (self.hal.is_usb_connected() && now_ms >= self.ignore_usb_until_ms);
                let defer_wake = button_busy && !in_use;
                let (linger_ms, interval_ms) = self.standby_times(now_ms);
                let sched_ms = compute_schedule_wake_ms(
                    &self.bulb.state.sleep,
                    self.bulb.clock_synced,
                    self.bulb.local_minute_of_day,
                    self.clock_sub_minute_ms,
                );
                let sleep_ms =
                    self.standby
                        .step(now_ms, in_use, defer_wake, linger_ms, interval_ms);
                if !self.standby.is_awake() {
                    // Drivers stopped. A short interval can restart them before the save
                    // debounce expires, even if the chip has not entered light sleep yet.
                    self.light_sleep_test_pending = false;
                }
                // Keep polling until step 7 saves a late edit or gauge checkpoint. A failed
                // save enters backoff and permits sleep. Trial firmware cannot save.
                sleep_ms
                    .filter(|_| self.update.on_trial() || !self.storage.has_unsaved(now_ms))
                    .map(|ms| SleepMode::Light {
                        wake_after_ms: Some(sched_ms.map_or(ms, |schedule| schedule.min(ms))),
                    })
            }
        };
        if let Some(mode) = mode.filter(|m| {
            self.power.is_rail_off()
                && (!button_busy
                    || matches!(
                        m,
                        SleepMode::Deep {
                            low_battery_cutoff: true,
                            ..
                        }
                    ))
        }) {
            if let SleepMode::Deep {
                wake_after_ms,
                low_battery_cutoff,
            } = mode
            {
                // The chip restarts from deep sleep. RTC RAM keeps the sleep and the clock without
                // flash wear, and flash only needs settings that changed. Allow one bounded
                // last-chance retry before non-emergency deep sleep so a recovered flash error
                // does not drop pending settings across reset. Firmware on trial saves nothing and
                // must not consume the final retry budget either.
                if !self.update.on_trial() {
                    let should_save = if self.storage.has_unsaved(now_ms) {
                        true
                    } else if !low_battery_cutoff && self.storage.has_final_deep_sleep_retry(now_ms)
                    {
                        self.storage.note_final_deep_sleep_retry_used();
                        true
                    } else {
                        false
                    };
                    if should_save && self.save_deferred(true, now_ms) {
                        outcome.flash_committed = true;
                    }
                }
                let retention = SleepRetention {
                    is_sleeping: true,
                    low_battery_cutoff,
                    clock_synced: !self.recovery && self.bulb.clock_synced,
                    local_minute_of_day: self.bulb.local_minute_of_day,
                    sub_minute_ms: self.clock_sub_minute_ms,
                    sleep_duration_ms: wake_after_ms.unwrap_or(0).min(u32::MAX as u64) as u32,
                    stop_timer: if self.recovery {
                        0
                    } else {
                        self.battery.gauge().stop_timer()
                    },
                    battery: (!self.recovery).then(|| self.battery.gauge().checkpoint()),
                };
                self.hal.save_sleep_retention(Some(retention));
                self.deep_sleep_test = None;
            }
            let wake = self.hal.enter_sleep(mode);
            outcome.sleep_entered = Some(mode);
            outcome.wake_event = Some(wake);
            self.light_slept = matches!(wake, WakeEvent::Button | WakeEvent::Timer);
        }

        outcome.adv_name_changed = self.gatt.adv_name_dirty;
        outcome
    }

    /// Nobody can reach a bulb whose radio should advertise and doesn't. This runs before the rest of
    /// a step, so `delta_ms` is not time spent asleep.
    /// Save any dirty settings and request a controlled chip reset when the BLE controller is
    /// wedged (for example if an HCI shutdown command never completes so dropping `BleConnector`
    /// would leave `esp-radio`'s `PACKET_IN_FLIGHT` stuck).
    pub fn request_radio_restart(&mut self) {
        self.radio_silent_ms = 0;
        if !self.update.on_trial() && self.storage.is_initialized() && self.storage.stats().dirty {
            let _ = self.flush_storage_now(false);
        }
        self.hal.request_reboot();
    }

    fn restart_if_radio_is_silent(&mut self, delta_ms: u64) {
        let silent = self.radio_seen
            && self.should_ble_advertise()
            && !self.ble_stats.connected
            && !self.ble_stats.advertising;
        self.radio_silent_ms = if silent {
            self.radio_silent_ms + delta_ms
        } else {
            0
        };
        if self.radio_silent_ms >= RADIO_START_TIMEOUT_MS {
            self.request_radio_restart();
        }
    }

    /// Run a non-destructive built-in hardware & firmware self-check (exposed as `diag selfcheck`).
    pub fn run_selfcheck(&mut self, now_ms: u64) -> SelfCheckReport {
        let batt = self.sample_adc_now(now_ms);
        let adc_plausible = batt.last_sample_ok
            && batt.battery_mv >= BATT_PLAUSIBLE_MIN_MV
            && batt.battery_mv <= BATT_PLAUSIBLE_MAX_MV;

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

        // Verify NOR flash readability and that boot scan succeeded
        let storage_ok = self.storage.is_initialized() && {
            let mut probe = StorageManager::new();
            probe.load(self.hal.flash()).is_ok()
        };

        SelfCheckReport {
            adc_mv: if batt.last_sample_ok {
                batt.last_adc_mv
            } else {
                0
            },
            battery_mv: if batt.last_sample_ok {
                batt.battery_mv
            } else {
                0
            },
            adc_plausible,
            led_encoder_ok,
            protocol_ok,
            power_limit_ok,
            storage_ok,
            adv_packet_ok,
        }
    }

    fn needs_led_rail(&self) -> bool {
        if self.battery_reading().low_battery_cutoff {
            return false;
        }
        if let Some(override_mode) = self.test_led_override {
            return !matches!(override_mode, TestLedMode::All(c) if c == Rgbw::BLACK);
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
        if let Some(mode) = self.test_led_override {
            let mut frame = match mode {
                TestLedMode::All(color) => [color; LED_COUNT],
                TestLedMode::Single { index, color } => {
                    let mut f = [Rgbw::BLACK; LED_COUNT];
                    if index < LED_COUNT {
                        f[index] = color;
                    }
                    f
                }
                TestLedMode::SerpentineWalk { started_ms } => {
                    let step = ((now_ms.saturating_sub(started_ms)) / TEST_WALK_STEP_MS) as usize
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

    fn handle_button_event(&mut self, ev: ButtonEvent, now_ms: u64) -> bool {
        // Without wake on button, only a factory reset wakes the bulb. It is the way out for someone who
        // can't reach it any other way.
        if self.bulb.is_sleeping
            && !self.bulb.state.sleep.wake_on_button
            && ev != ButtonEvent::FactoryReset
        {
            return false;
        }
        match ev {
            ButtonEvent::ShortPress => {
                if self.bulb.is_sleeping {
                    self.apply_command(Command::Wake, now_ms);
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
                let _ = self.factory_reset(now_ms);
            }
        }
        true
    }

    /// Local time in milliseconds since midnight, if the bulb knows it.
    pub fn clock_ms_of_day(&self) -> Option<u32> {
        self.bulb.clock_synced.then(|| {
            u32::from(self.bulb.local_minute_of_day) * 60_000 + u32::from(self.clock_sub_minute_ms)
        })
    }

    /// Save the clock for after a restart, if it is time to or the light was switched.
    pub(crate) fn note_clock(&mut self, now_ms: u64) {
        // The RTC note also restores power. Preserve the previous note through rollback.
        if self.recovery || self.update.on_trial() {
            return;
        }
        let Some(ms_of_day) = self.clock_ms_of_day() else {
            return;
        };
        // A restart ends a fade-out, so the bulb must come back dark.
        let lit = self.bulb.state.power && self.bulb.fade_remaining_ms == 0;
        if self.clock_noted.is_none_or(|(at_ms, was_lit)| {
            lit != was_lit || now_ms.saturating_sub(at_ms) >= CLOCK_NOTE_INTERVAL_MS
        }) {
            self.hal.save_clock(Some(KeptClock { ms_of_day, lit }));
            self.clock_noted = Some((now_ms, lit));
        }
    }

    fn build_persisted_config(&self, clean_shutdown: bool) -> PersistedConfig {
        PersistedConfig {
            state: self.bulb.state,
            presets: self.bulb.presets,
            boot_count: self.boot_count,
            adc_gain_permille: self.battery.gain_permille(),
            clean_shutdown,
            battery: Some(self.battery.gauge().checkpoint()),
        }
    }

    fn refresh_gatt_state(&mut self) {
        if let Ok(n) = encode_state(&self.bulb.state, &mut self.gatt.state_buf) {
            self.gatt.state_len = n;
            self.gatt.state_dirty = true;
            self.gatt.state_seq = self.gatt.state_seq.wrapping_add(1);
        }
    }

    fn refresh_gatt_telemetry(&mut self) {
        let t = self.telemetry();
        if encode_telemetry(&t, &mut self.gatt.telemetry_buf).is_ok() {
            self.gatt.telemetry_dirty = true;
            self.gatt.telemetry_seq = self.gatt.telemetry_seq.wrapping_add(1);
        }
    }

    fn refresh_gatt_frame_at(&mut self, now_ms: u64) {
        let frame = if self.needs_led_rail() {
            self.compute_active_frame(now_ms)
        } else {
            [Rgbw::BLACK; LED_COUNT]
        };
        self.refresh_gatt_frame_from(&frame);
    }

    /// Publish `frame` unless it is the one clients already have.
    fn refresh_gatt_frame_from(&mut self, frame: &[Rgbw; LED_COUNT]) {
        let mut buf = self.gatt.frame_buf;
        if encode_frame(frame, &mut buf).is_ok() && buf != self.gatt.frame_buf {
            self.gatt.frame_buf = buf;
            self.gatt.frame_dirty = true;
            self.gatt.frame_seq = self.gatt.frame_seq.wrapping_add(1);
        }
    }
}
