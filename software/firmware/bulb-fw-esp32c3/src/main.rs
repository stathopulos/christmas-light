//! Bare-metal ESP32-C3-MINI-1-N4 firmware entrypoint for the Rechargeable RGB Christmas Bulb (Rev A).
//!
//! Hardware contract: `docs/protocol.md`, `pcb/controller/controller.kicad_pcb`, `pcb/leds/leds.kicad_pcb`.

#![no_std]
#![no_main]

extern crate alloc;

#[cfg(feature = "qemu")]
mod bench;
mod board;
mod crash;
#[cfg(feature = "qemu")]
mod crash_test;
mod flash_store;
mod pads;
#[cfg(feature = "qemu")]
mod qemu_console;
mod stack;
mod update_flash;
#[cfg(not(feature = "qemu"))]
mod usb_console;

#[cfg(not(feature = "qemu"))]
use bulb_core::hardware::pins;
#[cfg(not(feature = "qemu"))]
use bulb_fw_core::ble_gatt::{run_ble_peripheral, signal_advertising, AdvertisingSignal, Radio};
use bulb_fw_core::{FirmwareApp, WakeEvent};
use embassy_executor::Spawner;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
#[cfg(not(feature = "qemu"))]
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use esp_hal::clock::CpuClock;
#[cfg(not(feature = "qemu"))]
use esp_hal::efuse::{interface_mac_address, InterfaceMacAddress};
use esp_hal::timer::timg::TimerGroup;
#[cfg(feature = "qemu")]
use esp_hal::uart::{Config as UartConfig, RxConfig, Uart};
#[cfg(not(feature = "qemu"))]
use esp_radio::ble::controller::BleConnector;
use static_cell::StaticCell;

use crate::board::{start_watchdog, Esp32C3Board};
#[cfg(not(feature = "qemu"))]
use crate::pads::Io;

// esp_app_desc! takes the version from this isolated package. Reject drift from telemetry.
const _: () = {
    const CORE_VERSION: &[u8] = bulb_fw_core::hal::FW_VERSION.as_bytes();
    assert!(
        matches!(env!("CARGO_PKG_VERSION").as_bytes(), CORE_VERSION),
        "the ESP32-C3 package version must match firmware/Cargo.toml"
    );
};
esp_bootloader_esp_idf::esp_app_desc!();

/// Shared thread-safe firmware runtime accessed by the 60 Hz core loop, BLE GATT, and console.
pub type SharedApp = Mutex<CriticalSectionRawMutex, FirmwareApp<Esp32C3Board<'static>>>;

static SHARED_APP: StaticCell<SharedApp> = StaticCell::new();

/// Wakes the BLE peripheral task when the radio should start or stop, or advertising should pause,
/// resume, or refresh its local name.
#[cfg(not(feature = "qemu"))]
static BLE_ADV_CTRL: AdvertisingSignal = AdvertisingSignal::new();

