//! ESP32-C3-MINI-1-N4 Rev A Controller PCB hardware abstraction (`BoardHal` implementation).
//!
//! The pins come from [`bulb_core::hardware::pins`], which `bulb-fw-pcb` tests against
//! `pcb/controller/controller.kicad_pcb` (Rev A):
//! - `IO4` (`ADC1_CH4`)  -> `/VBATT_ADC` (R16 1 MΩ / R15 1 MΩ + C15 100 nF; 11 dB eFuse curve cal)
//! - `IO6`               -> `/BOOST_EN`  (TPS61023 5 V enable, R14 100 kΩ pull-down; active HIGH)
//! - `IO7`               -> `/LED_OUT_3V3` (SPI2 MOSI + GDMA at 3.2 MHz -> SN74LV1T34 -> 9× SKC6812RGBW-WS)
//! - `IO9`               -> `SW1` (active-LOW button with internal pull-up; light-sleep digital wakeup)
//! - `IO18 / IO19`       -> Native USB Serial/JTAG (owned by `usb_console` task)

use bulb_core::hardware::pins;
use bulb_fw_core::clock::{ClockNote, KeptClock};
use bulb_fw_core::{
    corrected_slow_clock_period, BoardHal, CrashRecord, HalError, MemoryStats, ResetReason,
    SleepMode, SleepRetention, UpdateHal, WakeEvent, SK6812_SPI_BUF_LEN, SLEEP_RETENTION_BYTES,
    WAKE_INTERVAL_MS,
};
#[cfg(not(feature = "qemu"))]
use bulb_fw_core::{UsbSofTracker, SK6812_SPI_HZ};
#[cfg(not(feature = "qemu"))]
use esp_hal::analog::adc::{
    Adc, AdcCalCurve, AdcCalScheme, AdcChannel, AdcConfig, AdcPin, Attenuation,
};
use esp_hal::gpio::{Event, Input, InputConfig, Level, Output, OutputConfig, Pull};
#[cfg(not(feature = "qemu"))]
use esp_hal::peripherals::{ADC1, DMA_CH0, SPI2, USB_DEVICE};
use esp_hal::peripherals::{FLASH, LPWR, RTC_TIMER, TIMG1};
use esp_hal::rtc_cntl::sleep::{LightSleep, LowPower, RtcSleepConfig};
use esp_hal::rtc_cntl::{
    reset_reason, wakeup_cause, Rtc, RwdtStage, SocResetReason, WakeLock, WakeupSource,
};
#[cfg(not(feature = "qemu"))]
use esp_hal::spi::master::{Config as SpiConfig, Spi, SpiDma};
#[cfg(not(feature = "qemu"))]
use esp_hal::spi::Mode as SpiMode;
use esp_hal::system::{software_reset, Cpu};
#[cfg(not(feature = "qemu"))]
use esp_hal::time::Rate;
use esp_hal::time::{Duration, Instant};
use esp_hal::timer::timg::{TimerGroup, Wdt};
#[cfg(not(feature = "qemu"))]
use esp_hal::{dma_rx_buffer, dma_tx_buffer, Blocking};

use crate::crash;
use crate::flash_store::EspFlashStore;
use crate::pads::Io;
use crate::stack;

/// Compare against the crystal early in the wake window, before the slow
/// oscillator warms up. Two standby ticks give about 6,000 slow-clock counts.
const SLOW_CLOCK_MEASUREMENT: Duration = Duration::from_millis(40);
/// Fallback deep-sleep RTC timer (24 h) so `LowPower::sleep_deep` always has a valid wakeup source.
const DEEP_SLEEP_FALLBACK_MS: u64 = 24 * 60 * 60 * 1000;

/// CRC32-protected deep-sleep retention slot in ESP32-C3 RTC-FAST persistent RAM.
/// Survives deep sleep and software resets without wearing SPI NOR flash.
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut RTC_SLEEP_RETENTION: [u8; SLEEP_RETENTION_BYTES] = [0; SLEEP_RETENTION_BYTES];

/// [`ClockNote::memory`], at a fixed address in RTC-FAST RAM that `kept_clock.x` sets. The checksum
/// is in `RTC_CNTL_STORE0`, which ESP-IDF, the ROM and `esp-hal` leave free.
#[link_section = ".kept_clock"]
static mut KEPT_CLOCK: [u32; 3] = [0; 3];

