//! Rev A board simulator HAL (`VirtualPcbHal`).
//!
//! Models the real Rev A schematic (`pcb/controller/controller.kicad_pcb` & `pcb/leds/leds.kicad_pcb`):
//! - `IO6` (`/BOOST_EN`) -> `U5` (`TPS61023` 5 V boost with 8 ms soft-start settle verification)
//! - `IO7` (`/LED_OUT_3V3`) -> `U2` (`SN74LV1T34`) -> 9× `SKC6812RGBW-WS` electrical waveform decoder
//! - `IO4` (`/VBATT_ADC`) -> `R16` (1 MΩ) / `R15` (1 MΩ) + `C15` (100 nF) + 12-bit ESP32-C3 ADC model
//! - `IO9` (`SW1`) -> mechanical tactile switch with optional contact bounce injection
//! - `U1` (`BQ25302` CC/CV charge to 4.1 V) + `Q1`/`D1` power path + `U6` (`XB7608AJ` 2.4 V hard cutoff)
//! - Internal 4 MiB SPI NOR flash (`bulb_cfg` partition via [`VirtualNorFlash`])
//! - Light sleep, which stops the firmware until a timer or `SW1` ends it, and which the chip
//!   refuses while the radio or the USB console holds a wake lock

use bulb_core::hardware::LED_RAIL_MV;
use bulb_core::{
    estimate_led_current_ma, estimate_total_current_ma, Rgbw, CHARGE_CURRENT_MA,
    CHARGE_TERMINATION_MA, CHARGE_VOLTAGE_MV, CONTROLLER_ACTIVE_MA, CONTROLLER_LIGHT_SLEEP_UA,
    CONTROLLER_SLEEP_UA, LED_COUNT,
};
use bulb_fw_core::clock::{ClockNote, KeptClock};
use bulb_fw_core::{
    decode_and_verify_spi_waveform, BoardHal, CrashRecord, DecodedWaveform, HalError, ResetReason,
    SleepMode, SleepRetention, UpdateHal, WakeEvent, WaveformError, BOOST_SETTLE_MS, SK6812_SPI_HZ,
};
use serde::{Deserialize, Serialize};

use crate::nor_flash::VirtualNorFlash;
use crate::update_flash::VirtualUpdateFlash;

/// Period of the 136 kHz slow clock in microseconds with 19 fractional bits, as the chip measures it.
const SLOW_CLOCK_PERIOD: u32 = 3_855_058;

/// Open-circuit voltage (mV) at every 5% of charge of the Samsung 50E on the Rev A test board, from a
/// recorded discharge between 85% and 28% and published data outside of it (Popp 2024). The fuel
/// gauge assumes a different curve.
const CELL_OCV_MV: [u32; 21] = [
    2650, 3031, 3246, 3356, 3464, 3520, 3575, 3615, 3658, 3691, 3734, 3793, 3839, 3893, 3927, 3977,
    4036, 4080, 4105, 4147, 4185,
];
/// Slow polarization of the cell: time constant (s) and the resistance it adds in the end (ohm).
const POLARIZATION_TAU_S: f64 = 2000.0;
const POLARIZATION_OHM: f64 = 0.05;
/// Voltage below the regulation voltage at which `BQ25302` starts a new charge.
const RECHARGE_BELOW_MV: f64 = 160.0;

/// Time from starting the radio and the USB console until apps and computers can find the bulb.
const DRIVER_START_MS: u64 = 300;

/// Microvolts the open-circuit voltage would move over a full charge at its slope at `ocv_uv`.
fn ocv_slope_uv(ocv_uv: u32) -> u128 {
    let above = CELL_OCV_MV
        .iter()
        .position(|&mv| mv * 1000 > ocv_uv)
        .unwrap_or(CELL_OCV_MV.len() - 1)
        .max(1);
    u128::from(CELL_OCV_MV[above] - CELL_OCV_MV[above - 1]) * 1000 * 20
}