/// Wakes the USB console task when the console should start or stop.
#[cfg(not(feature = "qemu"))]
pub static CONSOLE_CTRL: Signal<CriticalSectionRawMutex, ()> = Signal::new();

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    // Lets `hw perf` find the deepest stack use.
    stack::fill(stack::limit());

    // 1. Configure ESP32-C3 at 160 MHz (required for BLE radio + 80 MHz APB -> exact 3.2 MHz SPI2)
    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    crash::check_last_run();
    let mut wdt = start_watchdog(peripherals.TIMG1);
    #[cfg(feature = "qemu")]
    qemu_console::fail_on_request();

    // 2. Initialize dynamic heap (reclaimed bootloader RAM + DRAM for esp-radio BLE & text_cmd)
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 64 * 1024);
    esp_alloc::heap_allocator!(size: 36 * 1024);

    // 3. Start esp-rtos preemptive scheduler + Embassy time driver BEFORE radio init
    let timg0 = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timg0.timer0);
    crash::wait_after_repeated_crashes(&mut wdt);

    // 4. Initialize Rev A board peripherals safely (IO6 BOOST_EN = LOW, IO7 idle LOW)
    #[cfg(not(feature = "qemu"))]
    let board = Esp32C3Board::init(
        peripherals.GPIO4,
        peripherals.GPIO6,
        peripherals.GPIO7,
        peripherals.GPIO9,
        peripherals.ADC1,
        peripherals.SPI2,
        peripherals.DMA_CH0,
        peripherals.FLASH,
        peripherals.LPWR,
        peripherals.RTC_TIMER,
        wdt,
    );
    #[cfg(feature = "qemu")]
    let board = Esp32C3Board::init_qemu(
        peripherals.GPIO6,
        peripherals.GPIO9,
        peripherals.FLASH,
        peripherals.LPWR,
        peripherals.RTC_TIMER,
        wdt,
    );

    // 5. Boot portable FirmwareApp (loads CRC-verified NOR flash config + initial ADC sample)
    let now_ms = Instant::now().as_millis();
    let mut fw = FirmwareApp::boot(board, now_ms);

    // If waking from low-battery deep sleep with a still-depleted cell, immediately re-enter
    // deep sleep BEFORE initializing BT/RF PHY so peak RF current cannot trigger SysBrownOut.
    if fw.is_sleeping() && fw.battery_reading().low_battery_cutoff {
        fw.step(now_ms);
    }

    let app = SHARED_APP.init(Mutex::new(fw));

    #[cfg(feature = "qemu")]
    {
        spawner.spawn(firmware_loop_task(app).expect("spawn firmware_loop_task"));
        // QEMU keeps to the baud rate, which decides how long the update tests take.
        let uart_cfg = UartConfig::default()
            .with_baudrate(5_000_000)
            .with_rx(RxConfig::default().with_fifo_full_threshold(1));
        let uart = Uart::new(peripherals.UART0, uart_cfg).expect("UART0 init");
        let (rx, tx) = uart.into_async().split();
        qemu_console::run_uart_console(rx, tx, app).await
    }

    #[cfg(not(feature = "qemu"))]
    {
        // 6. Launch native USB Serial/JTAG console on IO18 (D-) / IO19 (D+) for test
        let usb_dp: Io<'_, { pins::USB_DP }> = peripherals.GPIO19;
        let usb_dm: Io<'_, { pins::USB_DM }> = peripherals.GPIO18;
        if let Ok(token) =
            usb_console::usb_console_task(peripherals.USB_DEVICE, usb_dp, usb_dm, app)
        {
            spawner.spawn(token);
        }

        // 7. Launch 60 Hz core firmware loop (patterns, SPI2-DMA SK6812, ADC, SW1, boost, flash, sleep)
        spawner.spawn(firmware_loop_task(app).expect("spawn firmware_loop_task"));

        // 8. Derive a stable static-random BLE address (little-endian) from the factory eFuse BT MAC
        let mac = interface_mac_address(InterfaceMacAddress::Bluetooth);
        let mac_be = mac.as_bytes();
        let mut bd_addr = [
            mac_be[5], mac_be[4], mac_be[3], mac_be[2], mac_be[1], mac_be[0],
        ];
        // Bits 7 and 6 select a static random address. The factory unicast MAC has
        // bit 0 clear. Set it once for the USB upgrade from the old, cacheable GATT
        // table, so clients discover Service Changed even if they cached that table.
        // Keep this address stable across all subsequent Bluetooth updates.
        bd_addr[5] |= 0xC1;

        // 9. Start ESP32-C3 BLE 5.0 controller + trouble-host GATT peripheral server
        run_ble_peripheral(EspRadio(peripherals.BT), app, &BLE_ADV_CTRL, bd_addr).await
    }
}

#[cfg(not(feature = "qemu"))]
struct EspRadio(esp_hal::peripherals::BT<'static>);

#[cfg(not(feature = "qemu"))]
impl Radio for EspRadio {
    type Controller<'a> = BleConnector<'a>;

    fn start(&mut self) -> BleConnector<'_> {
        BleConnector::new(self.0.reborrow(), Default::default()).expect("BLE controller init")
    }
}

#[embassy_executor::task]
async fn firmware_loop_task(app: &'static SharedApp) -> ! {
    #[cfg(not(feature = "qemu"))]
    let mut last_radio = (true, true);
    let mut due = Instant::now();

    loop {
        let now_ms = Instant::now().as_millis();
        let (interval_ms, slept) = {
            let mut guard = app.lock().await;
            let outcome = guard.step(now_ms);
            if outcome.led_frame_sent {
                guard.record_frame_time(due.elapsed().as_micros());
            }
            #[cfg(not(feature = "qemu"))]
            {
                if guard.drivers_wanted() != last_radio.0 {
                    CONSOLE_CTRL.signal(());
                }
                signal_advertising(&guard, &outcome, &mut last_radio, &BLE_ADV_CTRL);
            }
            let slept = matches!(
                outcome.wake_event,
                Some(WakeEvent::Button | WakeEvent::Timer)
            );
            (guard.step_interval_ms(), slept)
        };
        if slept {
            // The timer of the scheduler stood still during light sleep, and a new deadline only
            // replaces an earlier one. This one is earlier than any, so everything overdue runs now.
            Timer::at(Instant::MIN).await;
            // Poll SW1 right away instead of sleeping an extra frame before starting debounce.
            due = Instant::now();
            continue;
        }
        due = Instant::now() + Duration::from_millis(interval_ms);
        Timer::at(due).await;
    }
}