/// Battery ADC pin wrapper: prefers ESP32-C3 eFuse curve calibration and falls back to linear
/// scaling (`raw * 2500 / 4095`) on uncalibrated boards.
#[cfg(not(feature = "qemu"))]
enum VbattPin<'d> {
    Calibrated(AdcPin<VbattIo<'d>, ADC1<'d>, AdcCalCurve<ADC1<'d>>>),
    Raw(AdcPin<VbattIo<'d>, ADC1<'d>>),
}
#[cfg(not(feature = "qemu"))]
type VbattIo<'d> = Io<'d, { pins::VBATT_ADC }>;

/// Start the hardware watchdog on TIMG1 so field hangs auto-recover.
///
/// The bootloader leaves its own watchdog running and `esp_hal::init` stops it. Call this right
/// after, so that new firmware which hangs while starting up still gets replaced by the old one.
pub fn start_watchdog(timg1: TIMG1<'_>) -> Wdt<TIMG1<'_>> {
    let mut wdt = TimerGroup::new(timg1).wdt;
    crash::arm_watchdog(&mut wdt);
    wdt
}

/// Physical Rev A ESP32-C3 hardware bundle implementing [`bulb_fw_core::BoardHal`].
pub struct Esp32C3Board<'d> {
    boost_en: Output<'d>,
    boost_state: bool,
    button_sw1: Input<'d>,
    #[cfg(not(feature = "qemu"))]
    adc1: Adc<'d, ADC1<'d>, Blocking>,
    #[cfg(not(feature = "qemu"))]
    vbatt_pin: VbattPin<'d>,
    #[cfg(not(feature = "qemu"))]
    led_spi: SpiDma<'d, Blocking>,
    flash: EspFlashStore<'d>,
    low_power: LowPower<'d>,
    /// Counts on the slow clock, also during light sleep.
    rtc: Rtc<'d>,
    /// Crystal and slow clock time at the last wake, until [`Self::correct_slow_clock`] used them.
    woke_at: Option<(Instant, Duration)>,
    wdt: Wdt<TIMG1<'d>>,
    boot_reason: ResetReason,
    #[cfg(not(feature = "qemu"))]
    usb_sof: UsbSofTracker,
}

