# ESP32-C3 Firmware & Off-Target Verification Architecture

The `firmware/` directory contains the draft bare-metal Rust firmware for the Rev A `ESP32-C3-MINI-1-N4` controller PCB alongside a physics-level virtual hardware simulator and DVT verification suite. It is intentionally isolated in its own Cargo workspaces under `firmware/` so RISC-V embedded target settings (`riscv32imc-unknown-none-elf`) never interfere with the host, WebAssembly, or iOS builds.

## Crate Layout

| Path | Target | Purpose |
| --- | --- | --- |
| `firmware/bulb-fw-core` | `#![no_std]` (host + `riscv32imc`) | Portable firmware state machine, HAL traits, 3.2 MHz SPI-DMA SKC6812RGBW waveform encoder/verifier, RC-safe battery ADC monitor, `SW1` debouncer & gesture recognizer, TPS61023 boost/sleep sequencer, crash-safe dual-sector A/B NOR flash store, BLE advertising/GATT snapshot adapter, and USB Serial/JTAG console shell. |
| `firmware/bulb-fw-esp32c3` | `riscv32imc-unknown-none-elf` | Bare-metal ESP32-C3 binary built on `esp-hal 1.3`, `esp-rtos 0.5`, `esp-radio 1.0-rc`, `trouble-host 0.7`, `esp-bootloader-esp-idf 0.7`, and Embassy async tasks. Includes `partitions.csv` and an opt-in `--features qemu` build profile for Espressif's open-source `qemu-system-riscv32 -M esp32c3`. |
| `firmware/bulb-fw-sim` | Host native | Physics-level Virtual Rev A PCB (`VirtualPcbHal`), authentic NOR flash simulator with mid-write/mid-erase power-loss injection, SKC6812RGBW pulse-width decoder, boost rail interlock checker, `bulb-client`-compatible WebSocket bridge, and full integration/soak tests. |
| `firmware/bulb-dvt` | Host native CLI | Unified host-simulated, Espressif QEMU, and hardware bench DVT runner (`verify`, `bringup`, `virtual`, `qemu`, `usb`, `ble`, `elf-audit`, `sim-server`, `ports`) emitting console tables plus JSON and Markdown reports. |

## Hardware Design Decisions (Derived from Rev A KiCad PCBs)

### 1. Glitch-Free SKC6812RGBW-WS Driving via SPI2 + GDMA (`IO7`)
- Rather than relying on RMT half-FIFO interrupt refills (which can jitter under BLE 5.0 radio ISRs on single-core ESP32-C3), the firmware drives `IO7` (`/LED_OUT_3V3`) using **SPI2 MOSI + GDMA** at exactly **`3.2 MHz`** (`80 MHz APB / 25`, zero clock error).
- Each LED bit maps to 4 SPI bits (`1.25 µs` period = `800 kHz`):
  - `0 -> 0b1000`: `T0H = 312.5 ns` (spec `300 ± 150 ns`), `T0L = 937.5 ns` (spec `900 ± 150 ns`)
  - `1 -> 0b1100`: `T1H = 625.0 ns` (spec `600 ± 150 ns`), `T1L = 625.0 ns` (spec `600 ± 150 ns`)
- All 9 LEDs (`LED9 -> LED1`, GRBW wire order) + 10 µs leading idle-low + 310 µs trailing reset latch fit in one **272-byte** DMA transfer (`680 µs` total, zero CPU involvement).

### 2. TPS61023 5 V Boost Rail Interlock (`IO6`)
- `IO6` (`/BOOST_EN`, external `R14` 100 kΩ pull-down) boots strictly LOW.
- On turn-on: `IO7` is held LOW, `IO6` is driven HIGH, and `PowerSequencer` enforces an **8 ms settle window** (`BOOST_SETTLE_MS`) for TPS61023 soft-start and SK6812 power-on reset before transmitting any frame.
- On turn-off / sleep: an all-black frame is flushed, `IO7` is driven idle LOW, a 2 ms dwell elapses, and `IO6` is driven LOW.

### 3. RC-Safe Battery ADC Filtering (`IO4` / `ADC1_CH4`)
- Rev A divides `+BATT` via `R16` (1 MΩ) / `R15` (1 MΩ) with `C15` (100 nF) to GND (`R_th = 500 kΩ`, `τ = 50 ms`).
- The firmware uses `Attenuation::_11dB` + ESP32-C3 eFuse curve calibration (`AdcCalCurve`) and samples at **1 Hz** (`20 τ`) so the SAR sampling capacitor never droops `C15`.
- Readings pass through a **median-5 + EMA** filter with **5-sample low-battery debounce** and `120 mV` hysteresis so brief LED current sag cannot false-trip deep sleep.
- Per-board trim (`hw adc cal <850..1150>`) is persisted in NOR flash.

### 4. Crash-Safe Dual-Sector A/B NOR Flash Persistence (`bulb_cfg`)
- Custom 4 MiB `partitions.csv` allocates a dedicated 64 KiB `bulb_cfg` partition at `0x3F0000` (leaving 3.875 MiB for the `factory` app).
- `StorageManager` appends 1024-byte CRC32-protected records across two alternating 4 KiB NOR sectors (4 slots/sector, sized to hold worst-case `BulbState` + 8 custom-sequence presets), erasing the peer sector only before wrapping so a power failure mid-write or mid-erase always falls back cleanly to the previous valid record. Volatile deep-sleep metadata (sleep state, low-battery latch, wall clock + sub-minute ms) lives in CRC32-checked ESP32-C3 RTC-FAST persistent RAM (`#[esp_hal::ram(unstable(rtc_fast, persistent))]`) so periodic 30 s deep-sleep wakes never wear NOR flash.
- Writes are debounced by 2 seconds (`SAVE_DEBOUNCE_MS`) so live BLE slider drags do not wear flash.

