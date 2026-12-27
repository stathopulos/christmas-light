//! UART0 interactive & diagnostic console used only under `--features qemu` with Espressif's
//! open-source `qemu-system-riscv32 -M esp32c3` emulator (`-serial stdio` or `-serial tcp:...`).

use bulb_core::Command;
use bulb_fw_core::{execute_console_line, FixedResponse, LineBuffer, CONSOLE_RESPONSE_BYTES};
use embassy_time::{Duration, Instant, Timer};
use esp_hal::uart::{UartRx, UartTx};
use esp_hal::Async;

use crate::{crash_test, SharedApp};

/// Serve the portable `bulb-fw-core` diagnostic console over QEMU's emulated `UART0`.
pub async fn run_uart_console(
    mut rx: UartRx<'static, Async>,
    mut tx: UartTx<'static, Async>,
    app: &'static SharedApp,
) -> ! {
    let mut line_buf = LineBuffer::<256>::new();
    let mut resp = FixedResponse::<CONSOLE_RESPONSE_BYTES>::new();
    let mut read_chunk = [0u8; 64];

    let _ = write_all(
        &mut tx,
        b"\r\n[christmas-bulb] ESP32-C3 Rev A (QEMU) ready (type 'fwhelp' or 'diag selfcheck')\r\n",
    )
    .await;

    loop {
        match rx.read_async(&mut read_chunk).await {
            Ok(0) => {
                Timer::after(Duration::from_millis(10)).await;
            }
            Ok(n) => {
                for &byte in &read_chunk[..n] {
                    if let Some(line) = line_buf.push_byte(byte) {
                        resp.clear();
                        if line == "bench" {
                            crate::bench::run(&mut resp);
                            let _ = write_all(&mut tx, resp.as_str().as_bytes()).await;
                            continue;
                        }
                        if let Some(kind) = line.strip_prefix("crash-test") {
                            if kind.trim() == "stall" {
                                crash_test::stall(app).await;
                            }
                            let usage = crash_test::run(kind.trim());
                            let _ = write_all(&mut tx, usage.as_bytes()).await;
                            continue;
                        }
                        let now_ms = Instant::now().as_millis();
                        // The tests don't have the time to wait for a full minute.
                        let secs = line.strip_prefix("clock-secs ").map(str::parse::<u64>);
                        let line = if let Some(Ok(unix_secs)) = secs {
                            let local_minute_of_day = (unix_secs / 60) as u16;
                            app.lock().await.apply_command(
                                Command::SyncClock {
                                    local_minute_of_day,
                                    unix_secs,
                                },
                                now_ms,
                            );
                            "info"
                        } else {
                            line
                        };
                        let should_reboot = {
                            let mut guard = app.lock().await;
                            execute_console_line(&mut guard, line, now_ms, &mut resp);
                            guard.reboot_requested()
                        };
                        let _ = write_all(&mut tx, resp.as_str().as_bytes()).await;
                        if should_reboot {
                            Timer::after(Duration::from_millis(25)).await;
                            let mut guard = app.lock().await;
                            guard.execute_pending_reboot();
                        }
                    }
                }
            }
            Err(_) => {
                Timer::after(Duration::from_millis(20)).await;
            }
        }
    }
}

/// Fail to start if the build date in the app descriptor says so. `bulb-fw-test` changes it, to see
/// the bulb go back to its previous firmware.
pub fn fail_on_request() {
    match core::hint::black_box(&crate::ESP_APP_DESC).date() {
        "panic" => panic!("requested by the test"),
        "hang" => loop {
            core::hint::spin_loop();
        },
        _ => {}
    }
}

async fn write_all(tx: &mut UartTx<'static, Async>, mut data: &[u8]) -> Result<(), ()> {
    while !data.is_empty() {
        match tx.write_async(data).await {
            Ok(0) => break,
            Ok(n) => data = &data[n..],
            Err(_) => return Err(()),
        }
    }
    tx.flush_async().await.map_err(|_| ())
}
