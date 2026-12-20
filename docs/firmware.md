# ESP32-C3 Firmware and Test Setup

The `firmware/` directory holds the draft bare-metal Rust firmware for the Rev A `ESP32-C3-MINI-1-N4` controller board, a board simulator, and a CLI test tool. It uses its own Cargo workspace so RISC-V settings (`riscv32imc-unknown-none-elf`) stay separate from host, WebAssembly, and iOS builds.

## Crates

| Path | Target | Purpose |
| --- | --- | --- |
| `firmware/bulb-fw-core` | `#![no_std]` (host + `riscv32imc`) | Firmware state machine, HAL traits, 3.2 MHz SPI+DMA encoder for SKC6812RGBW LEDs, battery ADC filter, `SW1` button debouncer and gestures, TPS61023 boost enable sequence, dual-sector NOR flash store, BLE advertising/GATT adapter, and serial console commands. |
| `firmware/bulb-fw-esp32c3` | `riscv32imc-unknown-none-elf` | ESP32-C3 binary built with `esp-hal 1.3`, `esp-rtos 0.5`, `esp-radio 1.0-rc`, `trouble-host 0.7`, `esp-bootloader-esp-idf 0.7`, and Embassy async tasks. Includes `partitions.csv` and `--features qemu` for Espressif QEMU (`qemu-system-riscv32 -M esp32c3`). |
| `firmware/bulb-fw-sim` | Host native | Simulator for the Rev A board (`VirtualPcbHal`). Models NOR flash with power-loss fault injection, decodes SKC6812RGBW pulse timings, checks boost enable order, exposes a `bulb-client` WebSocket bridge, and runs integration tests and a 24-hour simulated run. |
| `firmware/bulb-fw-test` | Host native CLI | Test CLI (`verify`, `flash-and-test`, `virtual`, `qemu`, `usb`, `ble`, `elf-audit`, `sim-server`, `ports`). Prints tables and writes JSON and Markdown reports. |

These tools run automated firmware, simulator, QEMU, and basic board checks. They are not a full hardware validation test.

## Hardware Details (from Rev A KiCad Files)

### 1. SKC6812RGBW-WS LED Output via SPI2 + GDMA (`IO7`)
- RMT refills can jitter when the BLE radio interrupts the single-core ESP32-C3. To avoid that, the firmware drives `IO7` (`/LED_OUT_3V3`) with **SPI2 MOSI + GDMA** at **`3.2 MHz`** (`80 MHz APB / 25`, zero clock error).
- Each LED bit uses 4 SPI bits (`1.25 µs` period = `800 kHz`):
  - `0 -> 0b1000`: `T0H = 312.5 ns` (spec `300 ± 150 ns`), `T0L = 937.5 ns` (spec `900 ± 150 ns`)
  - `1 -> 0b1100`: `T1H = 625.0 ns` (spec `600 ± 150 ns`), `T1L = 625.0 ns` (spec `600 ± 150 ns`)
- All 9 LEDs (`LED9 -> LED1`, GRBW order), a 10 µs low lead-in, and a 310 µs low reset latch fit in one **272-byte** DMA transfer (`680 µs` total).

### 2. TPS61023 5 V Boost Enable Sequence (`IO6`)
- `IO6` (`/BOOST_EN`, external `R14` 100 kΩ pull-down) starts LOW.
- Turn-on: hold `IO7` LOW, drive `IO6` HIGH, and wait **8 ms** (`BOOST_SETTLE_MS`) before sending LED data.
- Turn-off or sleep: send an all-black frame, hold `IO7` LOW for 2 ms, then drive `IO6` LOW.

### 3. Battery ADC Filtering (`IO4` / `ADC1_CH4`)
- Rev A divides `+BATT` with `R16` (1 MΩ), `R15` (1 MΩ), and `C15` (100 nF) to GND (`R_th = 500 kΩ`, `τ = 50 ms`).
- The firmware uses `Attenuation::_11dB` with eFuse calibration (`AdcCalCurve`) and falls back to an uncalibrated formula if calibration fails.
- It samples at **1 Hz** (`20 τ`) so the ADC capacitor does not droop `C15`.
- Samples go through a **median-5 + EMA** filter with a **5-sample low-battery debounce** and `120 mV` hysteresis.
- You can save a per-board trim (`hw adc cal <850..1150>`) in NOR flash.

### 4. Dual-Sector NOR Flash Storage (`bulb_cfg`)
- `partitions.csv` sets aside a 64 KiB `bulb_cfg` partition at `0x3F0000` in the 4 MiB flash. This leaves 3.875 MiB for the `factory` app.
- `StorageManager` writes 1024-byte CRC32 records across two 4 KiB sectors (4 slots per sector). It erases the other sector only before wrapping, so a power loss during write or erase keeps the previous valid record.
- Deep-sleep metadata (sleep state, low-battery latch, wall clock, and sub-minute ms) lives in CRC32-checked RTC-FAST RAM (`#[esp_hal::ram(unstable(rtc_fast, persistent))]`) so 30 s wake cycles do not wear flash.
- Saves are delayed by 2 seconds (`SAVE_DEBOUNCE_MS`) so slider drags do not wear flash.