impl<'d> Esp32C3Board<'d> {
    /// Construct and safely initialize all Rev A board peripherals.
    #[cfg(not(feature = "qemu"))]
    #[allow(clippy::too_many_arguments)]
    pub fn init(
        vbatt_adc: VbattIo<'d>,
        boost_en: Io<'d, { pins::BOOST_EN }>,
        led_data: Io<'d, { pins::LED_DATA }>,
        button_sw1: Io<'d, { pins::BUTTON_SW1 }>,
        adc1: ADC1<'d>,
        spi2: SPI2<'d>,
        dma_ch0: DMA_CH0<'d>,
        flash_periph: FLASH<'d>,
        lpwr: LPWR<'d>,
        rtc_timer: RTC_TIMER<'d>,
        wdt: Wdt<TIMG1<'d>>,
    ) -> Self {
        let boot_reason = map_reset_reason();

        // IO6: /BOOST_EN — start strictly LOW (matches R14 100 kΩ pull-down)
        let boost_en = Output::new(boost_en, Level::Low, OutputConfig::default());

        // IO9: SW1 tactile button — active-LOW, internal pull-up required (no external pull-up on Rev A)
        let button_sw1 = Input::new(button_sw1, InputConfig::default().with_pull(Pull::Up));

        // IO4: /VBATT_ADC — 11 dB attenuation covers 1.4 V..2.1 V cleanly. Use eFuse curve
        // calibration when burned on the module, falling back cleanly if calibration is absent.
        let mut adc_cfg = AdcConfig::new();
        let channel = vbatt_adc.adc_channel();
        let curve = AdcCalCurve::<ADC1<'d>>::new_cal_with_channel(Attenuation::_11dB, channel);
        let vbatt_pin = if curve.is_ok() {
            match adc_cfg.enable_pin_with_cal(vbatt_adc, Attenuation::_11dB) {
                Ok(pin) => VbattPin::Calibrated(pin),
                Err(_) => unreachable!("calibration pre-checked"),
            }
        } else {
            VbattPin::Raw(adc_cfg.enable_pin(vbatt_adc, Attenuation::_11dB))
        };
        let adc1 = Adc::new(adc1, adc_cfg).expect("ADC1 init failed");

        // IO7: /LED_OUT_3V3 — SPI2 MOSI + GDMA at exact 3.2 MHz (80 MHz / 25)
        let dma_rx_buf = dma_rx_buffer!(16).expect("SPI RX DMA buf");
        let dma_tx_buf = dma_tx_buffer!(SK6812_SPI_BUF_LEN).expect("SPI TX DMA buf");

        let led_spi = Spi::new(
            spi2,
            SpiConfig::default()
                .with_frequency(Rate::from_hz(SK6812_SPI_HZ))
                .with_mode(SpiMode::_0),
        )
        .expect("SPI2 init failed")
        .with_mosi(led_data)
        .with_dma(dma_ch0)
        .with_buffers(dma_rx_buf, dma_tx_buf);

        // Internal 4 MiB SPI flash -> `bulb_cfg` partition
        let flash = EspFlashStore::new(flash_periph);

        // Low-power sleep controller
        let low_power = LowPower::new(lpwr);
        let rtc = Rtc::new(rtc_timer);

        // Sample the raw SOF interrupt flag before clearing so an already-enumerated USB host
        // is detected immediately on boot.
        let mut usb_sof = UsbSofTracker::new();
        usb_sof.observe(take_usb_sof_flag(), now_millis());

        Self {
            boost_en,
            boost_state: false,
            button_sw1,
            adc1,
            vbatt_pin,
            led_spi,
            flash,
            low_power,
            woke_at: None,
            rtc,
            wdt,
            boot_reason,
            usb_sof,
        }
    }

    /// Construct the ESP32-C3 board bundle for Espressif QEMU (`-M esp32c3`), using real
    /// GPIO, SPI NOR flash (`bulb_cfg`), LowPower, and TIMG1 WDT while
    /// bypassing GP-SPI2 and analog ADC peripherals not modeled by QEMU.
    #[cfg(feature = "qemu")]
    pub fn init_qemu(
        boost_en: Io<'d, { pins::BOOST_EN }>,
        button_sw1: Io<'d, { pins::BUTTON_SW1 }>,
        flash_periph: FLASH<'d>,
        lpwr: LPWR<'d>,
        rtc_timer: RTC_TIMER<'d>,
        wdt: Wdt<TIMG1<'d>>,
    ) -> Self {
        let boot_reason = map_reset_reason();
        let boost_en = Output::new(boost_en, Level::Low, OutputConfig::default());
        let button_sw1 = Input::new(button_sw1, InputConfig::default().with_pull(Pull::Up));
        let flash = EspFlashStore::new(flash_periph);
        let low_power = LowPower::new(lpwr);
        let rtc = Rtc::new(rtc_timer);

        Self {
            boost_en,
            boost_state: false,
            button_sw1,
            flash,
            low_power,
            woke_at: None,
            rtc,
            wdt,
            boot_reason,
        }
    }

    /// The slow clock times light sleep, and `esp-hal` compares it with the crystal only at boot. Do
    /// that again right after each wake. Its speed changes as soon as the chip warms up.
    fn correct_slow_clock(&mut self) {
        let Some((instant, slow)) = self.woke_at else {
            return;
        };
        let (now, rtc_now) =
            critical_section::with(|_| (Instant::now(), self.rtc.time_since_power_up()));
        let crystal = now - instant;
        if crystal < SLOW_CLOCK_MEASUREMENT {
            return;
        }
        self.woke_at = None;
        // `esp-hal` keeps the period in this register, as the ROM and ESP-IDF do.
        let period = LPWR::regs().store1();
        if let Some(corrected) = corrected_slow_clock_period(
            period.read().bits(),
            crystal.as_micros(),
            (rtc_now - slow).as_micros(),
        ) {
            // SAFETY: The register only holds this number.
            period.write(|w| unsafe { w.bits(corrected) });
        }
    }