/// Hardware rule violation caught by the virtual PCB monitor (must be empty in nominal runs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HardwareViolation {
    /// Firmware transmitted LED data on `IO7` while `BOOST_EN` (`IO6`) was LOW.
    LedDataWhileBoostOff { time_ms: u64 },
    /// Firmware transmitted LED data before TPS61023 5 V rail finished soft-start settling.
    LedDataBeforeBoostSettled { time_ms: u64, elapsed_ms: u64 },
    /// SKC6812RGBW-WS SPI waveform violated electrical timing or bit count specification.
    Sk6812WaveformInvalid { time_ms: u64, detail: String },
    /// `LED_DATA` was not driven idle LOW before cutting `BOOST_EN` (risks back-powering U2).
    BoostDisabledWhileDataActive { time_ms: u64 },
    /// Battery dropped below XB7608AJ hard protection cutoff (~2.4 V).
    Xb7608HardCutoffTriggered { time_ms: u64, battery_mv: u16 },
}

/// Logged hardware sleep transition for verification assertions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SleepRecord {
    pub time_ms: u64,
    pub mode: SleepMode,
    pub wake_event: WakeEvent,
}

/// Snapshot of physical PCB measurements exposed to tests and the HTTP `/api/hardware` endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PcbTelemetrySnapshot {
    pub time_ms: u64,
    pub boost_en_io6: bool,
    pub boost_vout_mv: u16,
    pub led_data_idle_low: bool,
    pub battery_ocv_mv: u16,
    pub battery_terminal_mv: u16,
    pub adc_pin_io4_mv: u16,
    pub usb_vbus_present: bool,
    pub usb_host_attached: bool,
    pub button_io9_pressed: bool,
    pub physical_leds: [Rgbw; LED_COUNT],
    pub physical_led_5v_ma: u16,
    pub total_battery_ma: u16,
    pub last_reset_low_us: Option<u32>,
    pub last_t0h_ns: Option<u32>,
    pub last_t1h_ns: Option<u32>,
    pub watchdog_feeds: u32,
    pub flash_erases: u32,
    pub flash_writes: u32,
    pub flash_nor_violations: u32,
    pub sleep_count: usize,
    pub violations: Vec<HardwareViolation>,
}

