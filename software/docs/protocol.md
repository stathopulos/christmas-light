# Rechargeable RGB Christmas Bulb — Hardware & BLE GATT Protocol Specification

This document defines the hardware contract derived from `pcb/controller` (Rev A) and `pcb/leds` alongside the binary BLE GATT protocol implemented in `crates/bulb-core`. A test [compares the firmware with both boards](firmware.md#check-the-firmware-against-the-boards).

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

Power safety: all nine LEDs at full color and white draw `367 mA` from the 5 V rail (8 mA for each color channel, 16.5 mA for white), which 26–28 AWG LED board wire can carry (`< 0.5 A`). The default cap of `370 mA` dims nothing.

## 2. BLE GATT Service & Characteristics

The bulb serves one client at a time. After ten minutes without a client read or write, it disconnects so someone else can connect and the bulb can sleep. Receiving notifications does not extend the session. Reconnect on a user action, resubscribe and read the current state before enabling controls. Discard pending writes from the previous session.

- **Protocol Version**: `0x01` (leading byte of every Command, State, and Telemetry payload)
- **Byte Order**: Little-Endian for multi-byte integers (`u16`, `u32`, `u64`)

| Role | UUID | Properties | Payload |
| --- | --- | --- | --- |
| Service | `c1050001-b01b-4c48-9a54-786d61730001` | Primary | — |
| Command | `c1050002-b01b-4c48-9a54-786d61730001` | Write, WriteWithoutResponse | `[ver:u8][op:u8][body...]` (≤ 60 B) |
| State | `c1050003-b01b-4c48-9a54-786d61730001` | Read, Notify | Full `BulbState` snapshot (≤ 100 B) |
| Telemetry | `c1050004-b01b-4c48-9a54-786d61730001` | Read, Notify | 27-byte [`DeviceTelemetry`](#telemetry) |
| Frame (debug) | `c1050005-b01b-4c48-9a54-786d61730001` | Read, Notify | 36-byte `[r,g,b,w] × 9` |
| Update | `c1050006-b01b-4c48-9a54-786d61730001` | Read, Write | [Firmware updates](#firmware-updates) |
| Diagnostics | `c1050007-b01b-4c48-9a54-786d61730001` | Read | [Crash and recovery](#crash-and-recovery) (3 to 133 B) |

Clients should raise the ATT MTU, as phones, computers and browsers usually do.
At the default MTU of 23, a notification carries at most 20 bytes. If State or
Telemetry is clipped, read the complete value (including Read Blob continuations).
Use the new snapshot on its own. Its contents can change after the notification.
These reads restart the bulb's idle timer, so clients that recover notifications
automatically should release the connection after ten minutes without user input.

A command must fit in one write. Its minimum ATT MTU is the encoded length plus
three bytes. At MTU 23, commands longer than 20 bytes cannot be sent because the
bulb doesn't support queued writes. Never split a command across ordinary writes.

### State

Read fields consecutively with no padding. The mode and name have variable sizes.
An RGBW color is four bytes in red, green, blue, white order. Conversion to GRBW
happens at the LED driver.

| Position | Field | Encoding |
| --- | --- | --- |
| 0 | Version | `u8` |
| 1 | Power | `0` off, `1` on |
| 2 | Brightness | `u8`, 0–255 |
| 3 | Light mode | One kind byte and its [mode body](#new-patterns-and-light-modes) |
| After mode | Sleep settings | 13 bytes, the body of [SetSleepConfig](#command-opcodes) |
| After sleep | Active preset | One byte, 0–7 or `0xFF` for none |
| Next | LED current limit | `u16` in mA |
| Next | Battery capacity | `u16` in mAh |
| Last | Name | Byte count `u8`, then that many UTF-8 bytes, up to 24 |

In sleep settings, bit 0 of flags enables the schedule and bit 1 enables button wake.
Send zero in unused bits. Both clock fields are minutes since midnight, 0–1439.
A zero timer cancels the countdown. A zero BLE interval disables periodic discovery.
Read back the full configuration before editing a single setting. Older bulbs can
report a higher current limit than modern boards accept.

### Telemetry

| Offset | Field | Meaning |
| :---: | --- | --- |
| `0` | `ver: u8` | Protocol version |
| `1` | `battery_mv: u16` | Battery voltage |
| `3` | `battery_pct: u8` | Charge left before the low-battery cutoff |
| `4` | `flags: u8` | Bit 0: on USB power, bit 1: sleeping, bit 2: clock synced, bit 3: standby runtime |
| `5` | `estimated_ma: u16` | Draw of the frame shown right now |
| `7` | `estimated_runtime_mins: u16` | Minutes on battery in the current light mode or, with bit 3, in disconnected standby |
| `9` | `uptime_secs: u32` | Time since boot |
| `13` | `sleep_remaining_secs: u32` | Time until the sleep timer or fade ends |
| `17` | `local_minute_of_day: u16` | Bulb clock |
| `19` | `fw_major, fw_minor, fw_patch, hw_rev: u8` | Versions |
| `23` | `charge_ma: u16` | Estimated current into the battery on USB power, `0` after a confirmed stop, or `0xFFFF` on battery or while uncertain |
| `25` | `full_in_mins: u16` | Time until the battery is full, `0` once it is, or `0xFFFF` if on battery or not known yet |

With bit 3 set, assume the app and USB disconnect now and the bulb stays dark.
The estimate includes the initial active period and periodic wake windows.
Display “45+ days” from 64,800 minutes through the 16-bit limit (`0xFFFF`).
This avoids rounding down from “~46 days” at saturation. Without bit 3,
treat `0xFFFF` or a sleeping bulb as unknown. Earlier firmware can report
continuous active draw when switched off. It never sets bit 3.
The JSON field `standby_runtime` defaults to false when absent.

Older firmware stops after `hw_rev`, at 23 bytes. Clients must accept both lengths and
ignore bytes after the fields they know.

### Discovering new features

The standard Generic Attribute service (`0x1801`) exposes Service Changed (`0x2A05`, Indicate).
The table remains fixed during a connection. An update restarts the bulb and all clients are
unbonded, so a subscription ends with the connection. Clients should rediscover on reconnect,
as described in [Bluetooth Core, GATT §§2.5.2 and 7.1](https://www.bluetooth.com/wp-content/uploads/Files/Specification/HTML/Core-61/out/en/host/generic-attribute-profile--gatt-.html).
Do not depend on an indication being sent for a change that occurred while disconnected.

Some clients cached the older table without Service Changed. The first USB install with two
app slots sets one previously unused bit of the static random address, so those clients get
a fresh discovery. The address remains stable after that. Keep existing characteristic handles
stable and append new bulb characteristics after Update.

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
| `0x0E` | `SetPowerLimit` | `limit_ma: u16` (`50..370`) |
| `0x0F` | `SetBatteryCapacity` | `capacity_mah: u16` (`500..30000`) |
| `0x10` | `RequestState` | _(empty)_ |

IDs start at zero in each list, in wire order.

- Built-in patterns are solid, fire, candle, breathe, twinkle, rainbow, aurora, Christmas and snowfall.
- Sequence transitions are snap, fade, ripple and sparkle. The count is 1–8 and each duration is in tenths of a second.
- Paint motions are static, breathe, shimmer and rotate. Send all nine colors in wire index order.

Compare encoded values with the [historical fixtures](../crates/bulb-testkit/fixtures/README.md).
For example, `01 02 80` sets brightness to 128 and `01 0b 00` saves the first preset.
The text command for that slot is `preset save 1`.

### Crash and recovery

Discover Diagnostics by UUID and read it on each connection or refresh. Older bulbs omit it.
A missing characteristic, failed read or unsupported packet leaves diagnostics unavailable.
Keep the normal controls working and retain the last seen ID. State, Telemetry, Command and
Update are unchanged. Diagnostics follows Update so cached handles still work.

| Byte offset | Field |
| --- | --- |
| 0 | Version 1 |
| 1 | Flags. Bit 0 means [temporary recovery](firmware.md#7-crash-records) is active right now. Ignore other bits. |
| 2 | Kind. 0 means no record and ends the packet here. 1 panic, 2 exception, 3 hang. |
| 3 | Consecutive crashes, 1 to 255 |
| 4 | Opaque event ID, 8 bytes in wire order |
| 12 | Uptime of the run that crashed in ms, u64 little-endian |
| 20 | SHA-256 of its ELF, 32 bytes in wire order, all zeros if unavailable |
| 52 | Frame count N, 0 to 20 |
| 53 | N little-endian u32 instruction addresses, innermost first. Zero marks a withheld address. |

Use a full GATT read, including Read Blob continuations at small MTUs. Reject short values,
unknown versions or kinds and invalid counts. Ignore trailing bytes. The recovery flag can
remain set after a USB clear and can be clear even with a three-crash record.

**Since last seen.** Keep a local token per stable peripheral ID, independent of the bulb's
changeable name. A present record with a different token (including the first observation)
is new. Remember the token after showing the report. Use the event ID, or bytes 2 through
the final frame when the ID is all zeros (legacy or damaged trailer). Exclude flags and
unknown extensions. A successful no-record read clears the local token. Reading never
acknowledges a crash for another client. Only the latest record survives. A failed flash
copy can lose the event ID on reset.

**Copy report.** Anyone nearby can read this subset. The bulb omits panic text, paths and
other arbitrary data. Format the three lines exactly as in the
[fixtures](../crates/bulb-testkit/fixtures/e77feae/diagnostics.json), using lowercase hex,
`none` for a missing build ID, and just `CRASH pc` for zero frames. This lets
`bulb-fw-test crash <build-directory> --log <file>` symbolize the addresses with the matching ELF.

For iOS and Web tests, use those fixtures, repeat a read after toggling only bit 0, then
change just the event ID. Only the latter should show a new crash. Also test two bulbs with
the same name, an absent characteristic, a truncated frame, and a packet with extra bytes.
The Rust codec lives in [diagnostics.rs](../crates/bulb-core/src/diagnostics.rs).

```sh
bulb --transport ble --device <id> crash
bulb --transport ble --device <id> --json crash --since <previous-token>
```

The CLI leaves token storage to the caller. JSON has `recovery`, `new`, `token` and `record`.
With no record the last two are null and `new` is false. Without `--since`, any record is new.

### Firmware updates

The Update characteristic takes a new firmware image from the bulb's owner. Its handle stays the same when new characteristics are appended. The messages are in
[`bulb_core::update`](../crates/bulb-core/src/update.rs), and
[`bulb-update`](../crates/bulb-update/src/lib.rs) sends them.
See the [integration notes](update-sender.md) for local key import, transport adapters and trial confirmation.

| Write | Message | Body after `[ver=1:u8][op:u8]` |
| :---: | --- | --- |
| `0x01` | `Challenge` | _(empty)_ |
| `0x02` | `Begin` | `image_len: u32, sha256: [u8; 32], signature: [u8; 64]` |
| `0x03` | `Data` | `offset: u32, bytes` |
| `0x04` | `Install` | _(empty)_ |
| `0x05` | `Confirm` | `signature: [u8; 64]` |
| `0x06` | `Cancel` | _(empty)_ |

1. Write `Challenge` and read the status, which has a new nonce.
2. Sign `"christmas-bulb/update/v1" + nonce + image_len + sha256` with the owner's Ed25519 key and
   write `Begin`. The bulb checks the signature before it erases anything. A nonce works once.
3. Write the image in order, with up to `max_data` bytes in each `Data`, in multiples of four. If a
   write fails, read the status and go on from `received`.
4. Write `Install`. The bulb compares what is in its flash with the signed SHA-256 and restarts
   after half a second.
5. Connect again once the new firmware has run for 10 seconds, write `Challenge` and read the
   status, then sign `"christmas-bulb/confirm/v1" + nonce + image_id` with the owner's Ed25519 key
   and write `Confirm`. Before 10 seconds have passed, the bulb answers `Busy` without consuming
   the nonce. Without a valid confirmation, the bulb goes back to its previous firmware after 5
   minutes or at any restart.

Every write needs a response. The bulb answers a refused one with ATT error `0x13` and puts the
reason in the status. A transfer ends when its client disconnects or stays silent for 30 seconds.
The client needs an MTU of at least 105.

Reading the characteristic returns the status. Later versions may add fields to the end.

| Bytes | Field |
| --- | --- |
| `0` | Version, `1` |
| `1` | Phase: `0` idle, `1` receiving, `2` restarting, `3` new firmware on trial |
| `2` | `1` if the bulb has an owner |
| `3` | Why the last request was refused, or `0`: `1` can't undo updates, `2` no owner, `3` bad signature, `4` low battery, `5` busy, `6` not bulb firmware, `7` out of order, `8` damaged image, `9` flash error, `10` unreadable message |
| `4..8` | `received: u32` |
| `8` | Last update: `0` none, `1` kept, `2` rolled back |
| `9` | `max_data: u8` for this connection |
| `10` | Running app slot, `0` or `1` |
| `11..14` | Firmware version |
| `14..16` | Reserved |
| `16..32` | Nonce, or zeros |
| `32..52` | First 20 bytes of the image's SHA-256 that the phase and last update are about |

## 3. Shared Text Command Interface

The CLI (`bulb`), USB console, web console (`window.bulbTextCmd`) and iPhone console share `bulb_core::text_cmd`. On iPhone over Bluetooth, use control commands only. The simulator also accepts queries, previews and `sim` commands.

```text
status | frame | on | off | toggle | wake | identify
brightness <0-100%|0-255>
color <#rrggbb|#rrggbbww|r g b [w]|hsv <0-359> <0-255> <0-255> [0-255]|kelvin <1800-6500>|<name>>
patterns | pattern <name> [speed=N] [intensity=N] [primary=C] [secondary=C]
custom sequence <snap|fade|ripple|sparkle> <ms> <c1[@ms]> [c2[@ms]..8] [speed=N]
custom paint <static|breathe|shimmer|rotate> [speed=N] <all:C|x,y:C|idx:C ...>
sleep timer <mins> [fade=secs] | sleep off | sleep now [fade=secs]
sleep fade <0-600s> | sleep button <on|off> | sleep blewake <secs|off>
sleep schedule <HH:MM> <HH:MM> | sleep schedule off | sleep lowbatt <mV>
preset <save|load> <1-8> | presets
name <label> | powerlimit <mA> | batterycap <mAh> | clock <HH:MM>
ble <command>
sim <tick <ms|Ns|Nm> | battery <mV> | charge <on|off> | button>
```

A control line describes one edit. Close double quotes and give each fixed argument once.
A `ble` preview takes one control command and cannot contain another preview. Text commands
reject a timer above 1,440 minutes, a fade above 600 seconds, a power limit outside
50–370 mA, a capacity outside 500–30,000 mAh or a color temperature outside
1800–6500 K. Earlier versions could silently cap these values. For current,
capacity and voltage, the unit is optional and may follow a space. For example,
`powerlimit 100`, `powerlimit 100mA` and `powerlimit 100 mA` are equivalent.
Binary receivers still apply their existing limits to older writes.
The sequence encoder rejects counts outside 1–8 instead of sending a different number of stops.

The USB console accepts up to 256 bytes of UTF-8 before CR or LF. A backspace removes
one character. It discards oversized lines and invalid UTF-8 through the line ending.
Send `reboot`, `hw flash` subcommands and `update [hex]` on their own lines without
trailing comments.

### Sleep settings

The web and iPhone consoles show the current fade, button wake and BLE wake settings. Each edit sends the whole sleep configuration, preserving the other fields. Setting it again restarts an active timer.

- `sleep fade 45s` sets the fade duration for future sleep events. Zero skips the fade.
- `sleep now fade=5` during a longer fade finishes it in five seconds, from the brightness it has reached. A fade that ends sooner anyway goes on.
- `sleep button off` prevents a normal button press from waking a sleeping bulb.
- `sleep blewake 90s` sets the interval between Bluetooth discovery windows. The bulb stores 0–65535 seconds and caps the wait between windows at ten minutes. Zero or `off` hides a sleeping bulb from Bluetooth. It still wakes for USB and battery checks.

If you disable both wake methods, plan another way to wake the bulb, such as a daily schedule or USB. See [firmware standby behavior](firmware.md#6-sleep-policy-and-sw1-io9).

### Color and sequence arguments

See the [controller guide](controls.md) for the matching web and iPhone controls.

- `color hsv H S V [W]` uses the bulb’s warm hue curve. Hue runs from 0 to 359 degrees. Saturation, value and white run from 0 to 255.
- `color r g b [w]` and `color #rrggbb[ww]` set literal channel values. Omitting white sets it to zero.
- Any named swatch works for solid colors, pattern endpoints, sequence steps and paint. The palette includes `candlelight`, `white`, `frost`, `red`, `orange`, `gold`, `green`, `mint`, `ice`, `indigo`, `magenta`, `pink`, `blush`, `peach`, `butter`, `seafoam`, `sky` and `lavender`.
- Each sequence step inherits the default duration unless it has an override such as `red@400`. Omit the default when every step has an override. Durations accept 1 to 600000 milliseconds, rounded to the nearest 100 ms with a minimum of 100 ms. Speed 116 gives 1× playback and is the default for new sequences.

```text
pattern breathe primary=peach secondary=sky
custom sequence fade 1200 red@400 blush lavender@2500 speed=160
custom paint static all:seafoam 1,1:butter
```

## 4. Changing a Format

Bulbs, apps and saved data are not updated together, so every version has to understand what earlier ones wrote. An installed app also has to understand a newer bulb.

- **Readers ignore bytes after the fields they know** in commands, state and telemetry, and unknown fields in JSON.
- **New fields go at the end of a packet** and are optional when reading.

Tests check both against [packets, saved settings and messages from earlier versions](../crates/bulb-testkit/fixtures/README.md). Follow the rules there before changing a format.

### New patterns and light modes

A state packet has the light mode in the middle, so an app has to know how long a mode is even if it doesn't know what it means. The bulb saves presets in the same form.

| Kind | Mode | Body |
| :---: | --- | --- |
| `0` | Solid | `rgbw` |
| `1` | Built-in pattern | As in `SetBuiltinPattern` |
| `2` | Custom pattern | As in `SetCustomPattern`, which starts with a kind of its own |
| `3` and up | Not used yet | `len: u8`, then `len` bytes |

- **A new pattern, transition or motion** takes the next free ID and keeps the body of its kind. If it needs other settings, it has to be a new kind.
- **A new kind**, also of custom pattern, starts with the length of its body. A mode has at most 54 bytes in all.

An app shows a mode it doesn't know as "Newer pattern", or `{"kind":"unknown"}` in JSON, and never sends it. A bulb refuses commands it doesn't understand. Apps from before this rule can't read the state at all while the bulb plays a newer mode.