    /// Refresh live USB host attachment using the hardware SOF raw interrupt bit + hold window.
    #[cfg(not(feature = "qemu"))]
    fn poll_usb_sof(&mut self) {
        self.usb_sof.observe(take_usb_sof_flag(), now_millis());
    }
}

/// Time between two counts of the RTC timer in microseconds, with 19 fractional bits. `esp-hal`
/// measures it at every start and keeps it in this register, as the ROM and ESP-IDF do.
fn slow_clock_period() -> u32 {
    LPWR::regs().store1().read().bits()
}

/// Count of the RTC timer. `esp-hal` only gives the time that it calculates from this, which jumps
/// when the period is measured again.
#[cfg(not(feature = "qemu"))]
fn rtc_ticks() -> u64 {
    critical_section::with(|_| {
        let rtc = LPWR::regs();
        // As in `esp-hal`: the request has to last for a whole period, or the count is an old one.
        for _ in 0..10 {
            rtc.time_update().write(|w| w.time_update().set_bit());
            esp_hal::rom::ets_delay_us(1);
        }
        let high = rtc.time_high0().read().timer_value0_high().bits();
        let low = rtc.time_low0().read().timer_value0_low().bits();
        (u64::from(high) << 32) | u64::from(low)
    })
}

/// QEMU has no RTC timer. Unlike on the chip, its system timer counts on through a reset.
#[cfg(feature = "qemu")]
fn rtc_ticks() -> u64 {
    let now_us = Instant::now().duration_since_epoch().as_micros();
    (now_us << 19) / u64::from(slow_clock_period())
}

#[cfg(not(feature = "qemu"))]
fn now_millis() -> u64 {
    Instant::now().duration_since_epoch().as_millis()
}

#[cfg(not(feature = "qemu"))]
fn take_usb_sof_flag() -> bool {
    let regs = USB_DEVICE::regs();
    let seen = regs.int_raw().read().sof().bit_is_set();
    if seen {
        regs.int_clr().write(|w| w.sof().clear_bit_by_one());
    }
    seen
}

impl<'d> BoardHal for Esp32C3Board<'d> {
    type Flash = EspFlashStore<'d>;

    fn set_boost_enable(&mut self, enabled: bool) {
        self.boost_state = enabled;
        if enabled {
            self.boost_en.set_high();
        } else {
            self.boost_en.set_low();
        }
    }

    fn boost_enabled(&self) -> bool {
        self.boost_state
    }

    fn set_led_data_idle_low(&mut self) {
        #[cfg(not(feature = "qemu"))]
        {
            // Send 4 zero bytes over SPI MOSI so IO7 rests cleanly LOW before/after boost transitions.
            let _ = self.led_spi.write(&[0u8; 4]);
        }
    }

    fn transmit_led_spi(&mut self, spi_bytes: &[u8]) -> Result<(), HalError> {
        #[cfg(not(feature = "qemu"))]
        {
            self.led_spi
                .write(spi_bytes)
                .map_err(|_| HalError::LedTransferFailed)
        }
        #[cfg(feature = "qemu")]
        {
            if spi_bytes.len() == SK6812_SPI_BUF_LEN {
                Ok(())
            } else {
                Err(HalError::LedTransferFailed)
            }
        }
    }

    fn read_vbatt_adc_mv(&mut self) -> Result<u16, HalError> {
        #[cfg(not(feature = "qemu"))]
        {
            // Called at 1 Hz; piggyback live USB SOF check so plug-in/unplug updates automatically.
            self.poll_usb_sof();
            match &mut self.vbatt_pin {
                VbattPin::Calibrated(pin) => {
                    nb::block!(self.adc1.read_oneshot(pin)).map_err(|_| HalError::AdcReadFailed)
                }
                VbattPin::Raw(pin) => {
                    let raw = nb::block!(self.adc1.read_oneshot(pin))
                        .map_err(|_| HalError::AdcReadFailed)?;
                    // ESP32-C3 11 dB full-scale is ~2500 mV across 12-bit 0..=4095.
                    Ok(((raw as u32 * 2500) / 4095) as u16)
                }
            }
        }
        #[cfg(feature = "qemu")]
        {
            // Nominal 4.05 V Li-ion cell through 1 MΩ / 1 MΩ divider (QEMU has no analog ADC model).
            Ok(2_025)
        }
    }