/// Simulated Rev A PCB HAL implementation.
#[derive(Debug, Clone)]
pub struct VirtualPcbHal {
    pub now_ms: u64,
    pub reset_reason: ResetReason,
    // Power & boost
    boost_en: bool,
    boost_enabled_at_ms: Option<u64>,
    last_boost_disabled_at_ms: Option<u64>,
    led_data_idle_low: bool,
    // Physical SK6812RGBW LEDs latched from decoded SPI waveforms
    physical_leds: [Rgbw; LED_COUNT],
    last_decoded_waveform: Option<DecodedWaveform>,
    last_black_frame_at_ms: Option<u64>,
    // Battery / power-path model
    /// Open-circuit battery voltage in microvolts (e.g. 4_050_000 = 4.05 V).
    pub battery_ocv_uv: u32,
    /// Fractional microvolt accumulator so small 60 FPS ticks do not truncate to 0 uV.
    battery_ocv_uv_rem: u64,
    last_usb_vbus_present: bool,
    /// Slow voltage offset left by recent charging or discharging, in mV.
    polarization_mv: f64,
    charge_finished: bool,
    /// When the wake timer restarts the chip from the deep sleep that it is in now.
    deep_sleep_until_ms: Option<u64>,
    /// When the wake timer ends the light sleep that stops the firmware now.
    light_sleep_until_ms: Option<u64>,
    /// Current the USB supply lets the charger use, in mA.
    pub charge_current_ma: u16,
    /// Battery pack capacity in mAh for charge and discharge calculation.
    pub battery_capacity_mah: u16,
    /// Cell + wire internal resistance in milliohms (sag under load).
    pub battery_internal_mohm: u16,
    /// Simulated ADC offset error in mV (0 = ideal eFuse calibration).
    pub adc_offset_mv: i16,
    /// Simulated ADC deterministic noise amplitude in mV (0 = noiseless).
    pub adc_noise_mv: u16,
    /// RC filter state on C15 (100 nF) in mV.
    c15_voltage_mv: f64,
    /// USB 5V VBUS present (powers BQ25302 & switches Q1 power path).
    pub usb_vbus_present: bool,
    /// USB Serial/JTAG host enumerated (subset of usb_vbus_present).
    pub usb_host_attached: bool,
    /// Next ADC read fails with error if true (fault injection).
    pub inject_adc_error: bool,
    /// Next SPI LED transfer fails with error if true (fault injection).
    pub inject_led_tx_error: bool,
    // Button IO9
    pub button_pressed: bool,
    /// When the radio and the USB console started. They hold wake locks.
    drivers_since_ms: Option<u64>,
    /// The radio stays silent once it was stopped (fault injection).
    pub radio_restart_fails: bool,
    /// Another driver holds a wake lock and never lets go (fault injection).
    pub stuck_wake_lock: bool,
    // Sleep behavior & RTC-retained RAM
    pub sleep_log: Vec<SleepRecord>,
    pub light_sleep_ms: u64,
    pub rtc_retention: Option<SleepRetention>,
    pub rtc_crash: Option<CrashRecord>,
    // Flash
    flash: VirtualNorFlash,
    /// App slots, boot selection and owner.
    pub updates: VirtualUpdateFlash,
    // Counters & violations
    pub watchdog_feeds: u32,
    pub reboot_count: u32,
    pub violations: Vec<HardwareViolation>,
    noise_lfsr: u32,
    // Clock
    pub clock_note: ClockNote,
    /// Count of the RTC timer. Losing power sets it to zero.
    pub rtc_ticks: f64,
    /// How much faster than measured the RTC timer runs, in percent.
    pub rtc_drift_pct: f64,
}

impl Default for VirtualPcbHal {
    fn default() -> Self {
        Self::new(VirtualNorFlash::new(4))
    }
}

impl VirtualPcbHal {
    pub fn new(flash: VirtualNorFlash) -> Self {
        Self {
            now_ms: 0,
            reset_reason: ResetReason::PowerOn,
            boost_en: false,
            boost_enabled_at_ms: None,
            last_boost_disabled_at_ms: None,
            led_data_idle_low: true,
            physical_leds: [Rgbw::BLACK; LED_COUNT],
            last_decoded_waveform: None,
            last_black_frame_at_ms: None,
            battery_ocv_uv: 4_050_000,
            battery_ocv_uv_rem: 0,
            last_usb_vbus_present: false,
            polarization_mv: 0.0,
            charge_finished: false,
            deep_sleep_until_ms: None,
            light_sleep_until_ms: None,
            charge_current_ma: CHARGE_CURRENT_MA,
            battery_capacity_mah: 5_000,
            battery_internal_mohm: 170,
            adc_offset_mv: 0,
            adc_noise_mv: 0,
            c15_voltage_mv: 2_025.0,
            usb_vbus_present: false,
            usb_host_attached: false,
            inject_adc_error: false,
            inject_led_tx_error: false,
            button_pressed: false,
            drivers_since_ms: Some(0),
            radio_restart_fails: false,
            stuck_wake_lock: false,
            sleep_log: Vec::new(),
            light_sleep_ms: 0,
            rtc_retention: None,
            rtc_crash: None,
            flash,
            updates: VirtualUpdateFlash::default(),
            watchdog_feeds: 0,
            reboot_count: 0,
            violations: Vec::new(),
            noise_lfsr: 0xACE1_1234,
            clock_note: ClockNote::default(),
            rtc_ticks: 0.0,
            rtc_drift_pct: 0.0,
        }
    }

