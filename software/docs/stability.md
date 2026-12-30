# Software stability checklist

Assess each component against a specific commit and the devices it supports.
Keep the control path usable with older bulbs even when diagnostics or updates
are unavailable. Report update support, battery estimates and ordinary control
separately. A successful build alone cannot establish all three.

## December assessment

This assessment covers [the client changes](https://github.com/stathopulos/christmas-light/pull/120)
at `2b9438a` and [firmware 0.1.7](https://github.com/stathopulos/christmas-light/pull/112)
at `167c43b`. The Rev A results identify each build tested on the board.
**Met** covers only the capability named in the row. **Needs hardware** means
the corresponding field behavior still needs verification. Use the acceptance
criteria below when repeating the assessment.

| Component | Verdict | Evidence and remaining work |
| --- | --- | --- |
| Core library | **Met** for rendering, simulation, text input and feature builds. | Property tests and the embedded builds with and without the `alloc` feature passed. The shared parser rejects malformed edits and nested previews without changing simulator state. |
| Binary protocol | **Met** for packet validation and backward compatibility. | Prior fixtures, unknown-mode tests and truncated report checks passed. The encoder rejects sequences outside one to eight stops. Valid packets retain their wire layout. |
| Rust client | **Met** for ordinary control and reconnection on the tested Mac. | Repeated BLE reads and previews agreed with USB. An older bulb correctly reported that Diagnostics was unavailable. Fixtures and simulated radios cover the newer replies. The client recognizes local clock sync inside a quoted preview without setting the clock. |
| CLI | **Met** for target selection, scripting and inspection. | Both feature sets passed. Tested JSON exit status, REPL errors, ownership target conflicts, USB input clearing and live frames from a newer hub. Preview bytes agree whether the unit is omitted, attached or separated by a space. |
| Simulator and hub | **Met** for local storage and multi-client simulation. | Opening a file or editing another bulb now fails without rewriting the file if a saved sequence has zero or more than eight stops. Concurrent edits, invalid remote selectors, lag and explicit disconnects passed. The hub is intentionally in memory. |
| Web controller | **Met** for control and reconnection on one Mac. **Needs hardware** for broader coverage. | The Node bridge and Chrome smoke suites passed. A real Chromium session recovered after a board reset. Bridge tests cover a stalled connection completing after a retry. Check system permissions and interaction on [other devices](https://github.com/stathopulos/christmas-light/issues/114). |
| iPhone and C bridge | **Met** for bridge compatibility. **Needs hardware** for phone behavior. | The Swift suite passed on macOS and iOS Simulator, including a missing state notification, a duplicate countdown during a fade, service changes and loss of the final install reply. Check backgrounding, permission recovery and the real phone cache on a device. |
| Firmware | **Met** for USB input and software recovery on the tested board. **Needs hardware** for battery and wake claims. | The crash tests passed in both standalone host configurations, with and without the `alloc` feature. All 12 virtual board checks, both longer standby tests and the radio and flash suites passed. Sparse-wake tests cover charge detection and disconnected runtime. Retain the existing wake window until current and phone discovery are measured. |
| USB installer | **Met** for image checks and recovery from slot 1. **Needs hardware** for the native chooser. | The installer checks the complete image before opening the port. Chrome rejected a damaged bootloader with an intact app. The installer code preserved owner and settings through a physical reinstall using a serial adapter. Repeat through the browser's Web Serial picker. |
| Update senders | **Met** for the tested CLI and browser transfers and rollback cases. **Needs hardware** for power loss and phone updates. | Automated tests cover explicit refusals, lost install replies and stale slots. Repeat on battery and with controlled power cuts before relying on updates in a sealed bulb. |

The version check passed against firmware 0.1.6. A clean Nix rebuild on
Apple silicon matched all five checksums. The ELF audit put the application
at 28.91% of one slot. The web installer contains the same bootloader,
partition table and app bytes as the production image, with trailing erased
flash omitted. The downloadable app also matched byte for byte.

## Follow-up checks

Firmware 0.1.8 passed the virtual board tests and the production image used
28.87% of one app slot. The update tests now restart the simulated board after
a change of clock and power during a trial. Rollback restores the previous
clock and power. Confirmation keeps the changes even on an immediate restart.
The board refuses USB settings writes, erases and factory resets during a
trial. We repeated these checks on a [Rev A bulb](#firmware-018).

The CLI tests now cover a name that looks like a future simulator ID and
line-delimited JSON from `watch`. Browser tests cover stalled service discovery,
reads and writes after installation and a late reply from an abandoned link.
The phone tests use a local WebSocket hub to check dropped connections,
overlapping commands and a reply for a different device.

## Rev A bench results

### Firmware 0.1.8

On macOS 27.2.1 with the CLI from `8cd52ce`, we tested the production image
(`7c14b6e328cf`) on one USB-powered Rev A bulb. We compared two full flash
backups before installing 0.1.7 in slot 0 and claiming it with a temporary key.

- **Rollback.** We sent a signed USB update and stopped the sender before
  confirmation. In slot 1 on trial, we changed the clock from 12:00 to 19:00,
  renamed the bulb, reduced brightness from 24 to 9 and turned it off.
  USB save, verify, erase and factory reset all returned `FirmwareOnTrial`.
  The flash sequence stayed at 3. USB `reboot` returned to 0.1.7 in slot 0
  with `RolledBack`, the previous owner and name, brightness 24, the light
  on and the clock advancing from 12:00.
- **Confirmation.** A signed Bluetooth upgrade took 166.1 seconds including
  unlock, restart and confirmation. USB reported the expected build in slot 1
  with `Kept`. All eight automated USB checks and five BLE checks passed.
  During a signed USB reinstall of the same image into slot 0, we set the
  clock to 19:00 and turned the bulb off. We requested a reboot as soon as
  the CLI reported success. The clock continued from 19:00 and the bulb
  stayed off in slot 0 with `Kept`.
- **Presets and sleep.** After restart, USB listed all eight saved eight-stop
  sequences. With a ten-minute timer configured, changing button wake during
  a 30-second fade left the countdown at 30 seconds. After 30 seconds the
  bulb reported that it was asleep.

We released the test owner and restored the original 4 MiB flash. The complete
readback matched both backups before boot. USB confirmed the original firmware
and presets. USB and BLE agreed on the off state, Candle and brightness 255.
The automated checks did not verify LED appearance, physical switch actuation
or behavior during loss of external power.

### Firmware 0.1.7

On macOS 27.2.1 we backed up the USB-powered board twice, installed 0.1.6
(`0c28bdd6585b`) in slot 0 and claimed it with a disposable key. The CLI
signed and sent 0.1.7 over BLE in 190.3 seconds including unlock, restart
and confirmation. USB reported slot 1, build `a99434ddfb7d` and `Kept`.
The test owner, name, Candle pattern, brightness (31/255) and all eight
preset entries matched. All eight automated USB checks and five BLE checks
passed on the new image.

The USB console rejected malformed commands, including nested previews,
repeated units and an incomplete quoted name. It ignored invalid UTF-8 and
an oversized line, then answered the next status request. The power,
brightness, current limit, boot count and flash sequence stayed unchanged.
Replacing a multibyte character with backspace and saving the name survived
a restart.

The clock stayed within one second of the host across ten software
restarts. With the bulb off and the clock set to 16:59, we requested a
restart after 59 seconds. The 17:00 schedule turned the bulb on. The CLI
refused to install 0.1.6 without the downgrade option. A signed USB
reinstall of 0.1.7 returned to slot 0 with `Kept`, the same owner, settings
and presets, and the clock still within one second of the host.

We released the test owner and restored the original 4 MiB flash. Before
boot, the full readback matched both backups. USB and BLE then confirmed
the original off state, Candle pattern and brightness (255/255). All these
tests used continuous USB power.

### Initial recovery checks

On macOS 27.2.1, two reads of the USB-powered board's original 4 MiB flash
matched byte for byte. We checked the release checksums and installed the
production build from `89a1247` over the older single-app layout. The running
build ID matched the SHA-256 of `firmware.elf` (`0c28bdd6585b` prefix).
In this first run both slots used the same image, so slot numbers and update outcomes were
essential to distinguishing a successful install from a rollback.

- All eight automated USB checks and five BLE checks passed. The Mac saw
  Diagnostics after the upgrade and could read a retained crash report.
  A separate USB run with a mismatched ELF stopped at the first check.
- Web Bluetooth in Helium (Chromium 146) handled closing the chooser and
  selecting the bulb on retry. A slider edit from 31 to 49 reached the board.
  We rebooted during more edits, set brightness to 36 over USB and reconnected.
  The browser showed 36. Restoring 31 also agreed with a fresh CLI connection.
  Power, timer, fade and wake settings matched USB and native BLE readings.
- With a temporary test owner, killing the CLI sender and resetting the bulb
  during separate BLE transfers both left slot 0 usable. A subsequent signed
  BLE update took 171 seconds including key unlock and confirmation. USB
  reported slot 1 and `last=Kept`.
- The shipped installer ran under Node with an adapter for the physical USB
  port. All three write ranges verified. The board returned to slot 0 with
  the same owner, name, pattern, brightness and presets. DeviceAccess exposed
  the Bluetooth chooser but did not expose the serial chooser.
- We interrupted the USB sender twice at restart. In one run we rebooted
  during the trial. In the other we let the five-minute timer expire. Both
  returned to slot 0 with `last=RolledBack`, retained the owner and restored
  the saved settings.
- The web updater cancelled a transfer at 3% and USB showed slot 0 idle.
  A second run took 166 seconds from opening the chooser to verification.
  The browser reconnected and confirmed the install. USB showed slot 1,
  `last=Kept` and the same test owner.

These checks used software resets and continuous USB power. They leave
battery contact faults, physical power interruption and LED behavior untested.
See [the recovery log](https://github.com/stathopulos/christmas-light/issues/111)
for the return transfer and board cleanup.

### Distinct images on the same bulb

We repeated the test on USB power with two separately checksummed builds of
the same firmware version. The CLI signed each BLE transfer with a disposable
owner key. USB readback confirmed the running ELF hash, slot and outcome.

| Source | Destination | Time including confirmation | USB result |
| --- | --- | --- | --- |
| `62e11fe` in slot 0 | [Earlier build of #112](https://github.com/stathopulos/christmas-light/pull/112) at `eb16f30` | 170.9 s | Slot 1, `45b3c0aa6663`, `Kept` |
| `eb16f30` in slot 1 | `62e11fe` | 171.2 s | Slot 0, `0c28bdd6585b`, `Kept` |

Both transfers preserved the test owner, Candle pattern, brightness (31/255)
and saved presets. These readings confirm state after restart. Check the
actual light output separately.

We then sent three signed test builds by USB from slot 0. A panic at entry
(`6eca5354f164`), a hang at entry (`68f7ae5e3f40`) and a hang just after
watchdog startup (`34e7512305ad`) each returned automatically to slot 0.
The CLI reported failure each time. USB showed the original build, `Idle`
and `RolledBack`, with the same owner and settings. After releasing the
claim over USB, the next BLE update was refused.

### Standby and recovery

On `62e11fe` the Mac read state and telemetry over BLE in 2.99 s with the
bulb off and USB attached. After explicit sleep, we used `hw sleep light 50`
and started scanning when the port disappeared. The reads took 33.30 s with
a 30 s wake interval. Both replies marked the estimate as standby (22,956
and 23,252 minutes respectively). These are predictions after disconnect.
A meter and a visual check are still needed.

A separate scratch build (`a7f9b8f7ed85`) accepted fault commands over USB.
The time from each command to the USB startup banner was 0.37 s for a
panic, 10.36 s for a watchdog hang and 10.38 s for a third crash. The first
two retained the running clock and Candle settings. The third used a
breakpoint near the stack limit. It verified exception recovery, leaving
the hardware stack watchpoint untested. All three decoded with the matching ELF.

The third restart used temporary defaults with no clock or settings scan.
After `reboot` the saved settings returned. The crash survived reboot, a USB
chip reset and a USB factory reset. BLE exposed the same failing function
and withheld the message. The factory reset restored button wake, cleared
a second disposable owner and blocked a BLE update. Clearing the record
over USB left it absent after reboot.

After testing we wrote back the original 4 MiB and verified a full read
against both backups before boot. The original firmware started with the
bulb off, brightness 255 and the Candle pattern.

### Closing the web updater during reconnect

On `a23f0c4`, Helium directed the older bulb without the update service to
USB. After a USB install, we signed a BLE reinstall of the same build
(`0c28bdd6585b`). We closed the updater tab when it showed Reconnecting,
153 seconds after opening the chooser. USB showed slot 1 in `Trial`.
After five minutes with the sender closed, slot 0 reported `RolledBack`.
The owner, Candle settings and all eight presets matched. We released the
test claim and restored the original flash. A full read matched both
backups before boot. USB and BLE confirmed the original off state.

## What to verify

| Component | Acceptance criteria | Evidence to keep |
| --- | --- | --- |
| Core library and protocol | The same command yields the same state over text and GATT. Short packets fail without a write. Unknown modes leave other controls usable. Old settings and messages still decode. | [Format fixtures](../crates/bulb-testkit/fixtures/README.md), property tests, core feature builds and [packet layouts](protocol.md#state) |
| Rust client and CLI | A stale connection cannot complete a new request. A failed refresh after a write tells the caller to check state. An explicit device ID cannot fall back to another bulb's name. Scripts can distinguish errors from results. | Both CLI builds, WebSocket integration tests and the physical read check below |
| Simulator and hub | Two clients can change different bulbs without losing edits. An invalid or unsupported store stays intact. Lagged clients can reconnect and read current state. | File, concurrent writer, hub and disconnect tests in the [workspace suite](builds.md#targeted-checks) |
| Web controller | Initial state and telemetry decode before control starts. Dropped writes recover or disconnect. Optional diagnostics can be missing. Reconnecting never resends the previous session's edits. | [Built site smoke test](builds.md#web-controller), bridge tests and a physical Web Bluetooth session |
| iPhone and C bridge | The app and Rust agree on fixtures. Test a stalled connection, switching bulbs during a write, backgrounding, permission denial and restoring settings. | [Swift, simulator and UI tests](builds.md#native-builds) plus the [physical checklist](iphone-check.md) |
| Firmware | A clean rebuild matches. Prior settings survive reset. Check boot, flash faults, watchdog recovery, clock, standby and current on the supported board revision. | [Firmware verification](firmware.md#running-automated-tests-no-hardware-needed), [resource budgets](benchmarks.md) and [board tests](board-test.md) |
| Installer and update senders | The installed and downloadable images match. Confirm on the original target, preserve settings and owner, and recover from loss of power, connection or confirmation. | Pages installer test, [update tests](update-sender.md) and [physical interruptions](https://github.com/stathopulos/christmas-light/issues/111) |

## Check a candidate

Run from `software/`. Use the [targeted CI commands](builds.md#targeted-checks)
for the full platform and feature matrix. These checks also work during development.

```sh
cargo test --locked --workspace --all-features
cargo test --locked -p bulb-cli --no-default-features
node --test crates/bulb-web/tests/ble_bridge.test.cjs
(cd firmware && cargo test --locked --workspace --all-features --exclude bulb-fw-pcb && cargo fw virtual)
```

Check the [PCB contract](firmware.md#check-the-firmware-against-the-boards) on the
board files for the revision under test. Use x86-64 Linux for the production
boot and power-interruption tests in QEMU. Run the Apple checks on a Mac.
Compare production bytes with the intended base using the
[firmware version check](firmware.md#when-to-raise-the-firmware-version).

### Physical read check

Close other clients. With the bulb awake, use the USB console to record
`hw info` and `status`. Close the console. In the Bluetooth-enabled CLI run

```sh
bulb --transport ble --json devices --timeout 40
# Copy the full ID from this computer's scan.
bulb --transport ble --device "$ID" --json status
bulb --transport ble --device "$ID" --json ble toggle
bulb --transport ble --device "$ID" --json frame
bulb --transport ble --device "$ID" --json status
```

The preview encodes a toggle without sending it. Check the power, mode,
brightness, name and sleep configuration against the first reading. Allow
for scheduled changes, live frames and battery readings. Check that a second
client can connect afterwards. Record the build ID if available, hardware
revision, host OS, transport and any failed step. Omit peripheral identifiers
and keys. Repeat with Diagnostics absent and present.

## Outstanding physical evidence

- [Browser and phone control](https://github.com/stathopulos/christmas-light/issues/114)
  needs system permission changes and a real iPhone.
- [Phone service discovery](https://github.com/stathopulos/christmas-light/issues/44)
  needs a phone that cached the older table before the upgrade. The Mac
  discovered the new feature. The virtual radio checks that
  [Service Changed](protocol.md#discovering-new-features) keeps its handle
  and that a new connection starts without the old subscription.
- [Standby and battery life](https://github.com/stathopulos/christmas-light/issues/48)
  need measured current and wake success across phones. Record the charge,
  unplug and wake readings with a stable battery contact. The simulated gauge
  can still mistake unplugging during the taper for a full battery.
- [Interrupted updates](https://github.com/stathopulos/christmas-light/issues/111)
  still need battery operation, controlled power cuts, a weak signal, iPhone
  checks and the native Web Serial picker. Follow the
  [firmware warning](firmware.md#updates-over-bluetooth) before sealing a bulb.
- [Button, reset and crash checks](https://github.com/stathopulos/christmas-light/issues/116)
  need visual confirmation, a meter, the physical switches, battery operation
  and a check of the hardware stack watchpoint.

Keep the [Bluetooth dependency pin](https://github.com/stathopulos/christmas-light/issues/42).
The published `trouble-host` 0.8.0 source (`42e3e04`) predates all five fixes
tracked there. The pinned revision (`a146dcf`) includes them. Repeat the virtual
radio and board checks when switching to a release that includes the fixes.