    fn is_button_pressed(&self) -> bool {
        // QEMU reads the pin as low. After 8 seconds that would be a factory reset.
        cfg!(not(feature = "qemu")) && self.button_sw1.is_low()
    }

    fn is_usb_connected(&self) -> bool {
        #[cfg(not(feature = "qemu"))]
        {
            let sof_now = USB_DEVICE::regs().int_raw().read().sof().bit_is_set();
            self.usb_sof.is_connected(sof_now, now_millis())
        }
        #[cfg(feature = "qemu")]
        {
            false
        }
    }

    fn flash(&mut self) -> &mut Self::Flash {
        &mut self.flash
    }

    fn reset_reason(&self) -> ResetReason {
        self.boot_reason
    }

    fn build_id(&self) -> Option<&[u8; 32]> {
        // espflash writes it into the image. Versions before 4.4 leave zeros.
        let id = crate::ESP_APP_DESC.app_elf_sha256();
        (*id != [0; 32]).then_some(id)
    }

    fn memory_stats(&self) -> Option<MemoryStats> {
        let heap = esp_alloc::HEAP.stats();
        Some(MemoryStats {
            heap_used: heap.current_usage,
            heap_peak: heap.max_usage,
            heap_size: heap.size,
            stack_peak: stack::top() - stack::deepest(stack::limit()),
            stack_size: stack::top() - stack::limit(),
        })
    }

    fn feed_watchdog(&mut self) {
        #[cfg(not(feature = "qemu"))]
        self.poll_usb_sof();
        self.wdt.feed();
        crash::note_fed();
        self.correct_slow_clock();
    }

    fn load_clock(&self) -> Option<(KeptClock, u64)> {
        let note = critical_section::with(|_| ClockNote {
            // SAFETY: Single-core ESP32-C3 accessed exclusively inside a critical section.
            memory: unsafe { core::ptr::read_volatile(core::ptr::addr_of!(KEPT_CLOCK)) },
            checksum: LPWR::regs().store0().read().bits(),
        });
        note.read(rtc_ticks(), slow_clock_period())
    }

    fn save_clock(&mut self, clock: Option<KeptClock>) {
        let note = clock.map_or_else(ClockNote::default, |clock| {
            ClockNote::new(clock, rtc_ticks())
        });
        critical_section::with(|_| {
            // SAFETY: Single-core ESP32-C3 accessed exclusively inside a critical section.
            unsafe { core::ptr::write_volatile(core::ptr::addr_of_mut!(KEPT_CLOCK), note.memory) };
            // SAFETY: The register only holds this number.
            LPWR::regs()
                .store0()
                .write(|w| unsafe { w.bits(note.checksum) });
        });
    }