    pub fn flash_ref(&self) -> &VirtualNorFlash {
        &self.flash
    }

    /// A running driver holds one, and the chip then refuses light sleep.
    pub fn wake_lock_held(&self) -> bool {
        self.drivers_since_ms.is_some() || self.stuck_wake_lock
    }

    /// Start or stop the radio and the USB console, as their tasks do between two steps of the main
    /// loop.
    pub fn set_drivers(&mut self, running: bool) {
        if running != self.drivers_since_ms.is_some() {
            self.drivers_since_ms = running.then_some(self.now_ms);
        }
    }

    /// The drivers are running and ready. After a start of the bulb they are ready at once.
    fn drivers_up(&self) -> bool {
        self.drivers_since_ms
            .is_some_and(|since| since == 0 || self.now_ms - since >= DRIVER_START_MS)
    }

    pub(crate) fn radio_up(&self) -> bool {
        self.drivers_up() && !(self.radio_restart_fails && self.drivers_since_ms != Some(0))
    }

    /// Time until the wake timer ends the current light sleep. `None` while the firmware runs.
    pub fn light_sleep_remaining_ms(&self) -> Option<u64> {
        self.light_sleep_until_ms
            .map(|until| until.saturating_sub(self.now_ms))
    }

    /// The firmware runs on. Only a model of the chip can do that after deep sleep.
    pub fn end_sleep(&mut self) {
        self.light_sleep_until_ms = None;
        self.deep_sleep_until_ms = None;
    }

    /// Time until the wake timer restarts the chip from deep sleep. `None` outside of it.
    pub fn deep_sleep_remaining_ms(&self) -> Option<u64> {
        self.deep_sleep_until_ms
            .map(|until| until.saturating_sub(self.now_ms))
    }

    /// Physical LEDs currently latched on the 3×3 LED board (black if 5 V boost is off).
    pub fn physical_leds(&self) -> [Rgbw; LED_COUNT] {
        if self.boost_en {
            self.physical_leds
        } else {
            [Rgbw::BLACK; LED_COUNT]
        }
    }

    pub fn last_decoded_waveform(&self) -> Option<DecodedWaveform> {
        self.last_decoded_waveform
    }

    pub fn last_black_frame_at_ms(&self) -> Option<u64> {
        self.last_black_frame_at_ms
    }

    pub fn last_boost_disabled_at_ms(&self) -> Option<u64> {
        self.last_boost_disabled_at_ms
    }

    /// Set open-circuit battery voltage immediately (updates C15 RC cap to settled value).
    pub fn set_battery_ocv_mv(&mut self, mv: u16) {
        self.battery_ocv_uv = (mv.clamp(2_000, 4_250) as u32) * 1_000;
        self.battery_ocv_uv_rem = 0;
        self.polarization_mv = 0.0;
        self.c15_voltage_mv = (self.battery_terminal_mv() as f64) / 2.0;
    }

    /// Continue with the battery and supply of `old`, which a reset of the controller leaves alone.
    pub fn keep_power_from(&mut self, old: &Self) {
        self.battery_ocv_uv = old.battery_ocv_uv;
        self.polarization_mv = old.polarization_mv;
        self.charge_finished = old.charge_finished;
        self.battery_capacity_mah = old.battery_capacity_mah;
        self.battery_internal_mohm = old.battery_internal_mohm;
        self.charge_current_ma = old.charge_current_ma;
        self.usb_vbus_present = old.usb_vbus_present;
        self.last_usb_vbus_present = old.usb_vbus_present;
        self.usb_host_attached = old.usb_host_attached;
        // The filter in front of the ADC settles while the controller boots.
        self.c15_voltage_mv = f64::from(self.battery_terminal_mv()) / 2.0;
    }

    /// Battery voltage without the drop across its resistance.
    fn battery_rest_mv(&self) -> f64 {
        f64::from(self.battery_ocv_uv) / 1000.0 + self.polarization_mv
    }

