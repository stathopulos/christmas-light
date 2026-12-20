# Rev A Board Bringup & DVT Verification Guide

This checklist is derived directly from `pcb/controller/controller.kicad_pcb` (Rev A), `pcb/controller/production/controller.csv`, and `pcb/leds/leds.kicad_pcb`. Follow stages in order on the first assembled board to catch assembly faults safely before connecting batteries or the LED board.

## Quick Reference: Rev A Test Points & Pads

| Ref | Net | Expected Nominal | Notes |
| --- | --- | --- | --- |
| `TP1` | `/D+` (`IO19`) | USB FS D+ | Native USB Serial/JTAG (ESD protected by `D2`) |
| `TP2` | `/D-` (`IO18`) | USB FS D- | Native USB Serial/JTAG (`RXD0`/`TXD0` are unconnected) |
| `TP3` | `+3V3` | `3.30 V ± 2%` | Output of `U4` (`ME6210A33M3G`) |
| `TP4` | `BQ25302 REGN` / `D3-A` | `~4.6 V` (USB plugged) | Internal LDO of `U1` (`BQ25302`), feeds `D3` green LED & `TS` divider |
| `TP5` | `/CH_EN` | `0 V` (pulled down by `R7` 100 kΩ) | Pull HIGH (`3.3 V`) to disable battery charging during bench tests |
| `J1` / `J2` | `+BATT` / `-BATT` | `3.0 V – 4.2 V` | Single-cell Li-ion pack (protected by `U6` `XB7608AJ`) |
| `J3` / `J4` / `J5` | `+5V` / `/Dout` / `GND` | `4.95 V` when `BOOST_EN=1` | To LED board `J1` (`+5V`), `J2` (`/data_in`), `J3` (`GND`) |

## Stage 0: Unpowered Inspection & Continuity (Before First Power)

1. Visually inspect polarity/orientation of `U1` (`BQ25302` QFN-16), `U3` (`ESP32-C3-MINI-1-N4`), `U4` (`ME6210`), `U5` (`TPS61023`), `U6` (`XB7608AJ`), `D1` (`SS34`), `Q1` (`AO3401A`), `USB1`, and all 9 `SKC6812RGBW-WS` LEDs (`LED1..LED9`).
2. With a multimeter in continuity/ohms mode (no battery, no USB, LED board disconnected), confirm **no dead shorts** (`> 1 kΩ` after caps charge) between `GND` (`J5`) and:
   - `VBUS`
   - `+BATT` (`J1`)
   - `+4V` (anode of `D1` / `C9`)
   - `+3V3` (`TP3`)
   - `+5V` (`J3`)
3. Measure `R15` / `R16` divider impedance: `/VBATT_ADC` to `GND` should read `~1.0 MΩ`; `J1` (`+BATT`) to `/VBATT_ADC` should read `~1.0 MΩ`.

## Stage 1: Current-Limited Power-Up & Power Rails (LED Board & Battery Disconnected)

1. Power via a current-limited USB supply (`<= 250 mA` limit) or USB-C cable through a USB power meter.
2. Verify quiescent pre-flash current `< 80 mA` and zero hot components.
3. Measure DC voltages referenced to `J5` (`GND`):
   - `TP3` (`+3V3`): **`3.23 V – 3.37 V`**
   - `TP4` (`BQ25302 REGN`): **`~4.5 V – 4.8 V`**
   - `J3` (`+5V` with `BOOST_EN` pulled LOW by `R14`): **`< 0.2 V`** (TPS61023 true shutdown)
4. Plug USB-C into your host computer and confirm the ESP32-C3 native USB Serial/JTAG device enumerates:
   ```bash
   cd firmware && cargo run --bin bulb-dvt -- ports
   ```
   *(If a brand-new chip resets continuously before first flash, hold `SW1` (`IO9`), tap `SW2` (`EN`), then release `SW1` to enter ROM download mode.)*

## Stage 2: First Flash & USB Console Smoke Check (LEDs & Battery Still Disconnected)

1. Build and flash the release firmware over USB-C:
   ```bash
   cd firmware/bulb-fw-esp32c3 && cargo run --release
   ```
