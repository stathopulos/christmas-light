# ESP32-C3 Firmware and Test Setup

Commands and code paths in this guide are relative to the `software/` directory.

The `firmware/` directory holds the draft bare-metal Rust firmware for the Rev A `ESP32-C3-MINI-1-N4` controller board, a board simulator, and a CLI test tool. It uses its own Cargo workspace so RISC-V settings (`riscv32imc-unknown-none-elf`) stay separate from host, WebAssembly, and iOS builds.

## Crates

| Path | Target | Purpose |
| --- | --- | --- |
| `firmware/bulb-fw-core` | `#![no_std]` (host + `riscv32imc`) | Firmware state machine, HAL traits, 3.2 MHz SPI+DMA encoder for SKC6812RGBW LEDs, battery ADC filter and fuel gauge, `SW1` button debouncer and gestures, TPS61023 boost enable sequence, dual-sector NOR flash store, Bluetooth server, and serial console commands. |
| `firmware/bulb-fw-esp32c3` | `riscv32imc-unknown-none-elf` | ESP32-C3 binary built with `esp-hal 1.3`, `esp-rtos 0.5`, `esp-radio 1.0-rc`, `trouble-host`, `esp-bootloader-esp-idf 0.7`, and Embassy async tasks. Includes `partitions.csv` and `--features qemu` for Espressif QEMU (`qemu-system-riscv32 -M esp32c3`). |
| `firmware/bulb-fw-pcb` | Host tests | Reads the KiCad files in `pcb/` and [compares them with the firmware](#check-the-firmware-against-the-boards). |
| `firmware/bulb-fw-sim` | Host native | Simulator for the Rev A board (`VirtualPcbHal`). Models NOR flash with power-loss fault injection, decodes SKC6812RGBW pulse timings, checks boost enable order, exposes a `bulb-client` WebSocket bridge, and runs integration tests and a 24-hour simulated run. |
| `firmware/bulb-fw-test` | Host native CLI | Test runner (`verify`, `bench`, `flash-and-test`, `virtual`, `qemu`, `usb`, `crash`, `ble`, `sleep-discovery`, `sleep-drift`, `elf-audit`, `sim-server`, `ports`). Prints tables and writes JSON and Markdown reports. |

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

- **What it tracks:** charge, slow voltage settling, resistance of the pack, contacts and wiring, charge current, and how fast the pack really empties. The last one covers both a wrong capacity setting and errors in the load model.
- **Load:** the LEDs draw 8 mA per color channel and 16.5 mA per white channel at full level, so 367 mA from 5 V with everything on. The controller draws 70 mA. A Rev A board agrees with these numbers within about 5%.
- **Pack setup:** any 1S lithium-ion pack works. Setting the rated capacity (`batterycap <mAh>`) gives it a better start, and it learns the rest within a few hours of use. Cell type is not a setting because the common 3.7 V chemistries are close enough. `VSET` is open on Rev A, so the charger is wrong for LiFePO4 cells.
- **USB power:** Rev A cannot read the charger. The gauge compares "on battery" with "on USB power" and reports whichever explains the voltage better. An attached computer settles the question. Near full with dark or steady LEDs, the gauge can keep reporting USB after unplugging or report battery while still plugged in. Running a pattern gives it more load changes to measure.
- **Unplugging during light sleep** can take more than a day to detect. On the virtual board with a quiet ADC and a 170 mΩ pack, the first hourly check showing battery was at hour 2 with five-minute wakes and hour 3 with Bluetooth wake disabled. At 80 mΩ, waking draws about 70 mA more and drops the battery voltage by only 5.6 mV. With ±8 mV of simulated noise at the ADC pin (±16 mV at the battery) and ten-minute wakes, one run took 27 hours to first show battery. These are simulation examples, not detection deadlines for hardware.
- **0% and 100%:** 0% is the low-battery cutoff (`sleep lowbatt`). 100% is where the charger stops, about 4.1 V.
- **Runtime:** it is for the light mode as a whole, averaged over its animation, so it changes with the mode and not with every pulse or during a sleep fade.
- **Standby after disconnect** assumes the bulb stays dark without further use or scheduled changes. Switched off, it stays awake for five minutes and then alternates 30 seconds asleep with five seconds awake. Sleep mode starts with five seconds awake and uses the configured interval between windows, up to ten minutes even with BLE wake disabled. The gauge uses the active load for voltage sag at cutoff and the cycle average for slow polarization and discharge. The current readout still describes the current frame.
- **Standby accuracy** depends on the estimated 70 mA active draw from the discharge recording and an assumed 250 µA in light sleep. That gives about 10.2 mA over the regular off cycle, 1.39 mA with five-minute sleep intervals and 0.83 mA with ten-minute intervals. In the [virtual board tests](../firmware/bulb-fw-sim/tests/battery_gauge.rs) with a 500 mAh pack, predicted times ran about 11–12% long. Real standby current still needs a meter. Self-discharge and future use are outside the model. Standby estimates saturate at `runtime_min=65535` (“45+ days”).
- **Time to full:** the charge current stays level until the cells reach the charge voltage, then falls. The gauge works out how far along that is from the voltage and the current it infers, not from the level. It is a rough number: in simulation it is typically 20 to 40% off, and one reading in ten is twice as long as it should be, mostly near the end. It can be off by 2x if `batterycap` is wrong and the gauge does not know the pack yet. Current and time stay unknown while the estimated current is below termination or its standard deviation exceeds either 350 mA or 35% of the estimate. Starting on USB without a previous battery reading also requires a 30 mV rise in filtered voltage. A full pack at startup can therefore show USB power with no time estimate. After a reconnect, the displayed level can still round to 100% while the new charge is underway. The gauge reports zero minutes only after it confirms that charging has stopped. Then it also reports zero current.
- **Memory:** the estimate survives deep sleep in RTC RAM. The first low-current sample starts a timer. After 60 seconds of low current the gauge records full and allows the voltage to settle for the remainder of the first hour. Timed wakes retain this progress. Flash gets a copy with every settings save, when the level has moved 10 points, and when charging finishes. After a power loss the first sample decides whether the copy still fits. If not, the gauge reads the level from the voltage, as swapped cells need. A higher voltage can also mean a charger, so it weighs both. Fuller cells can pass for charging for a few minutes, or longer if the copy was saved on the charger and the LEDs are dark or steady. New cells that start out on a charger can show as on battery, with too high a level, until they are nearly full.
- **Battery contacts:** the resistance can jump when a contact in the holder moves. The gauge expects that when the bulb is plugged in, and recognizes it on battery once two samples in a row agree. After such a jump, the charge current is uncertain, and the level can lag by 10 to 15 points during the next charge.
- **Accuracy:** cells differ by up to 90 mV at the same charge, which can shift the level by 5 to 10 points or more in the lower half. Calibrate with `hw adc cal` first. An uncorrected 1% voltage error is worth about 5 points. On a [recorded 9 h discharge](../firmware/bulb-fw-sim/src/recording.rs) of a Samsung 50E the level stayed within 6 points, and the runtime was 10 to 20% too long.

`hw batt` prints the level and what the gauge has learned. `full_min=-1` and `charge_ma=-1` indicate unknown time and current respectively. Do not take `capacity_mah` for a measurement of the cells. It was within 10% on that recording, but in simulation it can be off by half for cells whose voltage curve differs most from the one the gauge assumes. `cargo run -p bulb-fw-sim --example replay_battery` in `firmware/` shows what the gauge makes of the recording.

### 4. Dual-Sector NOR Flash Storage (`bulb_cfg`)
- `partitions.csv` sets aside a 64 KiB `bulb_cfg` partition at `0x3F0000` in the 4 MiB flash. Two app slots of 1.875 MiB each hold the running firmware and room for [an update](#updates-over-bluetooth).
- `StorageManager` writes 1024-byte CRC32 records across two 4 KiB sectors (4 slots per sector). It erases the other sector only before wrapping, so a power loss during write or erase keeps the previous valid record.
- Deep-sleep metadata (sleep state, low-battery latch, wall clock, sub-minute ms, and fuel gauge) lives in CRC32-checked RTC-FAST RAM (`#[esp_hal::ram(unstable(rtc_fast, persistent))]`) so 30 s wake cycles do not wear flash.
- Saves are delayed by 2 seconds (`SAVE_DEBOUNCE_MS`) so slider drags do not wear flash.
- Going back to older firmware keeps the settings, even if newer firmware saved a [light mode that the older one can't play](protocol.md#new-patterns-and-light-modes). If the bulb was playing it, it turns warm white. If it is in a preset, the preset acts as an empty one, but its bytes stay in flash. It works again after an update, unless you save over it.

#### Clock and daily schedule

Every app sets the time when it connects. The daily schedule needs it.

| Restart | Time and schedule |
| --- | --- |
| `reboot`, crash, watchdog, new firmware, reset over USB, wake from deep sleep | Go on, including schedule times that passed meanwhile |
| `SW2`, which switches the chip off, or no power | Stop until an app connects |
| Brownout, RTC or super watchdog | Stop, unless the RTC timer went on |

An app's time replaces the bulb's. If it is up to ten minutes ahead, the bulb catches up with the schedule times in between. A larger jump, such as another time zone, skips them.

Once a second, the [firmware](../firmware/bulb-fw-core/src/clock.rs) saves the time and the count of the RTC timer in RTC memory, which does not wear out. After a restart, the timer shows how long ago that was. If its oscillator were off by 5%, a `reboot` would move the clock by up to 0.15 seconds and a hang by up to 0.65. `diag state` has the time as `clock_ms`, in milliseconds since midnight.

In light sleep the bulb times the interval with its internal RC oscillator. Its rate changes as the chip warms after waking. Starting with 0.1.4 the bulb compares the oscillator with the crystal on the first control tick at least 40 ms after wake, usually about 47 ms. It applies that measurement to the next sleep. The first sleep after boot still uses the startup calibration.

On one Rev A board, with the default 30 s interval, the clock gained 276 ms in a 10-minute [USB drift check](board-test.md#optional-usb-standby-clock-check) across 18 sleeps. The same board gained 663 ms on 0.1.3. With 300 s intervals the gains were 1.66 s and 2.30 s over about 632 s. These short runs include the awake windows and USB reconnect. Drift varies with temperature, wake interval and the previous sleep. Reconnect an app to set the time before relying on the schedule.

### 5. BLE 5.0 GATT Peripheral (`esp-radio` + `trouble-host`)
- Uses the service and 4 characteristics (`Command`, `State`, `Telemetry`, `Frame`) from `docs/protocol.md`.
- [The server](../firmware/bulb-fw-core/src/ble_gatt.rs) works with any HCI controller, so the [Bluetooth tests](#bluetooth-tests) run the same code as the bulb.
- Serves one client at a time and is not visible to others until that one leaves.
- `trouble-host` is pinned to a commit on its main branch, because anyone in range can crash its releases up to 0.8. Once a later release has the fixes, use it in [Cargo.toml](../firmware/bulb-fw-core/Cargo.toml) and remove what [firmware.nix](../nix/firmware.nix) does for Git dependencies.
- Legacy advertising sends AD flags (`0x06`) and the 128-bit `SERVICE_UUID` (21 B <= 31 B).
- The scan response sends the UTF-8 `BulbName` (<= 26 B) and updates after `SetName`.

### 6. Sleep Policy and `SW1` (`IO9`)

An idle dark bulb stops the radio and USB console so the ESP32-C3 can enter light sleep. A connected app or computer keeps it awake. [standby.rs](../firmware/bulb-fw-core/src/standby.rs) times each 5 s window **after** the sleep interval.

| Mode | First sleeps after last use | Time asleep between windows | Bluetooth and USB |
| --- | --- | --- | --- |
| Switched off, regardless of sleep settings | 5 minutes | 30 s | Both every 35 s |
| Asleep, `sleep blewake 30` (default) | 5 s | 30 s | Both every 35 s |
| Asleep, `sleep blewake 300` or `600` | 5 s | 5 or 10 minutes | Both every 305 or 605 s |
| Asleep, `sleep blewake off` | 5 s | 10 minutes | USB only every 605 s |

Other positive intervals are capped at 600 s. Plugging in a computer during light sleep leaves the port unavailable until the next window. With Bluetooth wake disabled, the bulb still measures its battery at each window. To wake it, briefly press `SW1` if button wake is enabled or send `wake` on the USB console once the port appears. Firmware on trial can still advertise for update confirmation.

- **`SW1`** ends light sleep, but not deep sleep, because `GPIO9` isn't an RTC pin. It has no external pull-up, so the firmware enables `Pull::Up`. With `sleep button off`, a sleeping bulb ignores every press except the factory reset after 8 seconds.
- **Low battery** (`<= low_battery_mv`) leads to **deep sleep** (~45–50 µA target, RTC timer or `SW2` reset wake). Waking from it is a restart.
- **If the radio stays silent** for 3 s although it should advertise, the chip restarts.

### 7. Crash Records

When the firmware crashes, it saves what happened, turns the LED power off and restarts at once. Saved settings are kept.

| `hw crash` | What happened | What is saved |
| --- | --- | --- |
| `panic` | The firmware noticed an error | Location, message and backtrace |
| `exception` | The processor stopped, for example on a bad address or a stack overflow | Kind, address and backtrace |
| `hang` | The main loop did not run for 10 seconds | Where the processor was, and backtrace |

Each record also has the time since the start, the number of crashes in a row and the build ID, which is the SHA-256 of `firmware.elf`.

Read the [public report](protocol.md#crash-and-recovery) without a cable using
`bulb --transport ble --device <id> crash`. Save the output to a file to use with `--log`.
Panic messages can contain private data and stay on the USB console. The optional eight-byte
event ID and its CRC follow the original record in the same sector. Older firmware can still
read the record and leaves that trailer erased when it writes a new one.

For the full report, connect the bulb over USB-C and pass the directory with the `firmware.elf` it was running. The tool prints the functions and lines that led to the crash, and refuses any other build.

```sh
nix run .#fw-test -- crash result
```

Or send `hw crash` on the [serial console](#flashing-and-serial-console), save the reply and add `--log <file>`. Closing the port or restarting the bulb does not lose the record. It stays until `hw crash clear` or a newer crash.

- **Where it is kept:** the crash itself only writes to RTC memory, which survives a reset. The next start copies the record to the third sector of `bulb_cfg`. People take the batteries out or press `SW2` before they look for a cable, and both clear RTC memory. A factory reset keeps the record.
- **Repeated crashes:** the first two restart at once. If they keep coming within a minute of starting, the bulb waits 10 seconds before the next try, then twice as long each time, up to 10 minutes. It looks dead meanwhile: the LEDs are off, and neither Bluetooth nor the console answers. Press and release `SW1` to start it now. `SW2` or removing all power also resets the count.
- **Temporary recovery.** From the third quick crash onward the bulb starts after the wait with factory defaults, including the default Bluetooth name and presets. It skips the settings scan and the retained clock. Changes during this boot work in memory only. Even a long run, a preset save, clearing the crash, or a restart for an update leaves the settings sectors alone. USB flash save and verify report `NotInitialized` and self-check reports `storage_ok=false` because the scan was skipped.
- **Retry saved settings.** Send `reboot` over USB, press `SW2` or cycle power. Any ordinary restart, including a deep sleep wake or an update, tries the original settings again. A historical crash alone never starts recovery. The owner key and firmware rollback still work, so you can install a fix before retrying.
- **Discard saved settings.** After the wait, hold `SW1` for eight seconds for a factory reset. This also releases ownership. To keep the owner, use USB `hw flash erase` then `reboot`. Successful erase ends recovery and enables saves again. Neither action clears the crash report.
- **Hangs:** if the processor was idle, something never woke the main loop, and the record cannot tell what. If interrupts were off, the watchdog resets the chip a second later and only the kind and an approximate time are left.
- **ROM code:** functions in the chip's ROM, such as `memcpy`, have no names, so look at the function below them, which called them. If one ROM function calls another, the caller of the first is missing.
- **Outside recovery:** the light is on or off as before, a sleep timer starts again, and the [clock and schedule](#clock-and-daily-schedule) go on.
- **Not recorded:** a crash while flash is being written looks like a hang without a backtrace, because the code that saves records is in flash itself.

`hw info` reports `reset=crash` after a panic or an exception, and `reset=watchdog` after a hang. `diag selfcheck` has the kind in `last_crash`, which does not fail the check.

The code is in [crash.rs](../firmware/bulb-fw-core/src/crash.rs) and its [device part](../firmware/bulb-fw-esp32c3/src/crash.rs).

## Updates over Bluetooth

> [!WARNING]
> This has worked on one Rev A board, also with broken firmware. Nobody has cut its power during an
> update yet. Don't claim a bulb that is closed up before the
> [open checks of step 9](board-test.md#step-9-updates-over-bluetooth) have passed.

**The first upgrade uses USB.** A bulb that predates Bluetooth updates needs the new bootloader
and two app slots. After that install, select the bulb again in each app. Its name and saved
settings stay the same, but it has a new Bluetooth address so that apps discover its update
feature. Subsequent wireless updates keep that address. If you pass `--device`, select the new
identifier from a fresh scan.

A bulb only takes updates from its owner. To become the owner, connect the bulb over USB once.
Whoever can plug in a cable can replace the firmware anyway, so the cable is proof enough.

```sh
bulb owner claim                        # with the bulb on a USB cable
bulb --transport ble update result/     # from then on, without one
```

`result/` is a [production image](#production-images) or an unpacked download. An update takes about
three to four minutes on a Rev A board. The bulb stays lit during the transfer, restarts, and keeps the new firmware
once `bulb` has reached it again. Until somebody claims a bulb, it refuses every update.

Close other Bluetooth clients before updating. After restart the CLI looks for
the original Bluetooth ID or USB port. For USB owner commands and updates use
`--port` to choose between boards. Leave out `--device` and `--transport`.
If the port changes during restart, check the running slot and outcome with
`update` on the USB console after the trial window before trying again.

**Your key.** The first claim makes a key pair. The bulb gets the public half. The private half
stays in `~/.christmas-bulb-owner.key`, a standard OpenSSH key file encrypted with a password that
you choose. Nothing secret ever goes over Bluetooth or to the bulb. One key works for all your bulbs.

| To | Do this |
| --- | --- |
| Use another computer | Copy the key file there, or anywhere else and pass `--key` |
| Change the password | `ssh-keygen -p -f ~/.christmas-bulb-owner.key` |
| Pass a bulb on | `bulb owner release` over USB, or hold `SW1` for 8 seconds |
| Recover from a lost key or password | Move the old key file away, then `bulb owner claim --replace` over USB |
| See who owns a bulb | `bulb owner status` over USB |

A claim survives updates, USB installs and losing power. A factory reset ends it, so that whoever
had the bulb before can't change its firmware any more. A damaged claim counts as none.

**Older firmware and replays.** Each signature covers a random number that the bulb makes for that
update, so somebody who records an update can't send it again later. The owner can go back to an
older version on purpose with `--allow-older`. Before sending, `bulb update` shows both versions,
for example `Updating firmware from 0.1.0 to 0.1.1.` It reports success only after confirmation.
You can reinstall the same version.

**If the new firmware is broken.** The image goes to the app slot that isn't running. Its first 256
bytes are written last, after the signature and SHA-256 were checked, so the bootloader never sees
unchecked data as firmware. The bootloader then starts the new image once. If it crashes, hangs,
loses power or can't be reached over Bluetooth before `bulb` confirms it, the next start is the
previous firmware again. That needs [our own build of the bootloader](../firmware/bulb-fw-esp32c3/bootloader/README.md),
because the one in `espflash` leaves this feature out. Firmware on trial doesn't save settings, in
case the previous version can't read them. During a trial, USB `reboot` discards temporary edits.
Flash save, verify, erase and factory reset (including the button gesture) are disabled until
confirmation or rollback.

**Limits.** The bulb needs 20% charge or USB power. The LEDs skip up to three frames for every 4 KiB,
when flash is erased, and stop for about half a second before the restart. Anybody in range can
still connect and send junk, as with any other command, but can't erase or start anything.

## Production images

Build releases with [Nix](builds.md#quick-start) from the `software/` directory.
Apple silicon Macs, ARM Linux and x86-64 Linux all produce the same bytes.

```sh
nix build -L --no-update-lock-file .#firmware
(cd result && sha256sum --check SHA256SUMS)   # on macOS: shasum -a 256 -c SHA256SUMS
```

The `result` link points to an immutable directory. It contains `firmware.elf`
with debug information, `app.bin` for the first app slot at `0x10000` and for
[updates](#updates-over-bluetooth), `merged.bin` for a full 4 MiB flash, `bootloader.bin`,
`partitions.csv` and `SHA256SUMS`.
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
change it. A [list](#find-the-commit-behind-a-build) links the two.

## When to raise the firmware version

If a pull request changes any byte of the production `app.bin` or `merged.bin`,
raise the version in that pull request. This includes bootloader, partition,
dependency and toolchain changes that affect the installed bytes. Leave it
alone for identical images, even if the commit, reports or debug files differ.

Use the next patch number for fixes, minor for new features and major for
incompatible changes. Use three decimal numbers from 0 to 255 without suffixes
because the bulb reports three bytes. Edit `workspace.package.version` in
`firmware/Cargo.toml` and `package.version` in `firmware/bulb-fw-esp32c3/Cargo.toml`.
The device build checks that the image version matches BLE and serial telemetry.
From `software/`, refresh and commit both firmware lockfiles alongside the
manifests. The top-level workspace has its own version.

```sh
(cd firmware && cargo metadata --format-version 1 > /dev/null)
(cd firmware/bulb-fw-esp32c3 && cargo metadata --format-version 1 > /dev/null)
```

Firmware CI builds the proposed merge and its exact `main` parent separately
with each checkout's locked Nix inputs. It reads the version from each app
image. If another change lands first, update the branch before merging.
Rerunning an old check still compares the same two commits. Requiring branches
to be up to date in the `main` rules can enforce this step.

On pushes to `main`, CI compares against the previous tip before listing a
build for the installer. To compare two production output directories locally,
run this from `software/`.

```sh
python3 ../.github/scripts/firmware_version.py /path/to/main/result ./result
```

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
commands and flash persistence across reset, crashes on purpose to check the
[crash records](#7-crash-records), and runs the [benchmarks](benchmarks.md). It also
takes firmware updates over the serial console: good ones, damaged ones, ones that
crash or hang, and nine that lose power on the way.
The diagnostic build stubs peripherals that QEMU cannot emulate. Physical RF, power and LED behavior
still need a [bench test](board-test.md).

For fast local iterations on Linux or macOS, use the firmware shell.

```sh
nix develop .#firmware
cd firmware
cargo test --locked --workspace --all-features
cargo fw virtual
cargo fw update-test --every-cut  # Needs Espressif's QEMU. Cuts the power at 22 moments.
cargo fw sim-server
```

In a second terminal in `software/`, control the simulator.

```sh
nix run .#headless -- --transport ws --ws-url ws://127.0.0.1:9754/ws pattern fire
curl -s http://127.0.0.1:9754/api/hardware
```

The simulated bulb runs in real time. As on the board, `reboot` and the end of deep sleep start the
firmware again, and nothing reaches the bulb during deep sleep.

### Bluetooth tests

[These tests](../firmware/bulb-fw-sim/tests/bluetooth/main.rs) run the device's
Bluetooth server on the simulated board. The server talks HCI to a small virtual
controller, and the clients on the other end share no code with it. The clock is
simulated too, so the whole suite takes a few seconds and gives the same result on
every run. It is part of the first command above. To run it alone, use
`cargo test -p bulb-fw-sim --test bluetooth` in `firmware/`.

Anyone in range can connect to the bulb. One of the tests plays strangers who send
broken messages, stop answering, vanish or bring a second client along, and checks
that the next client is served.

A virtual link can't show

- the ESP32-C3's own Bluetooth controller and its driver, or how they share the
  processor with the LEDs and flash
- radio timing, range and interference, or power use
- how a given phone or computer behaves, such as what it caches and which
  connection settings it picks
- the device's startup and main loop. The tests have a short loop of their own.

Check those on [a board](board-test.md#step-6-ble-tests-and-33-v-supply-droop-check)
and with the apps.

### Check the firmware against the boards

The firmware's pins, LED order and grid, battery divider, charger settings and LED rail voltage are constants in [hardware.rs](../crates/bulb-core/src/hardware.rs). A [test](../firmware/bulb-fw-pcb/tests/boards.rs) compares them with the committed `.kicad_pcb` files. Run it in `firmware/` after editing either side.

```sh
cargo test --locked -p bulb-fw-pcb
```

To move a pin, change its number in `hardware.rs`. The device firmware then does not compile until `main.rs` passes the new pin.

The test reads part values and the nets on the pads. It cannot see missing copper, the wires between the two boards, which way up the LED board sits in the bulb, or a schematic symbol whose pin names differ from the real part. `C15`, `R14` and the LED current limits are not compared either.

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

With `--ble` alone, keep other bulbs off because the strongest signal wins.
To select a specific bulb, append `--ble-device ID` to the command above, using
the full ID from `bulb --transport ble devices`. If no ID matches, the BLE checks
fail without trying a name or another bulb. USB and BLE targets are independent.
Only USB verifies the build ID.

Before flashing, the tool checks the ELF, bootloader and partition table
against the release's `SHA256SUMS` when present. A missing, duplicate or mismatched
entry for any of those files stops the flash. A hand-built directory containing
just the three files still works without a manifest. Use a trusted source and
keep the directory unchanged during the run. Checksums detect damaged files
but cannot authenticate a release.

The first USB test stops if the board does not report the build ID of that ELF.
The USB reports include the ID. `--skip-flash` tests the installed firmware instead, and still saves
the bulb's settings. Add the directory to require that build. Firmware from
before build IDs always fails the first test. With several boards connected,
choose one with `--port`. Writing `merged.bin` at address zero replaces the whole
flash, including saved settings and the owner.

A USB install writes the first app slot. If you run `espflash` yourself, pass the bundle's
`--bootloader`, and `--erase-parts otadata`. Otherwise a bulb that last updated over Bluetooth
keeps starting that firmware from its second slot. The web installer and the tools here do this.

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
hw boost [on|off|auto]                   Show or override TPS61023 5 V boost enable
hw adc [cal <850..1150>]                 Read IO4 VBATT_ADC or set calibration trim
hw batt                                  Battery level, runtime and learned pack values
hw led [off|red|green|blue|white|walk|resume|raw idx r g b [w]]
hw button                                Current SW1 (IO9) state and press count
hw flash <info|save|verify|erase|factory-reset>
hw ble                                   BLE link and GATT command counters
hw sleep [light [s]|deep [s]]            Sleep totals since boot and manual sleep test
hw perf                                  Heap and stack use, frame times since the last call
hw crash [clear]                         What stopped the firmware last time, or forget it
owner [claim <key> [replace]|release]    Who may update this bulb over Bluetooth
update [hex]                             Update status, or one message of the update protocol
diag selfcheck                           JSON firmware self-check (prefixed DIAG_JSON)
diag state                               JSON live state snapshot (prefixed DIAG_JSON)
reboot                                   Flush NOR flash and reset the chip
```
