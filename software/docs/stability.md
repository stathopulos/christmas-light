# Software stability checklist

Use this list to check a commit before recommending it. Keep the control path
usable with older bulbs even when diagnostics or updates are unavailable.
Report update support, battery estimates and ordinary control separately. A
successful build alone cannot establish all three.

## Rev A bench results

Each run below used macOS 27.2.1, one Rev A bulb and continuous USB power. It
started with two matching backups of the full flash, and ended with a restored
flash that matched them. None of them covers battery operation, real power cuts,
the look of the light or a real iPhone.

| Firmware | Passed | Details |
| --- | --- | --- |
| 0.1.6, `89a1247` | 8 USB and 5 Bluetooth checks. Web Bluetooth control and reconnection. Updates over Bluetooth, USB and the browser, with interruptions in transfer, restart and trial | [Updates](https://github.com/stathopulos/christmas-light/issues/111#issuecomment-8183955147), [browser](https://github.com/stathopulos/christmas-light/issues/114#issuecomment-8177627201) |
| 0.1.6, `62e11fe` | Updates between two different builds in both directions. Rollback after three builds that crash or hang at startup. Crash reports, watchdog recovery and sleep with Bluetooth wake | [Updates](https://github.com/stathopulos/christmas-light/issues/111#issuecomment-8192125463), [crashes and sleep](https://github.com/stathopulos/christmas-light/issues/116#issuecomment-8192125948) |
| 0.1.6, `a23f0c4` | Rollback after the browser updater was closed while it reconnected | [Updates](https://github.com/stathopulos/christmas-light/issues/111#issuecomment-8194512670) |
| 0.1.7, `167c43b` | Update from 0.1.6, refused downgrade, malformed console input, the clock across ten restarts, and a schedule that starts during a restart | [Updates](https://github.com/stathopulos/christmas-light/issues/111#issuecomment-8201514753), [console and clock](https://github.com/stathopulos/christmas-light/issues/111#issuecomment-8303600664) |
| 0.1.8, CLI from `8cd52ce` | Settings changed during a trial come back after rollback and stay after confirmation. Presets and the sleep countdown after a restart | [Updates](https://github.com/stathopulos/christmas-light/issues/111#issuecomment-8303600664) |
| 0.1.10, builds `83046c72f504`, `4552eb445056` and `36486e537870` | Update from 0.1.8 over USB, mistyped console commands, a restart, and Bluetooth reads, writes and notifications awake, and reads and writes in light sleep. The light stayed off | [#138](https://github.com/stathopulos/christmas-light/pull/138) |

Add a row for each new run. Put the steps, times and build IDs in the issue that
it belongs to. Leave out peripheral IDs, keys and local paths.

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
for the full platform and feature matrix.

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
