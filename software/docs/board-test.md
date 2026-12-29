# Rev A Board Test Checklist

Use this checklist to test the first assembled Rev A controller and LED boards. It comes from `pcb/controller/controller.kicad_pcb`, `pcb/controller/production/controller.csv`, and `pcb/leds/leds.kicad_pcb`.

Run the `nix` commands from the `software/` directory. Do the steps in order. This helps you find assembly faults before you connect a battery or the LED board.

## Test Points and Connectors

| Ref | Net | Expected Voltage | Notes |
| --- | --- | --- | --- |
| `TP1` | `/D+` (`IO19`) | USB FS D+ | Native USB Serial/JTAG (ESD protection: `D2`) |
| `TP2` | `/D-` (`IO18`) | USB FS D- | Native USB Serial/JTAG (`RXD0`/`TXD0` are not connected) |
| `TP3` | `+3V3` | `3.30 V ± 2%` | Output of `U4` (`ME6210A33M3G`) |
| `TP4` | `BQ25302 REGN` / `D3-A` | `~4.6 V` (USB connected) | Internal LDO of `U1` (`BQ25302`), feeds `D3` and the `TS` divider |
| `TP5` | `/CH_EN` | `0 V` (pulled down by `R7`, 100 kΩ) | Pull to `3.3 V` to turn off charging during bench tests |
| `J1` / `J2` | `+BATT` / `-BATT` | `3.0 V – 4.2 V` | 1-cell Li-ion pack (protected by `U6`, `XB7608AJ`) |
| `J3` / `J4` / `J5` | `+5V` / `/Dout` / `GND` | `4.95 V` when `BOOST_EN=1` | Connects to LED board `J1` (`+5V`), `J2` (`/data_in`), `J3` (`GND`) |

## Step 0: Visual Check and Continuity (No Power)

1. Check the orientation and polarity of: `U1` (`BQ25302`), `U3` (`ESP32-C3-MINI-1-N4`), `U4` (`ME6210`), `U5` (`TPS61023`), `U6` (`XB7608AJ`), `D1` (`SS34`), `Q1` (`AO3401A`), `USB1`, and `LED1..LED9` (`SKC6812RGBW-WS`).
2. Disconnect the battery, USB cable, and LED board. With a multimeter in ohms mode, check that there is no short circuit (`> 1 kΩ` after capacitors charge) between `GND` (`J5`) and:
   - `VBUS`
   - `+BATT` (`J1`)
   - `+4V` (cathode of `D1` / `C9`)
   - `+3V3` (`TP3`)
   - `+5V` (`J3`)
3. Measure the `R15` / `R16` divider:
   - `/VBATT_ADC` to `GND`: `~1.0 MΩ`
   - `J1` (`+BATT`) to `/VBATT_ADC`: `~1.0 MΩ`

## Step 1: First Power-Up (No Battery, No LED Board)

1. Power the board from a current-limited USB supply (`<= 250 mA`) or through a USB power meter.
2. Check that idle current before flashing is `< 80 mA` and that no parts feel hot.
3. Measure DC voltages against `J5` (`GND`):
   - `TP3` (`+3V3`): **`3.23 V – 3.37 V`**
   - `TP4` (`BQ25302 REGN`): **`~4.5 V – 4.8 V`**
   - `J3` (`+5V` with `BOOST_EN` pulled LOW by `R14`): **`< 0.2 V`**
4. Connect USB-C to your computer and check that the ESP32-C3 USB Serial/JTAG port appears:
   ```bash
   nix run .#fw-test -- ports
   ```
   If an unprogrammed chip resets in a loop, hold `SW1` (`IO9`), press and release `SW2` (`EN`), then release `SW1` to enter download mode.

## Step 2: Flash Firmware and Check Serial Console (No Battery, No LED Board)