    /// `BQ25302` output: constant current until the battery reaches the regulation voltage, then
    /// whatever holds it there until the current falls to the termination level.
    fn charger_current_ma(&self) -> f64 {
        if self.charge_finished {
            return 0.0;
        }
        let headroom_mv = f64::from(CHARGE_VOLTAGE_MV) - self.battery_rest_mv();
        (headroom_mv * 1000.0 / f64::from(self.battery_internal_mohm.max(1)))
            .clamp(0.0, f64::from(self.charge_current_ma))
    }

    /// Current leaving the battery (mA). Q1 disconnects the load from it on USB power.
    fn battery_current_ma(&self) -> f64 {
        if self.usb_vbus_present {
            -self.charger_current_ma()
        } else if self.light_sleep_until_ms.is_some() {
            f64::from(CONTROLLER_LIGHT_SLEEP_UA) / 1000.0
        } else if self.deep_sleep_until_ms.is_some() {
            f64::from(CONTROLLER_SLEEP_UA) / 1000.0
        } else {
            f64::from(self.total_battery_current_ma())
        }
    }

    /// Instantaneous battery terminal voltage (`V_ocv + V_polarization - I_batt * R_int`).
    pub fn battery_terminal_mv(&self) -> u16 {
        let drop_mv = self.battery_current_ma() * f64::from(self.battery_internal_mohm) / 1000.0;
        (self.battery_rest_mv() - drop_mv)
            .round()
            .clamp(2_000.0, 4_250.0) as u16
    }

    /// Instantaneous 5 V boost rail output voltage (mV), modeling TPS61023 soft-start ramp.
    pub fn boost_vout_mv(&self) -> u16 {
        if !self.boost_en {
            return 0;
        }
        let elapsed = self
            .boost_enabled_at_ms
            .map(|t| self.now_ms.saturating_sub(t))
            .unwrap_or(BOOST_SETTLE_MS);
        if elapsed >= BOOST_SETTLE_MS {
            LED_RAIL_MV
        } else {
            (u64::from(LED_RAIL_MV) * elapsed / BOOST_SETTLE_MS) as u16
        }
    }

    /// Instantaneous battery-side current draw (mA) based on physical latched LEDs & boost state.
    pub fn total_battery_current_ma(&self) -> u16 {
        if !self.boost_en {
            return CONTROLLER_ACTIVE_MA;
        }
        let leds = self.physical_leds();
        estimate_total_current_ma(&leds)
    }

    /// Let the RTC timer count for `ms`.
    pub(crate) fn advance_rtc(&mut self, ms: u64) {
        let ticks_per_ms = f64::from(1u32 << 19) * 1000.0 / f64::from(SLOW_CLOCK_PERIOD);
        self.rtc_ticks += ms as f64 * ticks_per_ms * (1.0 + self.rtc_drift_pct / 100.0);
    }