### 5. BLE 5.0 GATT Peripheral (`esp-radio` + `trouble-host`)
- Implements the exact `docs/protocol.md` service and 4 characteristics (`Command`, `State`, `Telemetry`, `Frame`).
- Primary Legacy Advertising carries AD Flags (`0x06`) + Complete 128-bit `SERVICE_UUID` (21 B <= 31 B), ensuring immediate discovery by `btleplug`, CoreBluetooth, and Web Bluetooth.
- Scan Response carries the dynamic UTF-8 `BulbName` (<= 26 B), automatically refreshed after `SetName`.
- Before entering sleep while a BLE central is connected, `FirmwareApp` waits `250 ms` (`BLE_SLEEP_FLUSH_GRACE_MS`) so the ATT write response and final `is_sleeping = true` notification flush cleanly over the air.

### 6. Rev A Sleep Policy & `SW1` (`IO9`) Pin Constraint
- On the ESP32-C3, only `GPIO0..=GPIO5` are RTC low-power wakeup pads; `SW1` is wired to `GPIO9` (with no external pull-up, so firmware enables `Pull::Up`).
- Therefore:
  - **Normal sleep with `wake_on_button = true`** uses **Light Sleep** (digital `GPIO9` low-level wake + RTC timer wake) so `SW1` wakes the bulb immediately.
  - **Low-battery cutoff (`<= low_battery_mv`)** or **`wake_on_button = false`** always uses **Deep Sleep** (~45–50 µA, RTC timer / `SW2` reset wake) to protect the Li-ion cell.

## Host-Simulated & QEMU Verification Commands (No Hardware Required)

Run the full automated Rust verification pipeline (formatting, `no_std` matrix, Clippy, unit/physics/NOR-crash/24h-soak tests, ESP32-C3 release build, `espflash` image packaging, 12-case virtual PCB DVT, ELF memory budget audit, in-process WS-bridge GATT conformance, and Espressif QEMU emulation DVT when `qemu-system-riscv32 -M esp32c3` is installed):

```bash
cd firmware && cargo run --bin bulb-dvt -- verify
```

To require and run the open-source Espressif QEMU (`espressif/qemu`, `qemu-system-riscv32 -M esp32c3`) emulation suite explicitly:

```bash
# Install an official release from https://github.com/espressif/qemu/releases
cd firmware && cargo run --bin bulb-dvt -- verify --require-qemu --qemu-bin /path/to/qemu-system-riscv32
```

The QEMU suite boots both the unmodified production merged image (verifying ESP32-C3 ROM, ESP-IDF 2nd-stage bootloader, and `bulb_cfg` partition loading) and the `--no-default-features --features qemu` RV32IMC runtime image (verifying `esp-hal`, `esp-rtos`, live `UART0` DVT console, `esp-storage` GD25Q32 SPI NOR flash writes/erases, and state persistence across `software_reset()`).

Run the live physics-backed virtual firmware hub and control it with the real `bulb` CLI:

```bash
# Terminal 1: start the physics-simulated Rev A firmware bridge
cd firmware && cargo run --bin bulb-dvt -- sim-server

# Terminal 2: control the simulated firmware using the standard CLI
cargo run -p bulb-cli -- --transport ws --ws-url ws://127.0.0.1:9754/ws pattern fire
cargo run -p bulb-cli -- --transport ws --ws-url ws://127.0.0.1:9754/ws status

# Inspect live simulated PCB rails, SK6812 pulse widths, flash wear & violations:
curl -s http://127.0.0.1:9754/api/hardware | jq
```

## Flashing & USB Console Commands

Build, audit, flash a physical Rev A board over USB-C, and run the guided bench DVT suites:

```bash
cd firmware && cargo run --bin bulb-dvt -- bringup --interactive --ble
```

Or flash manually with `espflash`:

```bash
cd firmware/bulb-fw-esp32c3
cargo run --release
```

Connect to the native USB Serial/JTAG console (`IO18`/`IO19`) at any time to run both standard `bulb_core::text_cmd` commands (`status`, `color warm`, `pattern fire`, `frame`, `sleep ...`) and hardware bringup / DVT commands:

```text
hw info                                  Firmware/HW rev, boot count, reset reason, pinout
hw pins                                  Live IO4/IO6/IO7/IO9 pin and rail snapshot
hw boost <on|off|auto>                   Manual TPS61023 5V boost override
hw adc [cal <850..1150>]                 Sample IO4 VBATT_ADC or set calibration trim
hw led <off|red|green|blue|white|walk|resume|raw idx r g b [w]>
hw button                                Live SW1 (IO9) state & press count
hw flash <info|save|verify|erase|factory-reset>
hw ble                                   BLE link & GATT opcode counters
hw sleep <status|light [s]|deep [s]>     Sleep policy status & controlled sleep tests
dvt selfcheck                            Machine-readable DVT_JSON firmware/HW self-check
dvt state                                Machine-readable DVT_JSON live telemetry snapshot
reboot                                   Cleanly flush NOR flash and software-reset chip
```
