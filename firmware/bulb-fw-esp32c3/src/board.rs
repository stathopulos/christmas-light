//! ESP32-C3-MINI-1-N4 Rev A Controller PCB hardware abstraction (`BoardHal` implementation).
//!
//! Pin mapping verified against `pcb/controller/controller.kicad_pcb` (Rev A):
//! - `IO4` (`ADC1_CH4`)  -> `/VBATT_ADC` (R16 1 MΩ / R15 1 MΩ + C15 100 nF; 11 dB eFuse curve cal)
//! - `IO6`               -> `/BOOST_EN`  (TPS61023 5 V enable, R14 100 kΩ pull-down; active HIGH)
//! - `IO7`               -> `/LED_OUT_3V3` (SPI2 MOSI + GDMA at 3.2 MHz -> SN74LV1T34 -> 9× SKC6812RGBW-WS)
//! - `IO9`               -> `SW1` (active-LOW button with internal pull-up; light-sleep digital wakeup)
//! - `IO18 / IO19`       -> Native USB Serial/JTAG (owned by `usb_console` task)

use bulb_fw_core::{
    BoardHal, HalError, ResetReason, SleepMode, WakeEvent, SK6812_SPI_BUF_LEN, SK6812_SPI_HZ,
};
use esp_hal::analog::adc::{Adc, AdcCalCurve, AdcConfig, AdcPin, Attenuation};
use esp_hal::gpio::{Event, Input, InputConfig, Level, Output, OutputConfig, Pull};
use esp_hal::peripherals::{ADC1, DMA_CH0, FLASH, GPIO4, GPIO6, GPIO7, GPIO9, LPWR, SPI2, TIMG1};
use esp_hal::rtc_cntl::sleep::{LightSleep, LowPower, RtcSleepConfig};
use esp_hal::rtc_cntl::{reset_reason, wakeup_cause, SocResetReason, WakeupSource};
use esp_hal::spi::master::{Config as SpiConfig, Spi, SpiDma};
use esp_hal::spi::Mode as SpiMode;
use esp_hal::system::{software_reset, Cpu};
use esp_hal::time::{Duration, Instant, Rate};
use esp_hal::timer::timg::{MwdtStage, TimerGroup, Wdt};
use esp_hal::{dma_rx_buffer, dma_tx_buffer, Blocking};

use crate::flash_store::EspFlashStore;

/// Hardware watchdog timeout (seconds). Main loop feeds at ~60 Hz.
const WDT_TIMEOUT_SECS: u64 = 10;

/// Physical Rev A ESP32-C3 hardware bundle implementing [`bulb_fw_core::BoardHal`].
pub struct Esp32C3Board<'d> {
    boost_en: Output<'d>,
    boost_state: bool,
    button_sw1: Input<'d>,
    adc1: Adc<'d, ADC1<'d>, Blocking>,
    vbatt_pin: AdcPin<GPIO4<'d>, ADC1<'d>, AdcCalCurve<ADC1<'d>>>,
    led_spi: SpiDma<'d, Blocking>,
    flash: EspFlashStore<'d>,
    low_power: LowPower<'d>,
    wdt: Wdt<TIMG1<'d>>,
    boot_reason: ResetReason,
    usb_attached: bool,
}

impl<'d> Esp32C3Board<'d> {
    /// Construct and safely initialize all Rev A board peripherals.
    #[allow(clippy::too_many_arguments)]
    pub fn init(
        gpio4: GPIO4<'d>,
        gpio6: GPIO6<'d>,
        gpio7: GPIO7<'d>,
        gpio9: GPIO9<'d>,
        adc1: ADC1<'d>,
        spi2: SPI2<'d>,
        dma_ch0: DMA_CH0<'d>,
        flash_periph: FLASH<'d>,
        lpwr: LPWR<'d>,
        timg1: TIMG1<'d>,
    ) -> Self {
        let boot_reason = map_reset_reason();

        // IO6: /BOOST_EN — start strictly LOW (matches R14 100 kΩ pull-down)
        let boost_en = Output::new(gpio6, Level::Low, OutputConfig::default());

        // IO9: SW1 tactile button — active-LOW, internal pull-up required (no external pull-up on Rev A)
        let button_sw1 = Input::new(gpio9, InputConfig::default().with_pull(Pull::Up));

        // IO4: /VBATT_ADC — 11 dB attenuation covers 1.4 V..2.1 V cleanly with eFuse curve calibration
        let mut adc_cfg = AdcConfig::new();
        let vbatt_pin = adc_cfg
            .enable_pin_with_cal::<GPIO4<'d>, AdcCalCurve<ADC1<'d>>>(gpio4, Attenuation::_11dB)
            .expect("ADC1_CH4 cal init failed");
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
        .with_mosi(gpio7)
        .with_dma(dma_ch0)
        .with_buffers(dma_rx_buf, dma_tx_buf);

        // Internal 4 MiB SPI flash -> `bulb_cfg` partition
        let flash = EspFlashStore::new(flash_periph);

        // Low-power sleep controller
        let low_power = LowPower::new(lpwr);

        // Hardware watchdog on TIMG1 so field hangs auto-recover
        let timg1 = TimerGroup::new(timg1);
        let mut wdt = timg1.wdt;
        wdt.set_timeout(MwdtStage::Stage0, Duration::from_secs(WDT_TIMEOUT_SECS));
        wdt.enable();

        Self {
            boost_en,
            boost_state: false,
            button_sw1,
            adc1,
            vbatt_pin,
            led_spi,
            flash,
            low_power,
            wdt,
            boot_reason,
            usb_attached: false,
        }
    }