    /// Advance the board model (battery charge/discharge + C15 RC filter) by `delta_ms`.
    pub fn advance_model(&mut self, delta_ms: u64) {
        self.now_ms = self.now_ms.saturating_add(delta_ms);
        self.advance_rtc(delta_ms);
        if delta_ms == 0 {
            return;
        }

        // Reset fractional remainder whenever charge/discharge direction changes.
        if self.usb_vbus_present != self.last_usb_vbus_present {
            self.battery_ocv_uv_rem = 0;
            self.last_usb_vbus_present = self.usb_vbus_present;
        }

        if !self.usb_vbus_present
            || self.battery_rest_mv() < f64::from(CHARGE_VOLTAGE_MV) - RECHARGE_BELOW_MV
        {
            self.charge_finished = false;
        } else if self.charger_current_ma() < f64::from(CHARGE_TERMINATION_MA) {
            self.charge_finished = true;
        }

        // Integrate battery OCV with remainder accumulation so 60 FPS ticks do not truncate to 0 uV.
        let cap = self.battery_capacity_mah.max(500) as u128;
        let den = cap * 3_600_000 * 1000;
        if self.light_sleep_until_ms.is_some() {
            self.light_sleep_ms += delta_ms;
        }
        // Use the same mode-specific current for discharge, polarization, C15, and terminal V.
        let current_ua = self.battery_current_ma() * 1000.0;
        let num = current_ua.abs() as u128 * (delta_ms as u128) * ocv_slope_uv(self.battery_ocv_uv)
            + self.battery_ocv_uv_rem as u128;
        let delta_uv = (num / den).min(u32::MAX as u128) as u32;
        self.battery_ocv_uv_rem = (num % den) as u64;
        self.battery_ocv_uv = if current_ua < 0.0 {
            self.battery_ocv_uv.saturating_add(delta_uv).min(4_200_000)
        } else {
            self.battery_ocv_uv.saturating_sub(delta_uv).max(2_200_000)
        };
        let settled_mv = -current_ua / 1000.0 * POLARIZATION_OHM;
        self.polarization_mv += (settled_mv - self.polarization_mv)
            * (1.0 - (-(delta_ms as f64) / 1000.0 / POLARIZATION_TAU_S).exp());

        // Update C15 (100 nF) + R15||R16 (500 kΩ) RC low-pass filter (tau = 50 ms)
        let target_adc_mv = (self.battery_terminal_mv() as f64) / 2.0;
        let alpha = 1.0 - (-(delta_ms as f64) / 50.0).exp();
        self.c15_voltage_mv += (target_adc_mv - self.c15_voltage_mv) * alpha;

        // Check XB7608AJ 2.4 V hard cutoff
        let term_mv = self.battery_terminal_mv();
        if term_mv < 2_400 {
            self.violations
                .push(HardwareViolation::Xb7608HardCutoffTriggered {
                    time_ms: self.now_ms,
                    battery_mv: term_mv,
                });
        }
    }

    /// Capture a structured snapshot of all simulated PCB rails, pins, and stats.
    pub fn snapshot(&self) -> PcbTelemetrySnapshot {
        let leds = self.physical_leds();
        PcbTelemetrySnapshot {
            time_ms: self.now_ms,
            boost_en_io6: self.boost_en,
            boost_vout_mv: self.boost_vout_mv(),
            led_data_idle_low: self.led_data_idle_low,
            battery_ocv_mv: (self.battery_ocv_uv / 1000) as u16,
            battery_terminal_mv: self.battery_terminal_mv(),
            adc_pin_io4_mv: self.c15_voltage_mv.round().clamp(0.0, 3300.0) as u16,
            usb_vbus_present: self.usb_vbus_present,
            usb_host_attached: self.usb_host_attached,
            button_io9_pressed: self.button_pressed,
            physical_leds: leds,
            physical_led_5v_ma: estimate_led_current_ma(&leds),
            total_battery_ma: self.total_battery_current_ma(),
            last_reset_low_us: self.last_decoded_waveform.map(|w| w.reset_low_us),
            last_t0h_ns: self.last_decoded_waveform.map(|w| w.min_t0h_ns),
            last_t1h_ns: self.last_decoded_waveform.map(|w| w.min_t1h_ns),
            watchdog_feeds: self.watchdog_feeds,
            flash_erases: self.flash.total_erases(),
            flash_writes: self.flash.write_ops(),
            flash_nor_violations: self.flash.nor_violations(),
            sleep_count: self.sleep_log.len(),
            violations: self.violations.clone(),
        }
    }

    fn next_noise_mv(&mut self) -> i32 {
        if self.adc_noise_mv == 0 {
            return 0;
        }
        let bit = (self.noise_lfsr
            ^ (self.noise_lfsr >> 2)
            ^ (self.noise_lfsr >> 3)
            ^ (self.noise_lfsr >> 5))
            & 1;
        self.noise_lfsr = (self.noise_lfsr >> 1) | (bit << 31);
        let span = (self.adc_noise_mv as u32) * 2 + 1;
        ((self.noise_lfsr % span) as i32) - (self.adc_noise_mv as i32)
    }
}

