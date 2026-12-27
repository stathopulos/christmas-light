//! Interactive & automated USB Serial/JTAG Console (`IO18` / `IO19`).
//!
//! Because `RXD0`/`TXD0` are unconnected on the Rev A PCB, native USB Serial/JTAG is the
//! sole wired flashing, and diagnostic interface. Plugging in USB-C immediately
//! gives full access to `hw ...`, `diag ...`, and every shared `bulb_core::text_cmd` command.
//!
//! The driver prevents light sleep, so a sleeping bulb disconnects it and looks for a computer from
//! time to time. See `bulb_fw_core::standby`.

use bulb_core::hardware::pins;
use bulb_fw_core::{execute_console_line, FixedResponse, LineBuffer, CONSOLE_RESPONSE_BYTES};
use embassy_futures::select::{select, Either};
use embassy_time::{Duration, Instant, Timer};
use esp_hal::peripherals::{IO_MUX, USB_DEVICE};
use esp_hal::usb::usb_serial_jtag::{Config, UsbSerialJtag, UsbSerialJtagRx, UsbSerialJtagTx};
use esp_hal::Async;

use crate::pads::Io;
use crate::{SharedApp, BLE_ADV_CTRL, CONSOLE_CTRL};

/// Async Embassy task that runs the console over native USB Serial/JTAG whenever the firmware wants it.
#[embassy_executor::task]
pub async fn usb_console_task(
    mut usb: USB_DEVICE<'static>,
    mut dp: Io<'static, { pins::USB_DP }>,
    mut dm: Io<'static, { pins::USB_DM }>,
    app: &'static SharedApp,
) {
    let mut first = true;
    loop {
        let Ok(driver) = UsbSerialJtag::new(
            usb.reborrow(),
            dp.reborrow(),
            dm.reborrow(),
            Config::default(),
        ) else {
            return;
        };
        let (mut rx, mut tx) = driver.into_async().split();
        if core::mem::take(&mut first) {
            // Send an initial non-blocking boot banner if a host terminal is already listening.
            let _ = write_with_timeout(
                &mut tx,
                b"\r\n[christmas-bulb] ESP32-C3 Rev A ready (type 'fwhelp' or 'diag selfcheck')\r\n",
            )
            .await;
        }
        serve(&mut rx, &mut tx, app).await;
        disconnect();
        // Dropping both halves releases their wake locks.
        drop((rx, tx));

        while !wanted(app).await {
            CONSOLE_CTRL.wait().await;
        }
    }
}

async fn wanted(app: &'static SharedApp) -> bool {
    let guard = app.lock().await;
    CONSOLE_CTRL.reset();
    guard.drivers_wanted()
}

/// Make the bulb look unplugged. A computer that is plugged in during a sleep would otherwise find a
/// device that doesn't answer. It looks at the pull-ups, which both the controller and the pads have.
fn disconnect() {
    let conf0 = USB_DEVICE::regs().conf0();
    conf0.modify(|_, w| {
        w.pad_pull_override().set_bit();
        w.dp_pullup().clear_bit();
        w.dm_pullup().clear_bit()
    });
    for pad in [pins::USB_DM, pins::USB_DP] {
        IO_MUX::regs()
            .gpio(usize::from(pad))
            .modify(|_, w| w.fun_wpu().clear_bit());
    }
    conf0.modify(|_, w| w.usb_pad_enable().clear_bit());
}

/// Serve line-oriented console I/O until the firmware no longer wants the console.
async fn serve(
    rx: &mut UsbSerialJtagRx<'_, Async>,
    tx: &mut UsbSerialJtagTx<'_, Async>,
    app: &'static SharedApp,
) {
    let mut line_buf = LineBuffer::<256>::new();
    let mut resp = FixedResponse::<CONSOLE_RESPONSE_BYTES>::new();
    let mut read_chunk = [0u8; 64];
    // After a restart, a cut-off line of the bootloader's log still waits in front of the first reply.
    let mut before_reply: &[u8] = b"\r\n";

    loop {
        let read = match select(rx.read_async(&mut read_chunk), CONSOLE_CTRL.wait()).await {
            Either::First(read) => read,
            Either::Second(()) => {
                if wanted(app).await {
                    continue;
                }
                return;
            }
        };
        match read {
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
                            let prev_adv = guard.should_ble_advertise();
                            execute_console_line(&mut guard, line, now_ms, &mut resp);
                            let now_adv = guard.should_ble_advertise();
                            if now_adv != prev_adv
                                || (now_adv
                                    && !guard.ble_stats().connected
                                    && guard.gatt_snapshot().adv_name_dirty)
                            {
                                BLE_ADV_CTRL.signal(());
                            }
                            guard.reboot_requested()
                        };
                        let _ = write_with_timeout(tx, core::mem::take(&mut before_reply)).await;
                        let _ = write_with_timeout(tx, resp.as_str().as_bytes()).await;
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
async fn write_with_timeout(tx: &mut UsbSerialJtagTx<'_, Async>, data: &[u8]) -> Result<(), ()> {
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