2. Open a serial terminal to `/dev/cu.usbmodem*` (or run `espflash monitor`) and verify the controller boots cleanly:
   ```text
   hw info
   hw flash verify
   ```
3. Confirm `hw info` reports `fw=0.1.0 hw_rev=1 chip=ESP32-C3-MINI-1-N4` and `hw flash verify` succeeds (`OK flash_verify seq=...`).
   *(Note: wait until after Stage 5 — once both the LED board and bench PSU/battery are connected — to run the full `bulb-dvt bringup --interactive` / `bulb-dvt usb --interactive` suite, since `USB-02` checks `2.4–4.35 V` on `IO4` and `USB-04` verifies the 9 LEDs.)*

## Stage 3: TPS61023 5 V Boost Rail Verification (LED Board Still Disconnected)

1. In the USB console (or via `bulb-dvt usb --interactive`), run:
   ```text
   hw boost on
   ```
2. Measure `J3` (`+5V`) vs `J5` (`GND`):
   - Expected: **`4.95 V ± 2%`** (`4.85 V – 5.05 V`, set by `R8 = 732 kΩ` and `R9 = 100 kΩ` on `TPS61023`).
3. Run `hw boost off` and confirm `J3` decays cleanly to `0 V`.
4. Return control to firmware with `hw boost auto`.

## Stage 4: LED Board Bringup & Serpentine Verification

1. Disconnect power and wire Controller `J3`/`J4`/`J5` to LED PCB `J1` (`+5V`) / `J2` (`/data_in`) / `J3` (`GND`) with 26–28 AWG wire.
2. Reconnect USB-C and run the individual die + serpentine order checks via USB console:
   ```text
   hw led red      # Confirm all 9 LEDs emit clean RED (verifies GRBW byte order!)
   hw led green    # Confirm all 9 LEDs emit clean GREEN
   hw led blue     # Confirm all 9 LEDs emit clean BLUE
   hw led white    # Confirm all 9 LEDs emit clean WARM WHITE (~3000K die)
   hw led walk     # Confirm single lit LED walks: LED9(2,2) -> LED8 -> LED7 -> LED6 -> LED5(center) -> LED4 -> LED3 -> LED2 -> LED1(0,0)
   hw led resume
   ```
3. Power-cap safety verification:
   ```text
   brightness 100%
   color 255 255 255 255
   dvt state
   ```
   Confirm `led_5v_ma <= 450` and measure actual 5 V rail current `<= 500 mA` (safe for 26–28 AWG wire).
4. Optional oscilloscope check on `J4` (`/Dout`): confirm clean 5 V logic swing from `U2` (`SN74LV1T34`), `T0H ≈ 312 ns`, `T1H ≈ 625 ns`, and `>= 300 µs` LOW reset gap with zero jitter during active BLE connections.

## Stage 5: Battery, Charger, Protection & ADC Calibration

1. First test with a **current-limited bench PSU (3.80 V, 1.5 A limit)** on `J1` (`+BATT`) / `J2` (`-BATT`) instead of a raw Li-ion cell:
   - Note: `U6` (`XB7608AJ`) may start latched off until USB `VBUS` is briefly plugged in or `J2` (`-BATT`) is briefly pulsed to `GND` (standard 1S protection IC activation!).
2. Run `hw adc` over USB and compare `batt_mv` against your DMM measurement across `J1`–`J5`:
   - If off by > 15 mV (due to 1% resistor tolerance on `R15`/`R16` or ADC gain), compute `permille = round(1000 * dmm_mv / reported_mv)` and store it persistently in flash:
     ```text
     hw adc cal <permille>
     hw flash save
     ```
3. Verify **low-battery soft cutoff**:
   - Unplug USB (or disconnect host), dial bench PSU down to `3.15 V`, wait ~8 seconds (5-sample debounce), and confirm the LEDs cut off cleanly (`BOOST_EN = LOW`) and the ESP32-C3 enters Deep Sleep **well above** `XB7608AJ`'s ~2.4 V hard cutoff.