### 5. BLE 5.0 GATT Peripheral (`esp-radio` + `trouble-host`)
- Uses the service and 4 characteristics (`Command`, `State`, `Telemetry`, `Frame`) from `docs/protocol.md`.
- Legacy advertising sends AD flags (`0x06`) and the 128-bit `SERVICE_UUID` (21 B <= 31 B).
- The scan response sends the UTF-8 `BulbName` (<= 26 B) and updates after `SetName`.
- Before sleep with a connected BLE client, `FirmwareApp` waits `250 ms` (`BLE_SLEEP_FLUSH_GRACE_MS`) so the ATT write reply and `is_sleeping = true` notification finish sending.

### 6. Sleep Policy and `SW1` (`IO9`)
- On ESP32-C3, only `GPIO0..=GPIO5` can wake the chip from Deep Sleep. `SW1` is on `GPIO9` with no external pull-up, so the firmware enables `Pull::Up`.
- When `wake_on_button = true`, the power policy requests **Light Sleep** (`GPIO9` low-level wake + RTC timer wake). Because `UsbSerialJtag` and `BleConnector` hold wake locks in `esp-hal 1.3.0` and `esp-radio 1.0.0-rc.0`, `enter_sleep()` refuses hardware light sleep while those locks are held and normal sleep currently runs as active-idle standby (with the 5 V boost rail off and BLE advertising paused outside periodic wake windows). True light-sleep standby current will be enabled only after wake-lock release is validated on Rev A hardware.
- On low battery (`<= low_battery_mv`) or when `wake_on_button = false`, the firmware uses **Deep Sleep** (~45–50 µA target, RTC timer or `SW2` reset wake).

## Running Automated Tests (No Hardware Needed)

Run formatting, `no_std` builds, Clippy, unit tests, simulator tests, the ESP32-C3 release build, image export, ELF size checks, WebSocket GATT checks, and QEMU checks (when installed):

```bash
cd firmware && cargo run --bin bulb-fw-test -- verify
```

To require Espressif QEMU (`espressif/qemu`, `qemu-system-riscv32 -M esp32c3`):

```bash
# Install a release from https://github.com/espressif/qemu/releases
cd firmware && cargo run --bin bulb-fw-test -- verify --require-qemu --qemu-bin /path/to/qemu-system-riscv32
```

The QEMU suite boots two images:
- The production merged image (checks ROM, ESP-IDF bootloader, and `bulb_cfg` partition loading).
- The `--no-default-features --features qemu` image (checks `esp-hal`, `esp-rtos`, `UART0` console commands, emulated GD25Q32 flash writes and erases, and persistence across `software_reset()`).

Run the simulated firmware hub and control it with `bulb-cli`:

```bash
# Terminal 1: start the simulated firmware bridge
cd firmware && cargo run --bin bulb-fw-test -- sim-server

# Terminal 2: send commands with bulb-cli
cargo run -p bulb-cli -- --transport ws --ws-url ws://127.0.0.1:9754/ws pattern fire
cargo run -p bulb-cli -- --transport ws --ws-url ws://127.0.0.1:9754/ws status

# Read simulated rails, pulse timings, flash wear, and rule errors:
curl -s http://127.0.0.1:9754/api/hardware | jq
```

## Flashing and Serial Console

Build, check ELF sizes, flash a Rev A board over USB-C, and run interactive USB and BLE checks:

```bash
cd firmware && cargo run --bin bulb-fw-test -- flash-and-test --interactive --ble
```

Or flash directly with `espflash`:

```bash
cd firmware/bulb-fw-esp32c3
cargo run --release
```

On the USB Serial/JTAG console (`IO18`/`IO19`), you can run `bulb_core::text_cmd` commands (`status`, `color warm`, `pattern fire`, `frame`, `sleep ...`) plus these firmware commands:

```text
hw info                                  Firmware/HW rev, boot count, reset reason, pins
hw pins                                  Current IO4/IO6/IO7/IO9 pin and rail snapshot
hw boost <on|off|auto>                   Manual TPS61023 5 V boost override
hw adc [cal <850..1150>]                 Read IO4 VBATT_ADC or set calibration trim
hw led <off|red|green|blue|white|walk|resume|raw idx r g b [w]>
hw button                                Current SW1 (IO9) state and press count
hw flash <info|save|verify|erase|factory-reset>
hw ble                                   BLE link and GATT command counters
hw sleep <status|light [s]|deep [s]>     Sleep status and manual sleep test
diag selfcheck                           JSON firmware self-check (prefixed DIAG_JSON)
diag state                               JSON live state snapshot (prefixed DIAG_JSON)
reboot                                   Flush NOR flash and reset the chip
```
