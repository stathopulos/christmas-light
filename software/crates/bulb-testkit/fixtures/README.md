# What earlier versions wrote

Bulbs, apps and saved data are not updated together. Each directory here holds what the software wrote at one commit, which is its name. The `formats` tests check that today's software still reads the same values from it, and still writes something that the earlier version can read. Only the bulb's own memory works in one direction: older firmware may refuse newer settings.

| File | What it is | Read by |
| --- | --- | --- |
| `bluetooth.json` | Every command, state, telemetry and frame packet, and the Bluetooth IDs | `bulb-core`, iPhone app |
| `diagnostics.json` | Optional Bluetooth crash and recovery characteristic and copyable report | `bulb-core` |
| `flash.json` | The bulb's settings partition after a save | Firmware |
| `crash.json` | The crash flash sector, including any event ID trailer | Firmware |
| `clock.json` | Three RTC words followed by the separate checksum register, all little-endian | Firmware |
| `owner.json` | Both owner flash sectors after a claim or release | Firmware |
| `sleep.json` | What the bulb keeps in RTC memory during deep sleep | Firmware |
| `hub.json` | Messages between `bulb sim-server` and each app | `bulb-client` (hub and CLI), web app, iPhone app |
| `state-file.json` | The simulated bulbs that the CLI saves | `bulb-client` |

Next to the bytes in `hex` is the `value` they stand for. Unused sequence stops and empty presets are left out of it. `ff*612` means 612 bytes of `ff`, which is erased flash.

## Changing a format

1. **Never edit or replace a fixture.** It stands for a bulb or phone that already exists. If a test fails, change the code.
2. **Only add.** New packet fields go at the end and are optional when reading. New JSON fields are an `Option` or have `#[serde(default)]`. Never move, rename, resize or reuse a field, flag, opcode or ID.
3. **Record the new format** in a new directory, in the same pull request. The old fixtures stay and must pass too.

Some changes look like additions but are not:

- **A new pattern, light mode, transition or motion.** Apps show it as "Newer pattern" if it follows [these rules](../../../docs/protocol.md#new-patterns-and-light-modes). Those from before the rules, like `901da6e`, refuse the whole state packet while the bulb uses it. A new opcode is safe, because an earlier bulb refuses only that command.
- **A higher `SCHEMA_VERSION`.** The firmware ignores saved settings with any other version and starts from the defaults. Read the earlier version too, and convert it.
- **A higher `PROTOCOL_VERSION`.** It locks out every installed app. It also erases settings like the point above, because the saved settings contain a state packet.

### Record a new fixture

Commit the change first, then name the directory after that commit. From `software/`:

```sh
export CAPTURE=$(git rev-parse --short HEAD)
cargo test -p bulb-core --test formats capture -- --ignored
(cd firmware && cargo test -p bulb-fw-sim --test formats capture -- --ignored)
```

This writes `bluetooth.json`, `diagnostics.json`, `flash.json`, `sleep.json`, `crash.json`, `clock.json` and `owner.json`. To record just the last three, use `capture_` instead of `capture` in the firmware command. Add new fields to the values in those tests first, and only keep the files whose format changed. For `state-file.json`, run the CLI with `--state-file`. For `hub.json`, copy the messages from a session between the app and `bulb sim-server`.

The simulator uses synthetic crash data and the public Edwards25519 base point for the owner. Never capture a device key. The interrupted release leaves both sectors intact so the reader must choose the newer record.

To reproduce the crash sectors before event IDs and check that the old reader can also load the newer sectors, run these commands from the repository root.

```sh
old=$(mktemp -d)
git archive 977156c software | tar -x -C "$old"
cp software/firmware/bulb-fw-sim/tests/formats/crash.rs "$old/software/firmware/bulb-fw-sim/tests/crash_formats.rs"
cp -R software/crates/bulb-testkit/fixtures/023b141 "$old/software/crates/bulb-testkit/fixtures/"
(cd "$old/software/firmware" && CAPTURE=977156c cargo test -p bulb-fw-sim --test crash_formats capture_crash -- --ignored &&
    cargo test -p bulb-fw-sim --test crash_formats)
diff -r software/crates/bulb-testkit/fixtures/977156c "$old/software/crates/bulb-testkit/fixtures/977156c"
```

### Breaking a format on purpose

Sometimes the old data isn't worth supporting. Then make sure it is refused and not misread:

1. Raise the version (`PROTOCOL_VERSION`, `SCHEMA_VERSION`) or change the marker (`BLB1`, `BLBR`).
2. Delete the fixtures that no longer apply, without changing the others.
3. Say in the pull request who loses what, such as "bulbs return to their default settings".

`sleep.json` is the exception. Installing firmware resets the chip, and any start except a timed wake clears this memory, so no version reads another's. Its test allows a new layout to refuse the old one, but not to misread it.

## Versions

| Directory | Contains |
| --- | --- |
| `023b141` | Crash sectors with event IDs, clock notes and owner partitions. |
| `977156c` | Crash sectors before event IDs. The erased trailer reads as an all-zero ID. |
| `e77feae` | First Bluetooth diagnostics packets, captured separately with `capture_diagnostics`. |
| `901da6e` | The first fixtures. None of these formats had changed since they were introduced, apart from the fuel gauge data that #18 added to `flash.json` and `sleep.json`. |
| `6260e1d` | #26. Telemetry gained the charge current and the time to full. The fuel gauge saves the voltage that the charge current adds instead of the current, and a flag for the measured load. From firmware without that flag it only keeps the level, because the resistance and capacity were learned from about twice the real LED current. |
| `a6b3b50` | #48. Bit 3 of the telemetry flags marks a standby estimate after disconnect. Only the new packet from the Bluetooth capture is included. |

The messages in `6260e1d/hub.json` were recorded between the real hub and the CLI, `ble_bridge.js` and the iPhone app's `WsSimTransport`. Its `state-file.json` was saved by the CLI, with only the line breaks changed.