    fn enter_sleep(&mut self, mode: SleepMode) -> WakeEvent {
        // Ensure 5V rail is strictly off before any sleep transition.
        self.boost_en.set_low();
        self.boost_state = false;

        match mode {
            SleepMode::Light { wake_after_ms } => {
                // `LowPower::sleep_light()` ignores `WakeLock` and would power down PLL/XTAL out
                // from under active `esp-radio` BLE or USB Serial/JTAG. Their tasks stop them soon
                // after the firmware asks, and the main loop tries again.
                if WakeLock::is_active() {
                    return WakeEvent::BleOrConsole;
                }

                let duration =
                    Duration::from_millis(wake_after_ms.unwrap_or(WAKE_INTERVAL_MS).max(50));
                // The main watchdog stops in light sleep and could reset the chip on the way. The RTC
                // watchdog pauses instead, and catches a hang while the chip wakes up.
                self.wdt.disable();
                let rwdt = &mut self.rtc.rwdt;
                rwdt.set_timeout(RwdtStage::Stage0, crash::HANG_TIMEOUT);
                rwdt.enable();
                rwdt.feed();
                // GPIO9 is a digital pad on ESP32-C3 (not an RTC pad); listening on LowLevel
                // arms the digital light-sleep wakeup path cleanly.
                self.button_sw1.listen(Event::LowLevel);
                self.low_power
                    .set_wakeup_deadline(Instant::now() + duration);

                let sleep_result = self
                    .low_power
                    .sleep_light_if(RtcSleepConfig::default(), || !WakeLock::is_active());
                self.button_sw1.unlisten();
                self.low_power.clear_wakeup_deadline();

                crash::arm_watchdog(&mut self.wdt);
                self.rtc.rwdt.disable();
                if matches!(sleep_result, LightSleep::Refused) {
                    return WakeEvent::BleOrConsole;
                }
                self.woke_at = Some(critical_section::with(|_| {
                    (Instant::now(), self.rtc.time_since_power_up())
                }));

                if self.button_sw1.caused_wakeup() || self.button_sw1.is_low() {
                    WakeEvent::Button
                } else {
                    WakeEvent::Timer
                }
            }
            SleepMode::Deep {
                wake_after_ms,
                low_battery_cutoff: _,
            } => {
                // Deep sleep resets the ESP32-C3 on wake. R14 (100 kΩ) holds BOOST_EN LOW.
                // Always arm an RTC timer deadline (24 h fallback if none requested) so `esp-hal`
                // never panics with "no wakeup source is enabled".
                self.wdt.disable();
                let delay_ms = wake_after_ms.unwrap_or(DEEP_SLEEP_FALLBACK_MS).max(100);
                let deadline = Instant::now() + Duration::from_millis(delay_ms);
                self.low_power.set_wakeup_deadline(deadline);
                self.low_power.sleep_deep(RtcSleepConfig::deep());
            }
        }
    }

    fn load_sleep_retention(&self) -> Option<SleepRetention> {
        let raw = critical_section::with(|_| {
            // SAFETY: Single-core ESP32-C3 accessed exclusively inside a critical section.
            unsafe { core::ptr::read_volatile(core::ptr::addr_of!(RTC_SLEEP_RETENTION)) }
        });
        SleepRetention::decode(&raw)
    }

    fn save_sleep_retention(&mut self, data: Option<SleepRetention>) {
        let raw = match data {
            Some(ret) => ret.encode(),
            None => [0u8; SLEEP_RETENTION_BYTES],
        };
        critical_section::with(|_| {
            // SAFETY: Single-core ESP32-C3 accessed exclusively inside a critical section.
            unsafe { core::ptr::write_volatile(core::ptr::addr_of_mut!(RTC_SLEEP_RETENTION), raw) };
        });
    }

    fn crash_record(&self) -> Option<CrashRecord> {
        crash::load()
    }

    fn clear_crash_record(&mut self) {
        crash::clear();
    }

    fn request_reboot(&mut self) {
        self.boost_en.set_low();
        software_reset();
    }

    fn update_hal(&mut self) -> Option<&mut dyn UpdateHal> {
        self.flash.updates.is_some().then_some(&mut self.flash)
    }
}

pub fn map_reset_reason() -> ResetReason {
    if let Some(reason) = crash::reset_reason() {
        return reason;
    }
    let wake = wakeup_cause();
    if wake.contains(WakeupSource::Timer) {
        return ResetReason::DeepSleepWakeTimer;
    }
    if wake.contains(WakeupSource::Gpio) {
        return ResetReason::DeepSleepWakeGpio;
    }
    match reset_reason(Cpu::ProCpu) {
        Some(SocResetReason::ChipPowerOn) => ResetReason::PowerOn,
        Some(SocResetReason::CoreSw | SocResetReason::Cpu0Sw) => ResetReason::Software,
        Some(SocResetReason::CoreDeepSleep) => ResetReason::DeepSleepWakeTimer,
        Some(
            SocResetReason::CoreMwdt0
            | SocResetReason::CoreMwdt1
            | SocResetReason::CoreRtcWdt
            | SocResetReason::Cpu0Mwdt0
            | SocResetReason::Cpu0Mwdt1
            | SocResetReason::Cpu0RtcWdt
            | SocResetReason::SysRtcWdt
            | SocResetReason::SysSuperWdt,
        ) => ResetReason::Watchdog,
        Some(SocResetReason::SysBrownOut) => ResetReason::Brownout,
        _ => ResetReason::Unknown,
    }
}
