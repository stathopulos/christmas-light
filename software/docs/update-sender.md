# Using the firmware sender

The CLI uses [the native adapter](../crates/bulb-client/src/update.rs) for Tokio, USB and BLE.
WebAssembly and iOS can depend directly on [bulb-update](../crates/bulb-update/src/lib.rs)
from `bulb-web-update` or `bulb-ffi`.

```toml
[dependencies]
bulb-update = { workspace = true, features = ["owner"] }
```

Omit `owner` for an external signer. The default sender has no dependency on a runtime,
Bluetooth stack or SSH. The firmware uses only the [wire format](protocol.md#firmware-updates)
from `bulb-core`.

## Installing from iPhone

Connect to the claimed bulb over Bluetooth and tap **Update firmware**. In Files,
choose the trusted release’s `app.bin` and the encrypted OpenSSH private key from
the CLI claim. Enter its passphrase and tap **Check firmware**. The app verifies
the image, claim status, and packet size before showing the review screen. Check
the bulb ID and both versions before approving installation or a downgrade.

Leave the app open and the bulb powered through restart and confirmation. Each
post-reboot reconnect attempt and GATT read or write is bounded so a stalled link
drops and retries within the 90-second reconnect window instead of aborting early.
Cancel or backgrounding stops the session. Once installation has begun, cancellation
cannot undo a confirmation that already reached the bulb. A confirmed rollback is
reported directly. If the outcome is uncertain after a timeout, disconnect, or
refusal, allow five minutes for rollback and reconnect to check the version.
After the update, dismiss the sheet and tap **Reconnect Bluetooth** for controls.

## Before writing

1. Read the user's local `app.bin` as bytes and call `FirmwareImage::parse(bytes)`.
   Use a trusted release. The chip, project and trailing digest checks detect wrong or damaged files
   but cannot establish who published the image.
2. Use `owner::OwnerFile::parse(&file_bytes)` with the existing encrypted OpenSSH Ed25519
   file created by the CLI. The public half is available through `public_key()`.
   Prompt locally and run `file.unlock(&password)` on a worker or background thread.
   Keep the resulting `OwnerSigner` inside Rust through confirmation. Never upload, persist or
   log keys or passwords. Release password buffers promptly and drop the signer on completion,
   failure or cancellation. Expose update actions through the bridge, never arbitrary signing.
3. Pin the selected device identity for the entire operation. Implement `UpdateTransport` for
   one connection. Read raw status bytes and serialize writes with response to the Update
   characteristic. Await each completion and exclude unrelated operations. A Web Bluetooth
   adapter can await local promises without `Send`. An iOS adapter can drive the future from
   CoreBluetooth completions using an opaque Rust session handle. Bind callbacks to the active
   connection so stale completions cannot reach a new session.
4. Call `read_status(&link).await`. Check that the bulb is claimed and idle in slot 0 or 1.
   Save its status and the expected new slot (`1 - status.slot`). Parse the image version
   with `FirmwareVersion::parse(image.version())` and show both versions. Each component
   must fit in one byte. Use `target.is_downgrade_from(status.fw_version)` to decide if
   explicit approval is needed. The bulb reports only three numbers, so a local prerelease
   such as `1.2.3-rc.1` counts as older than an installed `1.2.3`. Build metadata is ignored.
   The web app directs owners to the CLI for downgrades.

## Transfer and restart

Call `send_with_status(&link, &image, sign, progress).await`. The signing callback
receives the challenge status and the bytes to sign. Refuse to sign if the phase,
slot or installed version changed since review. See [the CLI](../crates/bulb-cli/src/update.rs).
Progress reports bytes against `image.bytes().len()`. The sender handles the challenge,
chunk sizing, lost data replies and installation. A successful send still needs confirmation.

If the connection drops during `Install` and the status read also loses the
link, `send_with_status` can return success so the caller proceeds to
`confirm_in_slot`. This applies only after every data chunk was acknowledged.
Never send `Install` twice. A refusal or a live report that the selected image
did not start is terminal. The simpler `send` returns the error on loss of both
replies because its caller may lack the original slot.

Close the original link. The CLI and iPhone wait three seconds between connection attempts
and allow 90 seconds for reconnection. The browser uses a 150-second overall window,
with up to ten seconds for each connection attempt or GATT operation after restart.
Bound each reconnect attempt and individual GATT
read/write so a stalled post-reboot link drops and retries within the reconnect window
instead of blocking until the outer deadline. Reopen the **same device** by its stable
identifier, even when several have the same name, refresh the connection's `write_limit`,
rediscover Update and call
`confirm_in_slot(&link, &image, expected_slot, sleep, |bytes| Ok(signer.sign(bytes))).await`.
Supply an async delay taking `Duration` and wrap each confirmation attempt, including reads
and writes, in a `CONFIRM_TIMEOUT` deadline (60 seconds). The sender checks the image ID
and trial ownership, handles busy replies and recognizes an already kept image in
the expected slot. This prevents a stale reply from an earlier installation of
the same image from passing as confirmation. The simpler `send` and `confirm`
entry points remain available for callers without review and slot checks.

Retry transient connection failures within the reconnect window, but surface persistent
packet-size errors rather than spinning to timeout. Treat `Error::Command` and
`Error::Update` as terminal. On cancellation or timeout, stop pending operations and release
the connection. Report a definitive rollback (`Error::Command`) directly. Report an
uncertain result only when confirmation might have reached the bulb or a trial remains
unconfirmed (cancellation, timeout, transport loss, or a post-reboot refusal). An unconfirmed
trial rolls back within five minutes. Never confirm a different image.