impl BoardHal for VirtualPcbHal {
    type Flash = VirtualNorFlash;

    fn set_boost_enable(&mut self, enabled: bool) {
        if enabled && !self.boost_en {
            self.boost_enabled_at_ms = Some(self.now_ms);
        } else if !enabled && self.boost_en {
            if !self.led_data_idle_low {
                self.violations
                    .push(HardwareViolation::BoostDisabledWhileDataActive {
                        time_ms: self.now_ms,
                    });
            }
            self.boost_enabled_at_ms = None;
            self.last_boost_disabled_at_ms = Some(self.now_ms);
            self.physical_leds = [Rgbw::BLACK; LED_COUNT];
        }
        self.boost_en = enabled;
    }

    fn boost_enabled(&self) -> bool {
        self.boost_en
    }

    fn set_led_data_idle_low(&mut self) {
        self.led_data_idle_low = true;
    }

    fn transmit_led_spi(&mut self, spi_bytes: &[u8]) -> Result<(), HalError> {
        if self.inject_led_tx_error {
            self.inject_led_tx_error = false;
            return Err(HalError::LedTransferFailed);
        }

        if !self.boost_en {
            self.violations
                .push(HardwareViolation::LedDataWhileBoostOff {
                    time_ms: self.now_ms,
                });
        } else if let Some(en_ts) = self.boost_enabled_at_ms {
            let elapsed = self.now_ms.saturating_sub(en_ts);
            if elapsed < BOOST_SETTLE_MS {
                self.violations
                    .push(HardwareViolation::LedDataBeforeBoostSettled {
                        time_ms: self.now_ms,
                        elapsed_ms: elapsed,
                    });
            }
        }

        let ends_high = spi_bytes.last().is_some_and(|&b| (b & 1) != 0);
        match decode_and_verify_spi_waveform(spi_bytes, SK6812_SPI_HZ) {
            Ok(decoded) => {
                self.physical_leds = decoded.leds;
                self.last_decoded_waveform = Some(decoded);
                let is_all_black = decoded.leds.iter().all(|&c| c == Rgbw::BLACK);
                if is_all_black {
                    self.last_black_frame_at_ms = Some(self.now_ms);
                }
                // Non-black frames (or a waveform ending HIGH) require an explicit blackout or
                // `set_led_data_idle_low()` before cutting the 5 V boost rail.
                self.led_data_idle_low = is_all_black && !ends_high;
                Ok(())
            }
            Err(err) => {
                if ends_high || matches!(err, WaveformError::LineNotIdleLowAtEnd) {
                    self.led_data_idle_low = false;
                }
                self.violations
                    .push(HardwareViolation::Sk6812WaveformInvalid {
                        time_ms: self.now_ms,
                        detail: format_waveform_error(err),
                    });
                Err(HalError::LedTransferFailed)
            }
        }
    }

    fn read_vbatt_adc_mv(&mut self) -> Result<u16, HalError> {
        if self.inject_adc_error {
            self.inject_adc_error = false;
            return Err(HalError::AdcReadFailed);
        }
        let base = self.c15_voltage_mv.round() as i32;
        let noisy = base + (self.adc_offset_mv as i32) + self.next_noise_mv();
        // Quantize to ESP32-C3 12-bit SAR ADC at 11 dB (~2500 mV full scale => ~0.61 mV/LSB)
        let clamped = noisy.clamp(0, 2_500);
        Ok(clamped as u16)
    }

    fn is_button_pressed(&self) -> bool {
        self.button_pressed
    }

    /// A computer only shows once it has set up the console.
    fn is_usb_connected(&self) -> bool {
        self.usb_host_attached && self.drivers_up()
    }

