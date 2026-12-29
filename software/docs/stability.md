# Software stability checklist

Assess each component against a specific commit and the devices it supports.
Keep the control path usable with older bulbs even when diagnostics or updates
are unavailable. Report update support, battery estimates and ordinary control
separately. A successful build alone cannot establish all three.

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

- [Phone service discovery](https://github.com/stathopulos/christmas-light/issues/44)
  needs a phone that cached the older table before the upgrade.
- [Standby and battery life](https://github.com/stathopulos/christmas-light/issues/48)
  need measured current and wake success across phones. Keep estimates labelled.
- [Interrupted updates](https://github.com/stathopulos/christmas-light/issues/111)
  need a recoverable board and a controlled bench setup. Follow the
  [firmware warning](firmware.md#updates-over-bluetooth) before sealing a bulb.

Also track the [Bluetooth dependency pin](https://github.com/stathopulos/christmas-light/issues/42)
when updating dependencies. Retain the virtual radio regression suite.
