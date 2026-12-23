//! Interactive & automated USB Serial/JTAG Console (`IO18` / `IO19`).
//!
//! Because `RXD0`/`TXD0` are unconnected on the Rev A PCB, native USB Serial/JTAG is the
//! sole wired flashing, and diagnostic interface. Plugging in USB-C immediately
//! gives full access to `hw ...`, `diag ...`, and every shared `bulb_core::text_cmd` command.

use bulb_fw_core::{execute_console_line, FixedResponse, LineBuffer, CONSOLE_RESPONSE_BYTES};
use embassy_time::{Duration, Instant, Timer};
use esp_hal::usb::usb_serial_jtag::{UsbSerialJtagRx, UsbSerialJtagTx};
use esp_hal::Async;

use crate::{SharedApp, BLE_ADV_CTRL};

/// Async Embassy task serving line-oriented console I/O over native USB Serial/JTAG.
#[embassy_executor::task]
pub async fn usb_console_task(
    mut rx: UsbSerialJtagRx<'static, Async>,
    mut tx: UsbSerialJtagTx<'static, Async>,
    app: &'static SharedApp,
) -> ! {
    let mut line_buf = LineBuffer::<256>::new();
    let mut resp = FixedResponse::<CONSOLE_RESPONSE_BYTES>::new();
    let mut read_chunk = [0u8; 64];

    // Send an initial non-blocking boot banner if a host terminal is already listening.
    let _ = write_with_timeout(
        &mut tx,
        b"\r\n[christmas-bulb] ESP32-C3 Rev A ready (type 'fwhelp' or 'diag selfcheck')\r\n",
    )
    .await;

    loop {
        match rx.read_async(&mut read_chunk).await {
            Ok(0) => {
                Timer::after(Duration::from_millis(20)).await;
            }
            Ok(n) => {
                for &byte in &read_chunk[..n] {
                    if let Some(line) = line_buf.push_byte(byte) {
                        resp.clear();
                        let now_ms = Instant::now().as_millis();
                        let should_reboot = {
                            let mut guard = app.lock().await;
                            let prev_adv = guard.should_ble_advertise(now_ms);
                            execute_console_line(&mut guard, line, now_ms, &mut resp);
                            let now_adv = guard.should_ble_advertise(now_ms);
                            if now_adv != prev_adv
                                || (now_adv
                                    && !guard.ble_stats().connected
                                    && guard.gatt_snapshot().adv_name_dirty)
                            {
                                BLE_ADV_CTRL.signal(());
                            }
                            guard.reboot_requested()
                        };
                        let _ = write_with_timeout(&mut tx, resp.as_str().as_bytes()).await;
                        if should_reboot {
                            // Give host USB CDC a moment to read "OK rebooting" before resetting.
                            Timer::after(Duration::from_millis(50)).await;
                            let mut guard = app.lock().await;
                            guard.execute_pending_reboot();
                        }
                    }
                }
            }
            Err(_) => {
                Timer::after(Duration::from_millis(50)).await;
            }
        }
    }
}

/// Write and flush bytes to USB Serial/JTAG with a bounded timeout so unplugged USB never stalls.
async fn write_with_timeout(
    tx: &mut UsbSerialJtagTx<'static, Async>,
    data: &[u8],
) -> Result<(), ()> {
    if data.is_empty() {
        return Ok(());
    }
    let write_fut = async {
        let mut rem = data;
        while !rem.is_empty() {
            match tx.write_async(rem).await {
                Ok(0) => break,
                Ok(n) => rem = &rem[n..],
                Err(_) => return Err(()),
            }
        }
        tx.flush_async().await.map_err(|_| ())
    };
    match embassy_time::with_timeout(Duration::from_millis(250), write_fut).await {
        Ok(res) => res,
        Err(_) => Err(()),
    }
}