    /// Update USB Serial/JTAG host attachment hint from the console task.
    pub fn set_usb_attached(&mut self, attached: bool) {
        self.usb_attached = attached;
    }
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
        // Send 4 zero bytes over SPI MOSI so IO7 rests cleanly LOW before/after boost transitions.
        let _ = self.led_spi.write(&[0u8; 4]);
    }

    fn transmit_led_spi(
        &mut self,
        spi_bytes: &[u8],
        _expected_led_count: usize,
    ) -> Result<(), HalError> {
        self.led_spi
            .write(spi_bytes)
            .map_err(|_| HalError::LedTransferFailed)
    }

    fn read_vbatt_adc_mv(&mut self) -> Result<u16, HalError> {
        nb::block!(self.adc1.read_oneshot(&mut self.vbatt_pin)).map_err(|_| HalError::AdcReadFailed)
    }

    fn is_button_pressed(&self) -> bool {
        self.button_sw1.is_low()
    }

    fn is_usb_connected(&self) -> bool {
        self.usb_attached
    }

    fn flash(&mut self) -> &mut Self::Flash {
        &mut self.flash
    }

    fn reset_reason(&self) -> ResetReason {
        self.boot_reason
    }

    fn feed_watchdog(&mut self) {
        self.wdt.feed();
    }

    fn enter_sleep(&mut self, mode: SleepMode) -> WakeEvent {
        // Ensure 5V rail is strictly off and watchdog paused before hardware sleep.
        self.boost_en.set_low();
        self.boost_state = false;
        self.wdt.disable();

        match mode {
            SleepMode::Light {
                wake_on_button,
                wake_after_ms,
            } => {
                if wake_on_button {
                    // GPIO9 is a digital pad on ESP32-C3 (not an RTC pad); listening on LowLevel
                    // arms the digital light-sleep wakeup path cleanly.
                    self.button_sw1.listen(Event::LowLevel);
                } else {
                    self.button_sw1.unlisten();
                }

                if let Some(ms) = wake_after_ms {
                    let deadline = Instant::now() + Duration::from_millis(ms.max(50));
                    self.low_power.set_wakeup_deadline(deadline);
                } else {
                    self.low_power.clear_wakeup_deadline();
                }

                let sleep_result = self.low_power.sleep_light(RtcSleepConfig::default());
                self.button_sw1.unlisten();
                self.low_power.clear_wakeup_deadline();

                self.wdt.enable();
                self.wdt.feed();

                if matches!(sleep_result, LightSleep::Refused) {
                    // BLE radio or USB peripheral refused hardware light sleep; stay in low-duty idle
                    // so BLE Wake / USB console / SW1 polling remain immediately responsive.
                    return WakeEvent::BleOrConsole;
                }

                if wake_on_button && (self.button_sw1.caused_wakeup() || self.button_sw1.is_low()) {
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
                if let Some(ms) = wake_after_ms {
                    let deadline = Instant::now() + Duration::from_millis(ms.max(100));
                    self.low_power.set_wakeup_deadline(deadline);
                } else {
                    self.low_power.clear_wakeup_deadline();
                }
                self.low_power.sleep_deep(RtcSleepConfig::deep());
            }
        }
    }

    fn request_reboot(&mut self) {
        self.boost_en.set_low();
        software_reset();
    }
}

fn map_reset_reason() -> ResetReason {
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
            | SocResetReason::SysSuperWdt,
        ) => ResetReason::Watchdog,
        Some(SocResetReason::SysBrownOut) => ResetReason::Brownout,
        _ => ResetReason::Unknown,
    }
}