4. Verify **BQ25302 charging & Q1/D1 power-path**:
   - Attach a partially discharged Li-ion cell (`~3.7 V`) to `J1`/`J2`, plug in USB-C (`5 V`), confirm `D3` green charge LED illuminates, battery current flows in (up to ~2 A per `R4 = 20 kΩ`), and `+4V` switches cleanly to `VBUS` via `D1` without browning out `+3V3`.
5. Now that both the LED board and battery/bench PSU are connected, run the full guided USB bringup & DVT suite:
   ```bash
   cd firmware && cargo run --bin bulb-dvt -- bringup --interactive --ble
   ```

## Stage 6: BLE RF Conformance & 3.3 V LDO Droop Audit

1. **Important Rev A LDO check**: probe `TP3` (`+3V3`) with an oscilloscope (AC coupled, 50 mV/div) while running BLE advertising + active GATT transfers. `U4` (`ME6210A33M3G`) is ultra-low-Iq (1.6 µA) and rated up to ~300–500 mA depending on bin, whereas ESP32-C3 BLE TX bursts can peak around ~250–330 mA. Confirm `+3V3` stays `> 3.05 V` during TX bursts with no brownout resets (`hw info` `reset=brownout`).
2. Run the automated BLE GATT DVT suite from your Mac/Linux host:
   ```bash
   cd firmware && cargo run --bin bulb-dvt -- ble \
     --json-report dvt-reports/ble-revA.json \
     --md-report dvt-reports/ble-revA.md
   ```
3. Verify end-to-end control from `bulb-cli`, `bulb-web`, and iOS (`bulb --transport ble devices`, `bulb --transport ble pattern fire`).

## Stage 7: Sleep Current & Wake Verification

1. Disconnect USB-C and measure battery current in series with `J1` (`+BATT`):
   - **Active solid warm white (default)**: ~150–450 mA (depends on brightness)
   - **Active BLE idle (LEDs off, `BOOST_EN = LOW`)**: ~25–45 mA
   - **Normal sleep (`wake_on_button = true`, Light Sleep)**: ~150–300 µA (instant wake on `SW1` press!)
   - **Deep sleep (`wake_on_button = false` or low-batt cutoff)**: target `< 80 µA` (`ESP32-C3` deep sleep ~45 µA + `ME6210` 1.6 µA + `R15+R16` 2 µA + `TPS61023` shutdown < 1 µA)
2. Verify `SW1` gestures: short press toggles power / wakes from light sleep; 1.5 s hold cycles presets; 3 s hold flashes Identify; 8 s hold performs factory reset.

## Rev A Hardware Findings & Rev B Improvement Backlog

The following Rev A schematic findings were discovered during KiCad netlist audit and handled cleanly in firmware, and are worth tracking for a future Rev B spin:

1. **`SW1` wired to `IO9` (non-RTC pad on ESP32-C3)**: On ESP32-C3, only `GPIO0..=GPIO5` support deep-sleep GPIO wakeup. Rev A firmware therefore uses **Light Sleep** whenever `wake_on_button = true` (instant wake, ~200 µA) and reserves **Deep Sleep** (~50 µA) for low-battery cutoff or `wake_on_button = false`. **Rev B recommendation**: move `SW1` (or add a dedicated wake button) to an RTC GPIO (`GPIO3` or `GPIO5`) with a 100 kΩ external pull-up so button wake works from Deep Sleep.
2. **`BQ25302 STAT` & `VBUS` not routed to ESP32-C3 GPIOs**: On Rev A, `U1` `STAT` drives `D3` only, so firmware estimates `charging` via USB Serial/JTAG host attachment and sustained positive battery voltage slope. **Rev B recommendation**: route `STAT` (open-drain, pull-up to `+3V3`) and a divided `VBUS` sense pin to spare `IO0`/`IO1` for exact charge-state telemetry.
3. **`U4` (`ME6210A33M3G`) transient headroom during BLE TX peaks**: Verify `TP3` droop in Stage 6. If TX droop approaches 3.0 V under low battery (`3.3–3.5 V`), add a 47 µF low-ESR ceramic/tantalum bulk cap on `+3V3` (Rev A rework) or consider a higher-current ultra-low-Iq LDO (e.g., `TLV75533P` / `XC6220` / `TPS7A02`+bulk) on Rev B.