1. From the `software/` directory, use a [verified production bundle](firmware.md#production-images). Replace `result` with the extracted directory if using a CI download.
   ```bash
   nix develop .#firmware
   espflash flash --chip esp32c3 --flash-size 4mb --bootloader result/bootloader.bin \
     --partition-table result/partitions.csv --erase-parts otadata result/firmware.elf
   ```
2. Open the serial port (`/dev/cu.usbmodem*`) or run `espflash monitor`. Send:
   ```text
   hw info
   hw flash verify
   ```
3. Check that:
   - `hw info` reports the `build_id` that `sha256sum result/firmware.elf` prints, `hw_rev=1` and `chip=ESP32-C3-MINI-1-N4`.
   - `hw flash verify` prints `OK flash_verify seq=...`.
4. Check that a [restart keeps the clock](firmware.md#clock-and-daily-schedule). The emulator has no RTC timer. `clock_ms` in `diag state` is the time in milliseconds since midnight.
   - It is `null` after connecting power. Send `clock 12:00` when a watch shows a full minute, then `reboot` ten times. It should be less than a second off the watch.
   - Send `off`, `sleep schedule 17:00 23:00` and `clock 16:59`. Wait 59 seconds and send `reboot`. Afterwards `status` should say `[ON]`.
   - Flash the firmware again. The time should still be right.
   - Press `SW2`. The time should be `null`.

Wait until [Step 5](#step-5-battery-charger-and-adc-calibration) to run the guided USB checks with the battery or bench supply and LED board connected. Test `USB-02` expects a `2.40–4.35 V` battery voltage on `+BATT` (`IO4` reads half the battery voltage through `R16`/`R15`, or `1.20–2.18 V`), and `USB-04` checks the 9 LEDs.

## Step 3: Check the 5 V Boost Rail (No LED Board)

1. On the serial console, send:
   ```text
   hw boost on
   ```
2. Measure `J3` (`+5V`) against `J5` (`GND`). It should read **`4.95 V ± 2%`** (`4.85 V – 5.05 V`, set by `R8 = 732 kΩ` and `R9 = 100 kΩ`).
3. Send `hw boost off` and check that `J3` drops to `0 V`.
4. Send `hw boost auto` to return control to the firmware.

## Step 4: Connect and Check the LED Board

1. Remove power. Wire controller `J3`/`J4`/`J5` to LED board `J1` (`+5V`), `J2` (`/data_in`), and `J3` (`GND`) with 26–28 AWG wire.
2. Reconnect USB-C and test each color channel and the LED order:
   ```text
   hw led red      # All 9 LEDs show red (checks GRBW byte order)
   hw led green    # All 9 LEDs show green
   hw led blue     # All 9 LEDs show blue
   hw led white    # All 9 LEDs show warm white (~3000K)
   hw led walk     # One lit LED moves from LED9(2,2) to LED1(0,0)
   hw led resume
   ```
3. Check the current limit:
   ```text
   brightness 100%
   color 255 255 255 255
   diag state
   ```
   Check that `led_5v_ma` is 367 and that the measured 5 V rail current is within about 10% of that.
4. Optional oscilloscope check on `J4` (`/Dout`): check for a clean 5 V signal from `U2` (`SN74LV1T34`), `T0H ≈ 312 ns`, `T1H ≈ 625 ns`, and a LOW reset gap `>= 300 µs` while BLE is active.

## Step 5: Battery, Charger, and ADC Calibration

1. Disconnect USB-C first.
   - **Warning:** Do not connect USB-C charging power while a bench supply is connected to `J1`/`J2` unless you pull `TP5` (`/CH_EN`) to `3.3 V` to disable `BQ25302` charging, or use an isolated supply rated for reverse current (or a series blocking diode). Otherwise `U1` will try to push charge current back into the bench supply.
   - **Warning:** Do not short `J2` (`-BATT`) to `GND`; they are on opposite sides of `U6` (`XB7608AJ`) and bridging them bypasses battery protection.
   - Connect a current-limited, isolated bench supply (`3.80 V`, `1.5 A` limit) to `J1` (`+BATT`) and `J2` (`-BATT`). If `U6` starts latched off, apply USB `VBUS` briefly (with `/CH_EN` pulled to `3.3 V` or reverse-current protection in place) to wake it.
2. Reconnect USB-C (keeping `/CH_EN` at `3.3 V` or reverse-current protection active). Send `hw adc` over USB and compare `batt_mv` with your multimeter voltage across `J1`–`J5`.
   - If the error is more than `15 mV`, calculate `permille = round(1000 * dmm_mv / reported_mv)` and save it:
     ```text
     hw adc cal <permille>
     hw flash save
     ```
3. Check low-battery shutdown:
   - Disconnect USB-C. Lower the bench supply to `3.15 V` and wait about 15 seconds (filter settling plus 5 samples).
   - Check that the LEDs turn off (`BOOST_EN = LOW`) and the ESP32-C3 enters Deep Sleep above the `XB7608AJ` cutoff (`~2.4 V`).
4. Check charging and power path:
   - Disconnect the bench supply and USB-C.
   - Connect a partly discharged Li-ion cell (`~3.7 V`) to `J1`/`J2`. Plug in USB-C (`5 V`) and release `TP5` (`/CH_EN`) so `R7` pulls it LOW.
   - Check that green LED `D3` turns on, charge current flows (up to `~2 A` with `R4 = 20 kΩ`), and `+3V3` does not brown out.
   - Check the fuel gauge over Bluetooth with `nix run .#cli -- --transport ble status`, because the console needs a computer on USB. Set a pattern on the bulb, note the level, then plug in a wall charger. A `+` after the voltage means charging. It should appear within a few seconds, and go away soon after you unplug it. The level should move by no more than a few points, although the voltage jumps. On a partially charged pack, allow several minutes for the current and time to full to appear. Both can become unknown again near termination.
   - After a full charge, check that the level is 100% and that the cell measures about `4.1 V`. `VSET` is open, so `4.2 V` is not expected.
5. With the LED board and battery (or bench supply) connected, run the guided USB and BLE checks. They stop if the board runs a different build than `result`. If several bulbs are nearby, copy the intended bulb’s full ID from `bulb --transport ble devices` on this computer and replace `ID` below:
   ```bash
   nix run .#fw-test -- flash-and-test result --skip-flash --interactive --ble --ble-device ID
   ```
   `--ble-device` requires `--ble`. If the full ID is missing from the scan, the BLE checks fail without changing any bulb over Bluetooth. Names and partial IDs do not match. With `--ble` alone, keep other bulbs off because the strongest signal wins. The ID does not prove the BLE bulb is the USB board. Only the USB report includes the build ID.

   `flash-and-test` starts Bluetooth checks only after USB passes. The USB runner sends `hw boost auto` after the rail check and `hw led resume` after each LED test, even if a command failed. If it cannot confirm a reset after two attempts, it stops. Reconnect the same board and send the command named in the report before continuing.

   For USB only, run `nix run .#fw-test -- usb --firmware result --port /dev/ttyACM0 --interactive`. Replace `/dev/ttyACM0` with the port listed in Step 1.

## Step 6: BLE Tests and 3.3 V Supply Droop Check

1. Probe `TP3` (`+3V3`) with an oscilloscope (AC coupled, 50 mV/div) while BLE advertises and transfers data. `U4` (`ME6210A33M3G`) is low quiescent current (`1.6 µA`) and rated to ~300–500 mA depending on bin. ESP32-C3 TX bursts can reach ~250–330 mA. Check that `+3V3` stays above `3.05 V` and that `hw info` does not report `reset=brownout`.
2. Run the automated BLE GATT test suite:
   ```bash
   nix run .#fw-test -- ble \
     --json-report test-reports/ble-revA.json \
     --md-report test-reports/ble-revA.md
   ```
   To target one bulb, add `--ble-device ID` using the full ID from `bulb --transport ble devices`.
   The older `--device` filter matches exact IDs and exact or partial names. Keep other bulbs off when
   testing without an exact ID. Bluetooth does not report the build ID, so BLE reports have
   none. The USB report from Step 5 does.

   The suite syncs the clock, changes the lights and flashes Identify for about two seconds.
   It never sets the current limit above the original setting. At the minimum (50 mA)
   it can only write the same limit. Leave the controls alone until the report appears.

   Even if a check fails, `GATT-05` attempts to restore the mode or active preset,
   brightness, current limit, power and sleep status. It reads back State and Telemetry
   before disconnecting. Clock sync stays in effect. If the link drops or you stop the
   process, check the settings manually. A failed cleanup can leave test settings saved.

   The live test refuses an already connected bulb. If a GATT request times out
   or is cancelled in flight during the checks, the suite disconnects and drops
   the blocked session. It tries once to reconnect by the original peripheral ID
   for cleanup only. Allow 40 seconds for this attempt or the value of `--timeout`
   if longer. The failed check still fails. A timeout during restoration does
   not trigger a retry.

   To check recovery on a bench build, record the original settings, then delay
   the Frame read response beyond 30 seconds while Fire runs. Allow the next
   connection to proceed normally. Check that `GATT-03` fails, `GATT-05` reports
   verification on a fresh link and the recorded settings match a separate read.
   Repeat with the bulb unavailable for reconnection. Expect `GATT-05` to fail
   and check the bulb manually when it returns. With a preconnected bulb visible
   to the host, confirm the suite exits before clock sync and leaves the link open.

   Before changing settings, the suite rejects unknown patterns, limits outside the
   supported range, and running sleep timers or fades whose remaining time cannot be
   set. For a custom mode that needs more than 20 bytes to restore, it first tries a
   read-only RequestState command padded to the same length. If that write fails,
   reconnect with a larger ATT MTU or select a shorter pattern.
3. While an app is connected and a pattern runs, send `hw perf` twice, a few seconds apart. Check that `frame_max_us` stays below 16000, or about 20000 if a setting was just saved, and that `heap_peak` leaves room in `heap_size`. The [benchmarks](benchmarks.md#on-a-board) cannot include the radio.
4. Use the [physical iPhone checklist](iphone-check.md) for the phone checks.
   Test basic control from `bulb-cli`, `bulb-web`, and iOS (`bulb --transport ble devices`, `bulb --transport ble pattern fire`).

## Step 7: Sleep and Button

At the default 30 s sleep interval, a sleeping bulb switches its radio and USB port off and on about 2,500 times a day. The emulator has neither, so repeat 1 to 3 after every change to sleep, the radio or their crates. `reset=` in `hw info` must stay the same throughout.

1. **Over USB**, record `ble_wake_s` and `wake_on_btn` from `hw sleep`. For the baseline checks use `sleep blewake 30` and `sleep button on`. Firmware before 0.1.2 needs the Bluetooth CLI for both settings (see below). Send `hw sleep light 10800`, which sleeps as if no computer were attached. The port comes back for 5 s in every 35 s. After three hours it stays, and `hw sleep status` should show about 300 `light_sleeps` and an `asleep_s` of about 9,000. `heap_used` in `hw perf` should be what it was before.
   To exercise more radio restarts in one hour, use a shorter interval. On firmware 0.1.2 or later, send `sleep blewake 1` over USB. Confirm `ble_wake_s=1` with `hw sleep`, record `boot_count` and `heap_used`, then send `hw sleep light 3600`. Expect about 600 sleeps, the same boot count and no heap growth. Restore `sleep blewake 30` for the baseline checks and verify it with `hw sleep`.

   Firmware 0.1.2 also accepts `sleep button off`, `sleep button on` and `sleep fade 30s` over USB. On older firmware, run these settings from a terminal with the Bluetooth CLI, for example `bulb --transport ble sleep blewake 1` and `bulb --transport ble sleep blewake 30` to restore the default. USB still supports `hw sleep` for readback.

2. **On battery:** disconnect USB-C and all apps, and measure the current in series with `J1` (`+BATT`).

   | State | Expected |
   | --- | --- |
   | Solid warm white (default) | 150 to 450 mA, depends on brightness |
   | Switched off, for the first 5 minutes | 60 to 90 mA |
   | Then, and asleep at the default interval | below 1 mA, and 60 to 90 mA for 5 s in every 35 s |
   | Low battery (lower the supply to 3.10 V) | below 80 µA within 2 minutes |

3. **While it draws less than 1 mA**, test each item separately with the bulb switched off and again asleep at the default settings. Disconnect clients and return to standby between checks.
   - `nix run .#cli -- --transport ble status` finds it within 40 s, and the LEDs stay dark.
   - A short press of `SW1` lights it.
   - After plugging in a computer, the port appears within 35 s.
4. **Longer intervals and disabled Bluetooth wake.** Set `sleep blewake 300`, then `sleep now`, and disconnect USB and apps. Expect a 5 s window every 305 s. Run `nix run .#cli -- --transport ble --ble-timeout 320 status` and check that the LEDs stay dark. Repeat with `sleep blewake 600`, a 605 s cycle and `--ble-timeout 620`. Check USB separately after each change. Allow a full cycle for the port to appear.
   - With `sleep blewake off` and the bulb asleep, check that Bluetooth stays hidden through a full 605 s cycle on confirmed firmware. A short press of `SW1` should wake it with button wake enabled. With both wake options off, connect a computer, wait up to about 605 s for the USB port and send `wake`.
   - Switch the bulb off with `off` instead of `sleep now`. Even with both wake options off, repeat the checks in item 3 after five minutes.
   - Restore the recorded settings and verify them with `hw sleep` if you stop here. A recorded `ble_wake_s=0` means `sleep blewake off`. The factory reset in the next step erases the settings and owner record. Restore the saved flash at the end of that test.
5. **With `sleep button off`**, a sleeping bulb stays dark when you press `SW1` or hold it for 5 s. Holding it for 9 s resets it to its default name and settings.
6. **Awake**, a short press of `SW1` toggles the light, 1.5 s shows the next preset, 3 s flashes Identify, and 8 s is the factory reset. `owner` on the console then answers `OK owner=none`.

### Optional Bluetooth standby check

While the bulb is awake, copy its exact ID from `bulb --transport ble devices` and close other Bluetooth apps. From `software/`, run `nix build .#fw-test -o fw-test` first so a build cannot delay the start.

- **On battery**, switch the bulb off and wait at least six minutes. Repeat after `sleep now fade=0`. Start just after a wake window closes if you can see the current drop.
- **With a USB cable**, use the default 30-second sleep interval and send `hw sleep light 120`. Close the console and start the probe as soon as the port disappears. This tests a sleeping bulb while it ignores the computer. For longer intervals, increase the time the bulb ignores USB so it extends beyond the entire test.

```sh
./fw-test/bin/bulb-fw-test sleep-discovery --device ID --timeout 40
```

Expect dark LEDs and `total_ms` at most 40,000 by default. Check `state=off` or `state=asleep` against the test you ran. The reported `ble_wake_s` setting applies only while asleep. Allow the configured interval (up to 600 seconds) plus 10 seconds. If Bluetooth wake is disabled, skip the asleep case.

Record `standby_min` for each case. It estimates minutes after the app and USB disconnect, even when the connection is keeping the bulb awake. A reading of `0` is valid near cutoff. The probe prints `65535+` at saturation and `unknown` when the [standby flag](protocol.md#telemetry) is absent. An older bulb may report only its active runtime.

`connect_ms` includes adapter startup, scanning and GATT setup. They share one deadline with both full reads. The probe requires the full peripheral ID and refuses an existing connection. `total_ms` excludes disconnect. Stopping the scan and releasing the connection can delay exit briefly past the deadline. The probe sends no commands or clock sync. A connection can keep the bulb awake, so repeat the idle wait between runs. A successful read proves reachability. Cached peripheral details cannot establish when an advertisement arrived or verify standby current.

### Optional USB standby clock check

For either USB run in Step 7, use this command from `software/` in place of the manual `hw sleep light` command. Use a port path that returns after USB reconnects. Start with the clock set, the bulb already sleeping and BLE disconnected. Close the serial monitor, keep the computer awake and choose a time without a scheduled wake. Leave the button and apps alone.

```sh
nix run .#fw-test -- sleep-drift --port /dev/cu.usbmodem1101 --seconds 10800 --check-heap
```

On a Mac, connect AC power, leave the lid open and prefix the command above with `caffeinate -is` (so it starts with `caffeinate -is nix run`). This requests idle sleep prevention and, on AC, system sleep prevention for the command's lifetime. The display can sleep. Prefer a direct USB port. A hub can stop enumerating the bulb during repeated disconnects even while the Mac stays awake.

For the one-hour run, confirm `ble_wake_s=1` first and substitute `--seconds 3600`. Restore the interval afterward as in Step 7. The runner prints the boot count, sleep count and cumulative seconds asleep before and after the run. The `During run` line reports only the additional sleeps and seconds asleep over the measured interval, along with the clock readings.

Optional `--check-heap` compares consecutive matching `heap_used` readings while BLE advertises with no connection. Each endpoint allows four seconds for advertising and stable readings, with 100 ms between polls. The runner prints drift before checking the post-sleep heap. Growth, unavailable advertising, unstable readings or missing heap stats fail the check. Each `hw perf` read resets frame timing counters. Omit the flag for drift alone.

The runner checks `hw sleep` and `diag state`, sends `hw sleep light` once with the requested duration and closes the port. It leaves settings and clock alone. After the requested interval plus two seconds it allows up to a minute for the same port to return. The default is 10,800 seconds. Use 10 to 43,200 seconds, with short runs only to check the procedure.

If the port never opens, the runner reports the last open error. If it opens but the sample fails, the runner reports the readback error and stops without retrying. Neither case yields drift. Keep the bulb powered, save the output and leave the buttons and BLE alone. Check `nix run .#fw-test -- ports` for a changed path. Only bypass a hub if the board can stay powered throughout. When the same bulb returns, record `hw info`, `hw sleep`, `diag state` and, if relevant, `hw perf` before resetting or starting another run. Compare the boot and sleep counters with the printed baseline. Late readings are diagnostic only. Start a fresh timed run for drift.

Positive ppm means the bulb gained time against the host's monotonic clock. The estimate includes awake windows and reconnect time. At each endpoint the runner polls the cached clock with a 1 ms pause between replies and new requests, allowing up to a second to observe a change. The tick can fall anywhere from the start of the last unchanged request through receipt of the changed reply. The ppm range includes both windows, including any host or USB delays, plus millisecond rounding. If it spans zero, the direction is uncertain. Seconds per day extrapolates this run and depends on host clock accuracy and the sleep pattern.

One midnight crossing is OK. The runner rejects missing light sleep, changes in boot or BLE command counts, and clock advances inconsistent with uptime. Small clock corrections can escape the whole-second uptime check. Discard the run if the host slept or anything reset or synced the bulb.

## Step 8: Crash Records

The emulator checks [crash records](firmware.md#7-crash-records), but it does not have the LED power, USB or the stack overflow detection of the real chip. The production firmware has no command that crashes it, so use a scratch build that panics on a button press, for example.

1. Light the LEDs, cause a panic and watch them. They should go dark, and the bulb should be back within a second or two with the same settings.
2. Measure `J3` (`+5V`) during the restart. See [note 4](#rev-a-notes-for-rev-b).
3. Check that the serial monitor shows the record after the restart, and that `nix run .#fw-test -- crash <dir>` names the function.
4. Repeat with an endless loop and with a function that calls itself until the stack is full. The record should say `hang` after 10 seconds, and `exception` with `stack` in the message.
5. Trigger three crashes, each within a minute of startup. On the third restart, time the 10-second wait and check that `J3` stays below 0.2 V. In [temporary recovery](firmware.md#7-crash-records), expect defaults, `clock_ms=null` in `diag state` and `storage_ok=false` in `diag selfcheck`. Send `reboot` to retry the saved settings and check the same crash is still present. Repeat the sequence and press and release `SW1` during the wait to check that it starts early without toggling the light.
6. Press `SW2`, then remove all power. `hw crash` should still have the record. Then send `hw crash clear`.

## Step 9: Updates over Bluetooth

Use a bench bulb with its USB port in reach. A failed test may need a USB repair.
Keep the bulb accessible until you have checked interrupted updates and recovery.
For this test, add `--key "$HOME/bulb-test.key"` to the `claim`, `status` and `update`
commands below. Use a throwaway key and keep it outside the served web directory.

The commands use `bulb` for `nix run .#cli --`, and `result` for the bundle from
[Step 2](#step-2-flash-firmware-and-check-serial-console-no-battery-no-led-board).

1. **Move from the old flash layout.** On a board that still has firmware from before updates, set a
   name and a color, wait 5 seconds, then install the new firmware as in Step 2, and once more with
   the web installer. Check that the name and color are still there and that the bulb starts by
   itself after losing power.
2. **Without an owner.** Start with an unclaimed test bulb. The CLI unlocks the key before connecting.
   If the test key doesn't exist, run `bulb owner claim --key "$HOME/bulb-test.key"` over USB
   followed by `bulb owner release`.
   `bulb --transport ble update result --key "$HOME/bulb-test.key"` must fail with "nobody owns this bulb".
3. **Claim.** `bulb owner claim`, then `bulb owner status`. Remove power, and check the status again.
4. **Update.** With a pattern running, run `bulb --transport ble update result`. Note how long it
   takes, and watch the LEDs for more than an occasional short stop. `update` on the console shows
   the running slot. Do it twice, so that both slots have been used. Settings and owner must survive.
5. **On battery.** Repeat it on battery at about 50%, and with a weak signal from another room.
6. **Broken firmware.** Build firmware with `panic!()` as the first line of `main`, then one with
   `loop {}` there instead, and one with `loop {}` right after `start_watchdog`. Send each with
   `bulb update`. The previous firmware must come back by itself within about 20 seconds, and
   `update` must show `last=RolledBack`. QEMU can't show the first `loop {}`, because only the chip
   has the watchdog that the bootloader starts.
7. **Not confirmed.** Stop `bulb update` with Ctrl-C when it says that the bulb restarts. After 5
   minutes the bulb must restart into the previous firmware.
8. **Power cuts.** Remove power at a few moments during the transfer, right after it, and in the first
   10 seconds of the new firmware. The bulb must always start.
9. **USB after Bluetooth.** After an update that left the bulb in slot 1, install over USB with the
   web installer. `update` on the console must show `slot=0`.
10. **Pass it on.** `bulb owner release`. The next update must be refused.

### Repeat Step 9.4 on iPhone and in a browser

Use a [signed iPhone build](builds.md#run-on-your-iphone-with-xcode) and Chrome with Web Bluetooth.
Serve only the extracted [web build](builds.md#web-firmware-updates) on localhost.
Test one client at a time with other bulbs off. Select `app.bin` from the unpacked
`bulb-fw-esp32c3` bundle or `flash/app.bin` in `bulb-web` from the [downloads](builds.md#download-builds).
Use the encrypted private key from the claim above (`~/.christmas-bulb-owner.key` only if
you omitted `--key`). Keep it outside the served directory. Transfer it directly to
**On My iPhone** in Files. Never upload the key or passphrase.

1. If starting before Step 9.1 on firmware without the Update characteristic, check that
   controls work and both updaters below direct you to USB. After Step 9.1 select the bulb
   again (its address changes once).
2. For [service discovery](protocol.md#discovering-new-features), start with an update-capable
   build claimed as in Step 9.3 and a newer one that adds a known service or characteristic.
   See the [pinned Diagnostics upgrade](#pinned-diagnostics-upgrade) for a tested pair of builds.
   Record the starting slot with USB `update`. Connect each client, change brightness and
   disconnect. On the same phone or computer, use a BLE inspector to check that UUID is
   absent, then disconnect. Keep the Bluetooth cache intact. With only one release, test a
   reinstall and mark discovery untested.
3. On iPhone tap **Update firmware**, choose both files, enter the passphrase and tap
   **Check firmware**. Verify **Current** and **New**, then tap **Install** with the target version.
   On the web open **Bulbs → Update bulb firmware → Choose Bluetooth bulb**. Select the image,
   check **Installed** and **Target**, then supply the key and passphrase and **Sign and install**.
4. Keep the sender awake and in front through restart and confirmation. Check the opposite
   slot and `last=Kept` with USB `update`. Reconnect to the same device
   (**Done → Reconnect Bluetooth** on iPhone) and verify brightness control. Disconnect and
   find the new UUID with the same inspector without forgetting the bulb or toggling Bluetooth.
   Check its expected behavior.
5. In separate runs, background the iPhone app or click **Cancel** in the browser mid-transfer.
   Check the old build still runs and restart from byte zero once idle. Interrupt again during
   reconnect (background the app or close the tab). Confirmation may already have arrived.
   As soon as USB returns, record `hw info` and `update`. If the new slot reports
   `phase=Trial`, keep the sender disconnected for the full five minutes. Read both again
   after the restart and expect the original slot with `last=RolledBack`. If the new
   slot already reports `last=Kept`, repeat the interruption earlier. Compare the slot
   and outcome even when both builds report the same version. Check the owner and
   saved settings before retrying. For another discovery run, start with a scratch bulb
   on the earlier build whose newer table the next client has never seen.

Record the client build, OS and browser versions, firmware build IDs, slots, elapsed time and
any interruption. Note whether the controls worked and which service UUIDs were visible before
and after. Redact personal data, device identifiers and local paths. Record any cache workaround
separately from the first result.

### Pinned Diagnostics upgrade

To check a real iPhone or Android cache independently of the phone updater, let the
computer send the update. Use a Rev A test bulb that the phone has never seen, or one
it knows only on the earlier table. Start with a blank board or one already running
the earlier build. A reinstall of the newer build cannot demonstrate discovery.

From `software/` in a clone containing both commits, with [Nix enabled](builds.md#quick-start),
build both releases without switching branches or touching hardware. On Linux, replace each `shasum -a 256 -c` below with `sha256sum --check` if needed.

```sh
repo="git+file://$(git rev-parse --show-toplevel)"
before=c5fed8b394735ab41147549cd84652ef424570ca
after=5897a08221a7c50d12ed0a73164e436e7d8794a2
nix build --no-update-lock-file -o result-before "$repo?rev=$before&dir=software#firmware" &&
nix build --no-update-lock-file -o result-after "$repo?rev=$after&dir=software#firmware" &&
(cd result-before && shasum -a 256 -c SHA256SUMS) &&
(cd result-after && shasum -a 256 -c SHA256SUMS) &&
python3 ../.github/scripts/firmware_version.py result-before result-after
```

Expect `app.bin, merged.bin changed (0.1.0 -> 0.1.1)`. Check USB `hw info` against
these `build_id` prefixes at each stage. Other builds also report 0.1.0.

| Bundle | Version | Build ID starts with | Diagnostics |
| --- | --- | --- | --- |
| `result-before` | 0.1.0 | `f5176d91fb05ecb4` | Absent |
| `result-after` | 0.1.1 | `ce33a905e40bcb13` | Readable |

1. On a blank scratch board, follow Step 2 with `result-before` in place of `result`,
   then claim it once as in Step 9.3. If already claimed on that build, use its
   existing key throughout in place of the test key.
   Check `bulb owner status --key "$HOME/bulb-test.key"` and the slot with USB `update`.
2. Connect a BLE inspector on the phone. Both builds use the same [post-migration
   address](protocol.md#discovering-new-features). Record the device identifier locally.
   Check Service Changed (`1801` / `2A05`, Indicate) if the OS exposes it. Under the
   [bulb service](protocol.md#2-ble-gatt-service--characteristics), verify Update
   (`c1050006-b01b-4c48-9a54-786d61730001`, Read/Write) is present and Diagnostics
   (`c1050007-b01b-4c48-9a54-786d61730001`) is absent. Disconnect.
3. Run `bulb --transport ble update result-after --key "$HOME/bulb-test.key"` and wait
   for confirmation. For the phone or browser sender test above, use `result-after/app.bin`
   instead. Verify the new build ID, opposite slot, `last=Kept` and same owner key.
4. Reconnect to the same bulb in the same phone inspector without refreshing the cache,
   forgetting the device or toggling Bluetooth. Read Diagnostics. Expect `01 00 00` on
   a healthy board with no crash record, or decode the [record](protocol.md#crash-and-recovery).
   Record a missing UUID or failed read before any workaround. An indication during the
   disconnected restart isn't required.

For a separate check using the controller, close the inspector and open **Bulb
settings** after reconnecting. On iPhone, choose **Bulb diagnostics**. On the
web, look in the settings panel itself. A successful read shows **No crash report
stored.**, a crash record or a recovery warning. If the read fails or the
characteristic is absent, there is no clean result. Check the build ID and record
the result before retrying.

## Rev A Notes for Rev B

These items came up while checking the Rev A KiCad netlist. The firmware works around them for now.

1. **`SW1` is on `IO9` (not an RTC pin)**: Only `GPIO0..=GPIO5` can wake the ESP32-C3 from Deep Sleep. The firmware uses [Light Sleep](firmware.md#6-sleep-policy-and-sw1-io9) instead, which draws more and has to stop the radio and the USB console first. For Rev B, move `SW1` to an RTC pin (`GPIO3` or `GPIO5`) with a 100 kΩ external pull-up.
2. **`BQ25302 STAT` and `VBUS` are not connected to GPIOs**: `STAT` drives `D3` only. The firmware [infers charging](firmware.md#battery-level) from USB host presence and how the battery voltage responds to the load. For Rev B, wire `STAT` (with a pull-up to `+3V3`) and a divided `VBUS` signal to spare pins (`IO0`/`IO1`).
3. **`U4` (`ME6210A33M3G`) load headroom during BLE TX**: Check `TP3` droop in Step 6. If it drops near `3.0 V` at low battery (`3.3–3.5 V`), add a 47 µF bulk capacitor on `+3V3` (Rev A rework) or pick a higher-current LDO (such as `TLV75533P`, `XC6220`, or `TPS7A02` with bulk capacitance) for Rev B.
4. **`IO6` (`BOOST_EN`) has a pull-up after every reset**: It is also the JTAG pin `MTCK`, which the ESP32-C3 pulls up with about 45 kΩ until the firmware sets the pin. Against `R14` (100 kΩ to GND) that is about 2.3 V, and `U5` (`TPS61023`) turns on at 1.2 V or less. So the 5 V rail is probably on for the first moments of every start. The LEDs should stay dark, because they power up dark. For Rev B, use 3.3 kΩ for `R14`, which gives about 0.23 V, or a pin without a pull-up at reset. The converter is only sure to be off at 0.35 V or less, so 10 kΩ (0.6 V) is not enough.
