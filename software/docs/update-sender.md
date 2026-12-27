# Using the firmware sender

The CLI uses [the native adapter](../crates/bulb-client/src/update.rs) for Tokio, USB and BLE.
WebAssembly and iOS can depend directly on [bulb-update](../crates/bulb-update/src/lib.rs)
from the Rust side of `bulb-web` or `bulb-ffi`.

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
the CLI claim. Enter its passphrase and tap **Check firmware**. Check the bulb ID
and both versions before approving installation or a downgrade.

Leave the app open and the bulb powered through restart and confirmation. Cancel
or backgrounding stops the session. Once installation has begun, cancellation
cannot undo a confirmation that already reached the bulb. If the result is
uncertain, allow five minutes for rollback and reconnect to check the version.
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
4. Call `read_status(&link).await` and compare `fw_version` with `image.version()` as in
   [the CLI](../crates/bulb-cli/src/update.rs). Show both versions and require explicit
   approval before downgrading. The low-level sender leaves version policy to its caller.

## Transfer and restart

Call `send(&link, &image, |bytes| Ok(signer.sign(bytes)), progress).await`.
Progress reports bytes against `image.bytes().len()`. The sender handles challenge,
chunk sizing, lost data replies and installation. A successful send still needs confirmation.

Close the original link. The CLI waits three seconds between connection attempts and allows
90 seconds for reconnection. Reopen the **same device** by its stable identifier, even when
several have the same name. Rediscover Update and call
`confirm(&link, &image, sleep, |bytes| Ok(signer.sign(bytes)))`. Supply an async delay taking
`Duration` and wrap the whole future, including reads and writes, in a `CONFIRM_TIMEOUT`
deadline (60 seconds). The sender checks the image ID and trial ownership, handles busy replies
and recognizes an already kept image.

Retry transient connection failures within the reconnect window. Treat `Error::Command` and
`Error::Update` as terminal. On cancellation or timeout, stop pending operations and release
the connection. Report an uncertain result if confirmation might have reached the bulb.
An unconfirmed trial rolls back within five minutes. Never confirm a different image.