    fn flash(&mut self) -> &mut Self::Flash {
        &mut self.flash
    }

    fn reset_reason(&self) -> ResetReason {
        self.reset_reason
    }

    fn feed_watchdog(&mut self) {
        self.watchdog_feeds = self.watchdog_feeds.saturating_add(1);
    }

    fn load_clock(&self) -> Option<(KeptClock, u64)> {
        self.clock_note
            .read(self.rtc_ticks as u64, SLOW_CLOCK_PERIOD)
    }

    fn save_clock(&mut self, clock: Option<KeptClock>) {
        self.clock_note = clock.map_or_else(ClockNote::default, |clock| {
            ClockNote::new(clock, self.rtc_ticks as u64)
        });
    }

    fn enter_sleep(&mut self, mode: SleepMode) -> WakeEvent {
        let wake = match mode {
            SleepMode::Light { .. } if self.wake_lock_held() => return WakeEvent::BleOrConsole,
            // The level of `IO9` ends the sleep at once.
            SleepMode::Light { .. } if self.button_pressed => WakeEvent::Button,
            // The firmware continues here after the sleep. `VirtualBoard` runs its next step then.
            SleepMode::Light { wake_after_ms } => {
                // The board never sets the timer to less than this.
                let sleep_ms = wake_after_ms.unwrap_or(u64::MAX).max(50);
                self.light_sleep_until_ms = Some(self.now_ms.saturating_add(sleep_ms));
                WakeEvent::Timer
            }
            SleepMode::Deep { wake_after_ms, .. } => {
                // The board sleeps for a day if it gets no time.
                let sleep_ms = wake_after_ms.unwrap_or(24 * 3_600_000).max(100);
                self.deep_sleep_until_ms = Some(self.now_ms.saturating_add(sleep_ms));
                WakeEvent::DeepSleepEntered
            }
        };
        if self.sleep_log.len() >= 64 {
            self.sleep_log.remove(0);
        }
        self.sleep_log.push(SleepRecord {
            time_ms: self.now_ms,
            mode,
            wake_event: wake,
        });
        wake
    }

    fn load_sleep_retention(&self) -> Option<SleepRetention> {
        self.rtc_retention
    }

    fn save_sleep_retention(&mut self, data: Option<SleepRetention>) {
        self.rtc_retention = data;
    }

    fn crash_record(&self) -> Option<CrashRecord> {
        self.rtc_crash
    }

    fn clear_crash_record(&mut self) {
        self.rtc_crash = None;
    }

    fn request_reboot(&mut self) {
        self.reboot_count = self.reboot_count.saturating_add(1);
    }

    fn update_hal(&mut self) -> Option<&mut dyn UpdateHal> {
        Some(&mut self.updates)
    }
}

fn format_waveform_error(err: WaveformError) -> String {
    match err {
        WaveformError::EmptyStream => "empty SPI stream".into(),
        WaveformError::PulseOutOfSpec {
            bit_index,
            high_ns,
            low_ns,
        } => format!("bit {bit_index} pulse out of spec (H={high_ns}ns, L={low_ns}ns)"),
        WaveformError::WrongBitCount { got, expected } => {
            format!("wrong bit count (got {got}, expected {expected})")
        }
        WaveformError::ResetTooShort { got_us, min_us } => {
            format!("reset gap too short ({got_us}us < {min_us}us)")
        }
        WaveformError::LineNotIdleLowAtEnd => "MOSI line did not end LOW".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adc_noise_lfsr_handles_sign_bit_without_overflow_panic() {
        // LFSR state 1 shifts into 0x8000_0000 (i32::MIN), which panicked with `.abs()`.
        let mut hal = VirtualPcbHal {
            adc_noise_mv: 15,
            noise_lfsr: 1,
            ..Default::default()
        };
        let sample = hal.next_noise_mv();
        assert!((-15..=15).contains(&sample));
    }
}
