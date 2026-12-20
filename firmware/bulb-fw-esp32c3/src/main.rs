//! Bare-metal ESP32-C3-MINI-1-N4 firmware entrypoint for the Rechargeable RGB Christmas Bulb (Rev A).
//!
//! Hardware contract: `docs/protocol.md`, `pcb/controller/controller.kicad_pcb`, `pcb/leds/leds.kicad_pcb`.

#![no_std]
#![no_main]

extern crate alloc;

mod ble_gatt;
mod board;
mod flash_store;
mod usb_console;

use bulb_fw_core::{FirmwareApp, LED_FRAME_INTERVAL_MS};
use embassy_executor::Spawner;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, Instant, Timer};
use esp_backtrace as _;
use esp_hal::clock::CpuClock;
use esp_hal::efuse::{interface_mac_address, InterfaceMacAddress};
use esp_hal::timer::timg::TimerGroup;
use esp_hal::usb::usb_serial_jtag::{Config as UsbConfig, UsbSerialJtag};
use esp_radio::ble::controller::BleConnector;
use static_cell::StaticCell;

use crate::board::Esp32C3Board;

esp_bootloader_esp_idf::esp_app_desc!();

/// Shared thread-safe firmware runtime accessed by the 60 Hz core loop, BLE GATT, and USB console.
pub type SharedApp = Mutex<CriticalSectionRawMutex, FirmwareApp<Esp32C3Board<'static>>>;

static SHARED_APP: StaticCell<SharedApp> = StaticCell::new();

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    // 1. Configure ESP32-C3 at 160 MHz (required for BLE radio + 80 MHz APB -> exact 3.2 MHz SPI2)
    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));

    // 2. Initialize dynamic heap (reclaimed bootloader RAM + DRAM for esp-radio BLE & text_cmd)
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 64 * 1024);
    esp_alloc::heap_allocator!(size: 36 * 1024);

    // 3. Start esp-rtos preemptive scheduler + Embassy time driver BEFORE radio init
    let timg0 = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timg0.timer0);

    // 4. Initialize Rev A board peripherals safely (IO6 BOOST_EN = LOW, IO7 idle LOW)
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
        peripherals.TIMG1,
    );

    // 5. Boot portable FirmwareApp (loads CRC-verified NOR flash config + initial ADC sample)
    let now_ms = Instant::now().as_millis();
    let app = SHARED_APP.init(Mutex::new(FirmwareApp::boot(board, now_ms)));

    // 6. Launch native USB Serial/JTAG console on IO18 (D-) / IO19 (D+) for bringup & DVT
    if let Ok(usb) = UsbSerialJtag::new(
        peripherals.USB_DEVICE,
        peripherals.GPIO19,
        peripherals.GPIO18,
        UsbConfig::default(),
    ) {
        let (rx, tx) = usb.into_async().split();
        if let Ok(token) = usb_console::usb_console_task(rx, tx, app) {
            spawner.spawn(token);
        }
    }

    // 7. Launch 60 Hz core firmware loop (patterns, SPI2-DMA SK6812, ADC, SW1, boost, flash, sleep)
    spawner.spawn(firmware_loop_task(app).expect("spawn firmware_loop_task"));

    // 8. Derive a stable static-random BLE address from the ESP32-C3 factory eFuse Bluetooth MAC
    let mac = interface_mac_address(InterfaceMacAddress::Bluetooth);
    let mut bd_addr = [0u8; 6];
    bd_addr.copy_from_slice(&mac.as_bytes()[..6]);
    bd_addr[5] |= 0xC0; // Bluetooth static random address requires top 2 MSB bits set

    // 9. Start ESP32-C3 BLE 5.0 controller + trouble-host GATT peripheral server
    let connector =
        BleConnector::new(peripherals.BT, Default::default()).expect("BLE controller init");
    ble_gatt::run_ble_peripheral(connector, app, bd_addr).await
}

#[embassy_executor::task]
async fn firmware_loop_task(app: &'static SharedApp) -> ! {
    loop {
        let now_ms = Instant::now().as_millis();
        let sleeping = {
            let mut guard = app.lock().await;
            guard.step(now_ms);
            guard.is_sleeping()
        };
        let period_ms = if sleeping { 100 } else { LED_FRAME_INTERVAL_MS };
        Timer::after(Duration::from_millis(period_ms)).await;
    }
}
