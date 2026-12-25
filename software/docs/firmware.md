# ESP32-C3 Firmware and Test Setup

Commands and code paths in this guide are relative to the `software/` directory.

The `firmware/` directory holds the draft bare-metal Rust firmware for the Rev A `ESP32-C3-MINI-1-N4` controller board, a board simulator, and a CLI test tool. It uses its own Cargo workspace so RISC-V settings (`riscv32imc-unknown-none-elf`) stay separate from host, WebAssembly, and iOS builds.

## Crates

| Path | Target | Purpose |
| --- | --- | --- |
| `firmware/bulb-fw-core` | `#![no_std]` (host + `riscv32imc`) | Firmware state machine, HAL traits, 3.2 MHz SPI+DMA encoder for SKC6812RGBW LEDs, battery ADC filter and fuel gauge, `SW1` button debouncer and gestures, TPS61023 boost enable sequence, dual-sector NOR flash store, BLE advertising/GATT adapter, and serial console commands. |
| `firmware/bulb-fw-esp32c3` | `riscv32imc-unknown-none-elf` | ESP32-C3 binary built with `esp-hal 1.3`, `esp-rtos 0.5`, `esp-radio 1.0-rc`, `trouble-host 0.7`, `esp-bootloader-esp-idf 0.7`, and Embassy async tasks. Includes `partitions.csv` and `--features qemu` for Espressif QEMU (`qemu-system-riscv32 -M esp32c3`). |
| `firmware/bulb-fw-pcb` | Host tests | Reads the KiCad files in `pcb/` and [compares them with the firmware](#check-the-firmware-against-the-boards). |
| `firmware/bulb-fw-sim` | Host native | Simulator for the Rev A board (`VirtualPcbHal`). Models NOR flash with power-loss fault injection, decodes SKC6812RGBW pulse timings, checks boost enable order, exposes a `bulb-client` WebSocket bridge, and runs integration tests and a 24-hour simulated run. |
| `firmware/bulb-fw-test` | Host native CLI | Test runner (`verify`, `bench`, `flash-and-test`, `virtual`, `qemu`, `usb`, `ble`, `elf-audit`, `sim-server`, `ports`). Prints tables and writes JSON and Markdown reports. |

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
- For the voltage readout and low-battery cutoff, samples go through a **median-5 + EMA** filter with a **5-sample low-battery debounce** and `120 mV` hysteresis. The [fuel gauge](#battery-level) uses every raw sample.
- You can save a per-board trim (`hw adc cal <850..1150>`) in NOR flash.

#### Battery level

Voltage alone is a poor meter. It rises by 100 mV or more while charging, drops when the bulb is unplugged or the LEDs turn on, and needs many minutes to settle. The [fuel gauge](../firmware/bulb-fw-core/src/gauge.rs) is a small Kalman filter that predicts these effects once a second and corrects its estimate with what is left over.

- **What it tracks:** charge, slow voltage settling, resistance of the pack and wiring, charge current, and how fast the pack really empties. The last one covers both a wrong capacity setting and errors in the LED current model.
- **Pack setup:** any 1S lithium-ion pack works. Setting the rated capacity (`batterycap <mAh>`) gives it a better start, and it learns the rest within a few hours of use. Cell type is not a setting because the common 3.7 V chemistries are close enough. `VSET` is open on Rev A, so the charger is wrong for LiFePO4 cells.
- **USB power:** Rev A cannot read the charger. The gauge compares "on battery" with "on USB power" and reports whichever explains the voltage better. An attached computer settles the question. Unplugging a bulb with dark or steady LEDs can go unnoticed, especially near full, so it may show as charging for a few hours or until a pattern runs. A full bulb that stays plugged in with dark or steady LEDs can also show as on battery.
- **0% and 100%:** 0% is the low-battery cutoff (`sleep lowbatt`). 100% is where the charger stops, about 4.1 V.
- **Memory:** the estimate survives deep sleep in RTC RAM. Flash gets a copy with every settings save and whenever the level has moved 10 points. After a power loss the first sample decides whether the copy still fits. If not, the gauge reads the level from the voltage, as swapped cells need. A higher voltage can also mean a charger, so it weighs both. Fuller cells can pass for charging for a few minutes, or longer if the copy was saved on the charger and the LEDs are dark or steady. New cells that start out on a charger can show as on battery, with too high a level, until they are nearly full.
- **Accuracy:** cells differ by up to 90 mV at the same charge, which can shift the level by 5 to 10 points or more in the lower half. Calibrate with `hw adc cal` first. An uncorrected 1% voltage error is worth about 5 points.

`hw batt` prints the level and what the gauge has learned.

### 4. Dual-Sector NOR Flash Storage (`bulb_cfg`)
- `partitions.csv` sets aside a 64 KiB `bulb_cfg` partition at `0x3F0000` in the 4 MiB flash. This leaves 3.875 MiB for the `factory` app.
- `StorageManager` writes 1024-byte CRC32 records across two 4 KiB sectors (4 slots per sector). It erases the other sector only before wrapping, so a power loss during write or erase keeps the previous valid record.
- Deep-sleep metadata (sleep state, low-battery latch, wall clock, sub-minute ms, and fuel gauge) lives in CRC32-checked RTC-FAST RAM (`#[esp_hal::ram(unstable(rtc_fast, persistent))]`) so 30 s wake cycles do not wear flash.
- Saves are delayed by 2 seconds (`SAVE_DEBOUNCE_MS`) so slider drags do not wear flash.
- Going back to older firmware keeps the settings, even if newer firmware saved a [light mode that the older one can't play](protocol.md#new-patterns-and-light-modes). If the bulb was playing it, it turns warm white. If it is in a preset, the preset acts as an empty one, but its bytes stay in flash. It works again after an update, unless you save over it.

### 5. BLE 5.0 GATT Peripheral (`esp-radio` + `trouble-host`)
- Uses the service and 4 characteristics (`Command`, `State`, `Telemetry`, `Frame`) from `docs/protocol.md`.
- Legacy advertising sends AD flags (`0x06`) and the 128-bit `SERVICE_UUID` (21 B <= 31 B).
- The scan response sends the UTF-8 `BulbName` (<= 26 B) and updates after `SetName`.
- Before sleep with a connected BLE client, `FirmwareApp` waits `250 ms` (`BLE_SLEEP_FLUSH_GRACE_MS`) so the ATT write reply and `is_sleeping = true` notification finish sending.

### 6. Sleep Policy and `SW1` (`IO9`)
- On ESP32-C3, only `GPIO0..=GPIO5` can wake the chip from Deep Sleep. `SW1` is on `GPIO9` with no external pull-up, so the firmware enables `Pull::Up`.
- When `wake_on_button = true`, the power policy requests **Light Sleep** (`GPIO9` low-level wake + RTC timer wake). Because `UsbSerialJtag` and `BleConnector` hold wake locks in `esp-hal 1.3.0` and `esp-radio 1.0.0-rc.0`, `enter_sleep()` refuses hardware light sleep while those locks are held and normal sleep currently runs as active-idle standby (with the 5 V boost rail off and BLE advertising paused outside periodic wake windows). True light-sleep standby current will be enabled only after wake-lock release is validated on Rev A hardware.
- On low battery (`<= low_battery_mv`) or when `wake_on_button = false`, the firmware uses **Deep Sleep** (~45–50 µA target, RTC timer or `SW2` reset wake).

## Production images

Build releases with [Nix](builds.md#quick-start) from the `software/` directory.
Apple silicon Macs, ARM Linux and x86-64 Linux all produce the same bytes.

```sh
nix build -L --no-update-lock-file .#firmware
(cd result && sha256sum --check SHA256SUMS)   # on macOS: shasum -a 256 -c SHA256SUMS
```

The `result` link points to an immutable directory. It contains `firmware.elf`
with debug information, `app.bin` for the factory partition at `0x10000`,
`merged.bin` for a full 4 MiB flash, `partitions.csv` and `SHA256SUMS`.
You can also download the [CI artifact](builds.md#download-builds), which CI
tested on an emulated chip.

### Find the commit behind a build

Different builds share a version number, so the firmware also reports a build ID,
the SHA-256 of its `firmware.elf`.

1. Send `hw info` on the [serial console](#flashing-and-serial-console) and copy
   the 64 characters after `build_id=`. USB test reports contain the ID too, and
   the web installer shows the start of it.
2. Find it in [builds.txt](https://github.com/stathopulos/christmas-light/blob/builds/builds.txt).
   Each line has a build ID, its commit and the date of that commit.
3. To check the list, build that commit [on any computer](#reproduce-a-ci-build).
   `sha256sum result/firmware.elf` (on macOS: `shasum -a 256 result/firmware.elf`)
   must print the same ID.

Firmware CI adds a line for each new build of `main` that passes. Commits that
don't change the firmware build the same ID, so only the first one is listed. An
ID that is missing comes from a pull request, a branch or someone's computer. The
ID covers the application, not the bootloader or partition table.

The list is a file on the `builds` branch. CI only adds to it with an ordinary
`git push`, which Git refuses if the existing list is not included.

### Reproduce a CI build

CI publishes its x86-64 Linux build. Checking it on another kind of computer, such
as a Mac, also catches faults that one computer would repeat in every build.

1. Check out the commit from [builds.txt](#find-the-commit-behind-a-build), or the
   one in the `source` line of the download's `BUILDINFO`. For pull requests,
   GitHub builds a temporary merge commit. If it is no longer available, use a
   clean checkout whose `git rev-parse 'HEAD^{tree}'` matches the `tree` line.
   Don't change the lockfiles.
2. Build the firmware in the checkout's `software/` directory and print its hash.
   The last line of `BUILDINFO` must be the same.

   ```sh
   nix build -L --no-update-lock-file .#firmware
   nix hash path "$(readlink -f result)"
   ```

3. Compare the downloaded files with yours. Only `BUILDINFO` and `test-reports`
   may be listed, because they are not part of the build.

   ```sh
   diff -r result /path/to/extracted-artifact
   ```

To check the [web installer](https://stathopulos.github.io/christmas-light/flash/),
compare the image it offers with your own build of `main`. No output from `cmp`
means they match.

```sh
nix build -L --no-update-lock-file .#flasher --out-link result-flasher
curl -fsS https://stathopulos.github.io/christmas-light/flash/firmware.bin | cmp - result-flasher/firmware.bin
```

### How builds stay identical

[Firmware CI](../../.github/workflows/firmware.yml) builds the image on x86-64
Linux, ARM Linux and an Apple silicon Mac, and fails if any file differs. It also
builds twice on x86-64 Linux with
[`--rebuild`](https://nix.dev/manual/nix/2.36/command-ref/new-cli/nix3-build.html).
Run `nix build -L --no-link --rebuild .#firmware` to do that yourself.

Every build starts with locked, vendored crate sources and an empty Cargo target
directory. The [board config](../firmware/bulb-fw-esp32c3/.cargo/config.toml) sets
the timestamp in the application descriptor to the Unix epoch. The
[Nix build](../nix/firmware.nix) replaces what would identify the computer:

- **Cargo's hashes** contain the host platform and the build directory. They end up
  in symbol names and decide the order of code in the image. A small `rustc`
  wrapper replaces both.
- **Source paths** in panic messages and debug info start with `/src` for this
  `software/` directory, `/cargo` for crates and `/rust` for the standard library.
- **The linker's version** in the ELF names the Rust release. By default it also
  says where the linker was built, which differs between Rust for Linux and macOS.

A plain `cargo build` does none of this, so its images differ between computers.

The GitHub ZIP, commit record and timed test reports are outside the reproducible
output. The commit is not in the image either, because then every commit would
change it. A [list](#find-the-commit-behind-a-build) links the two. When
releasing a new version, update `firmware/Cargo.toml`,
`firmware/bulb-fw-esp32c3/Cargo.toml` and both lockfiles together. The device
rejects a version that disagrees with BLE and serial telemetry.

## Running Automated Tests (No Hardware Needed)

On the release builder, run the same checks as [firmware CI](../../.github/workflows/firmware.yml).

```sh
nix build -L --no-link .#checks.x86_64-linux.firmware
nix run -L .#verify-firmware
```

The first command checks formatting, the `no_std` matrix, Clippy, unit tests
and the simulator. The second writes JSON and Markdown to `test-reports/`. It
checks that `app.bin` matches the merged image, audits the production ELF,
tests the virtual board and connects to an ephemeral WebSocket GATT bridge.
Espressif QEMU boots the exact production image until its main loop has lit the
LEDs for 240 frames, with [some gaps](#what-ci-never-runs-in-the-production-image).
A separate `--no-default-features --features qemu` image exercises UART
commands and flash persistence across reset, and runs the
[benchmarks](benchmarks.md). The diagnostic build stubs peripherals that QEMU
cannot emulate. Physical RF, power and LED behavior
still need a [bench test](board-test.md).

For fast local iterations on Linux or macOS, use the firmware shell.

```sh
nix develop .#firmware
cd firmware
cargo test --locked --workspace --all-features
cargo fw virtual
cargo fw sim-server
```

In a second terminal in `software/`, control the simulator.

```sh
nix run .#headless -- --transport ws --ws-url ws://127.0.0.1:9754/ws pattern fire
curl -s http://127.0.0.1:9754/api/hardware
```

### What CI never runs in the production image

QEMU has no working model of the LED output, battery ADC, USB console, pins or
Bluetooth core. [production_boot.rs](../firmware/bulb-fw-test/src/production_boot.rs)
attaches as a debugger and answers for their registers, so the image needs no
test code. The check (`QEMU-01`) passes once the console says it is ready,
Bluetooth starts advertising, 240 LED frames with valid timing are sent while the
5 V supply is on, and the boot count is saved to flash. A panic, CPU exception,
reset or hang before that fails it, and the report says where the firmware was.

After upgrading `esp-hal`, `esp-radio` or another driver, the firmware may wait
for a register that nothing answers. The report then names the last such register
it read and the value it got. Find out from the driver or the ESP32-C3 manual what
the chip would return, and add that to `Board` in `production_boot.rs`. Registers
outside the blocks in `MODELLED` need their block added there first.

These parts of the production image still never run in CI:

- **Radio calibration.** Espressif's closed-source `register_chipv7_phy` is
  skipped, because it tunes analog circuits that do not exist here.
- **Bluetooth after advertising is scheduled.** The modelled core never raises
  an interrupt, so nothing is sent or received. That leaves out connections,
  reads, writes, notifications, and pausing or renaming the advertising.
- **USB console input.** The ready message is sent, but no computer is attached
  and no command arrives.
- **Everything after the first four seconds, or that needs an event.** Changing
  or reloading settings, the button, sleep and wake, low battery, reboot and
  factory reset.
- **The ADC without factory calibration**, which only a module with blank eFuses
  would use.
- **The stack guard.** QEMU lacks the debug hardware behind it, so a stack
  overflow only fails the check if it breaks something else.

The models also cannot tell whether a peripheral has its clock, interrupts and
pin routing set up correctly, and none of the timing is real. The virtual board
and the QEMU build test the shared logic behind most of this list. The hardware
side needs a [board](board-test.md).

### Check the firmware against the boards

The firmware's pins, LED order and grid, battery divider, charger settings and LED rail voltage are constants in [hardware.rs](../crates/bulb-core/src/hardware.rs). A [test](../firmware/bulb-fw-pcb/tests/boards.rs) compares them with the committed `.kicad_pcb` files. Run it in `firmware/` after editing either side.

```sh
cargo test --locked -p bulb-fw-pcb
```

To move a pin, change its number in `hardware.rs`. The device firmware then does not compile until `main.rs` passes the new pin.

The test reads part values and the nets on the pads. It cannot see missing copper, the wires between the two boards, which way up the LED board sits in the bulb, or a schematic symbol whose pin names differ from the real part. `C15`, `R14` and the LED current limits are not compared either.

## Flashing and Serial Console

For first power-up, follow the [board test sequence](board-test.md).

The [web installer](https://stathopulos.github.io/christmas-light/flash/) writes
the latest build from `main` over USB-C and keeps saved settings. It needs Chrome
or Edge on a computer. See [how it is built and embedded](builds.md#web-installer).

To audit and flash a production build after the bench is ready, connect the
Rev A board over USB-C and pass the verified directory to the test tool. Replace
`result` with the extracted release directory on a different host.

```sh
nix run .#fw-test -- ports
nix run .#fw-test -- flash-and-test result --interactive --ble
```

The tool uses the selected ELF and partition table. It stops at the first test if
the board does not report the build ID of that ELF, and saves the ID in its
USB reports. `--skip-flash` tests the installed firmware instead, and still saves
the bulb's settings. Add the directory to require that build. Firmware from
before build IDs always fails the first test. With several boards connected,
choose one with `--port`. Writing `merged.bin` at address zero replaces the whole
flash, including saved settings.

For a local development image, run `nix develop .#firmware`, then
`cd firmware/bulb-fw-esp32c3` and `cargo run --locked --release`.
This builds, flashes and opens the serial monitor using the local toolchain.
Only the Nix build gives [identical bytes](#how-builds-stay-identical) everywhere.
Versions of `espflash` before 4.4 leave out the build ID, and the board then
prints `build_id=none`.

On the USB Serial/JTAG console (`IO18`/`IO19`), you can run `bulb_core::text_cmd` commands (`status`, `color warm`, `pattern fire`, `frame`, `sleep ...`) plus these firmware commands:

```text
hw info                                  Version, build ID, HW rev, boot count, reset reason, pins
hw pins                                  Current IO4/IO6/IO7/IO9 pin and rail snapshot
hw boost <on|off|auto>                   Manual TPS61023 5 V boost override
hw adc [cal <850..1150>]                 Read IO4 VBATT_ADC or set calibration trim
hw batt                                  Battery level, runtime and learned pack values
hw led <off|red|green|blue|white|walk|resume|raw idx r g b [w]>
hw button                                Current SW1 (IO9) state and press count
hw flash <info|save|verify|erase|factory-reset>
hw ble                                   BLE link and GATT command counters
hw sleep <status|light [s]|deep [s]>     Sleep status and manual sleep test
hw perf                                  Heap and stack use, frame times since the last call
diag selfcheck                           JSON firmware self-check (prefixed DIAG_JSON)
diag state                               JSON live state snapshot (prefixed DIAG_JSON)
reboot                                   Flush NOR flash and reset the chip
```
