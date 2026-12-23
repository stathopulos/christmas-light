# Rechargeable RGB Christmas Bulb — Hardware & BLE GATT Protocol Specification

This document defines the hardware contract derived from `pcb/controller` (Rev A) and `pcb/leds` alongside the binary BLE GATT protocol implemented in `crates/bulb-core`.

## 1. Hardware Mapping (Rev A)

### Controller PCB (`ESP32-C3-MINI-1-N4`)

| Pin | Net | Function |
| --- | --- | --- |
| `IO4` (ADC1_CH4) | `/VBATT_ADC` | Battery voltage via `R16` (1 MΩ) / `R15` (1 MΩ) 2:1 divider (`V_batt = 2 * V_adc`) |
| `IO6` | `/BOOST_EN` | `TPS61023` 5 V boost enable (`R14` 100 kΩ pull-down; drive LOW in sleep) |
| `IO7` | `/LED_OUT_3V3` | `SKC6812RGBW-WS` data via `SN74LV1T34` 3.3 V → 5 V level shifter (`J4 /Dout`) |
| `IO9` | `SW1` | Tactile BOOT / user wake button |
| `EN` | `SW2` | Hardware reset |
| `IO18 / IO19` | `D- / D+` | Native USB-C Serial/JTAG |

- **Charger (`U1`)**: Standalone `BQ25302` 2 A 1S Li-ion charger with status LED `D3`. Its open `VSET` pin selects a 4.10 V charge limit.
- **Protection (`U6`)**: `XB7608AJ` (hard cutoff ~2.4 V; firmware enforces configurable soft cutoff, default 3.20 V).
- **LDO (`U4`)**: `ME6210A33M3G` (1.6 µA quiescent) powering the ESP32-C3 at 3.3 V.

### LED PCB (`9× SKC6812RGBW-WS`, GRBW Wire Order)

Data enters `J2` (`/data_in`) at `LED9` and snakes through a 3×3 serpentine grid to `LED1`:

| Wire Index | Designator | Grid `(x, y)` | Position |
| :---: | :---: | :---: | --- |
| `0` | `LED9` | `(2, 2)` | Bottom-Right |
| `1` | `LED8` | `(2, 1)` | Mid-Right |
| `2` | `LED7` | `(2, 0)` | Top-Right |
| `3` | `LED6` | `(1, 0)` | Top-Mid |
| `4` | `LED5` | `(1, 1)` | **Center** |
| `5` | `LED4` | `(1, 2)` | Bottom-Mid |
| `6` | `LED3` | `(0, 2)` | Bottom-Left |
| `7` | `LED2` | `(0, 1)` | Mid-Left |
| `8` | `LED1` | `(0, 0)` | Top-Left |

Power safety: default 5 V LED rail cap is `450 mA` (`< 0.5 A` matching 26–28 AWG LED board wire).

## 2. BLE GATT Service & Characteristics

- **Protocol Version**: `0x01` (leading byte of every Command, State, and Telemetry payload)
- **Byte Order**: Little-Endian for multi-byte integers (`u16`, `u32`, `u64`)

| Role | UUID | Properties | Payload |
| --- | --- | --- | --- |
| Service | `c1050001-b01b-4c48-9a54-786d61730001` | Primary | — |
| Command | `c1050002-b01b-4c48-9a54-786d61730001` | Write, WriteWithoutResponse | `[ver:u8][op:u8][body...]` (≤ 60 B) |
| State | `c1050003-b01b-4c48-9a54-786d61730001` | Read, Notify | Full `BulbState` snapshot (≤ 100 B) |
| Telemetry | `c1050004-b01b-4c48-9a54-786d61730001` | Read, Notify | 23-byte `DeviceTelemetry` |
| Frame (debug) | `c1050005-b01b-4c48-9a54-786d61730001` | Read, Notify | 36-byte `[r,g,b,w] × 9` |

### Command Opcodes

| Opcode | Name | Body |
| :---: | --- | --- |
| `0x01` | `SetPower` | `on: u8` |
| `0x02` | `SetBrightness` | `brightness: u8` |
| `0x03` | `SetSolidColor` | `r, g, b, w: u8` |
| `0x04` | `SetBuiltinPattern` | `pattern: u8, speed: u8, intensity: u8, primary: rgbw, secondary: rgbw` |
| `0x05` | `SetCustomPattern` | `kind=0 (Sequence): trans, speed, len, [rgbw, dur_ds:u16]*len` \| `kind=1 (Paint3x3): motion, speed, [rgbw]*9` |
| `0x06` | `SetSleepConfig` | `timer_mins:u16, fade_secs:u16, flags:u8, on_min:u16, off_min:u16, low_mv:u16, ble_wake_s:u16` |
| `0x07` | `SleepNow` | `fade_out_secs: u16` |
| `0x08` | `Wake` | _(empty)_ |
| `0x09` | `SyncClock` | `local_minute_of_day: u16, unix_secs: u64` |
| `0x0A` | `SetName` | `len: u8, utf8[..len]` (≤ 24 B) |
| `0x0B` | `SavePreset` | `slot: u8` (`0..7`) |
| `0x0C` | `RecallPreset` | `slot: u8` (`0..7`) |
| `0x0D` | `Identify` | _(empty)_ |
| `0x0E` | `SetPowerLimit` | `limit_ma: u16` (`50..720`) |
| `0x0F` | `SetBatteryCapacity` | `capacity_mah: u16` (`500..30000`) |
| `0x10` | `RequestState` | _(empty)_ |

## 3. Shared Text Command Interface

Implemented in `bulb_core::text_cmd` and exposed identically in the CLI (`bulb`), Web BLE (`window.bulbTextCmd` + terminal drawer), and iOS FFI (`bulb_sim_exec_text_cmd`):

```text
status | frame | on | off | toggle | wake | identify
brightness <0-100%|0-255>
color <#rrggbb|#rrggbbww|r g b [w]|warm|cool|2700k|red|green|gold|ice|...>
patterns | pattern <name> [speed=N] [intensity=N] [primary=C] [secondary=C]
custom sequence <snap|fade|ripple|sparkle> <ms> <c1> <c2> ...
custom paint <static|breathe|shimmer|rotate> [speed=N] <all:C|x,y:C|idx:C ...>
sleep timer <mins> [fade=secs] | sleep off | sleep now [fade=secs]
sleep schedule <HH:MM> <HH:MM> | sleep schedule off | sleep lowbatt <mV>
preset <save|load> <1-8> | presets
name <label> | powerlimit <mA> | batterycap <mAh> | clock <HH:MM>
ble <command>
sim <tick <ms|Ns|Nm> | battery <mV> | charge <on|off> | button>
```
