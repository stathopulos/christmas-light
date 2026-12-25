# Bootloader

`bootloader.bin` is the second-stage bootloader of
[ESP-IDF v5.5.7](https://github.com/espressif/esp-idf/tree/v5.5.7) for the ESP32-C3. It differs from
the one inside `espflash` in one setting that matters, `CONFIG_BOOTLOADER_APP_ROLLBACK_ENABLE`. With
it, new firmware that crashes or hangs before it was confirmed is replaced by the previous one.
Without it, the bulb would start the broken firmware for ever.

`./build.sh` builds it from source and compares the result with this file.
[CI](../../../../.github/workflows/bootloader.yml) does the same when anything here changes. To move
to another ESP-IDF release, change the version in `build.sh`, run `./build.sh --update`, and append
the new `(hashed_len, sha256)` entry to `KNOWN_GOOD_BOOTLOADERS` in
`software/firmware/bulb-fw-esp32c3/src/update_flash.rs`.

The firmware refuses Bluetooth updates unless the installed bootloader matches an entry in
`KNOWN_GOOD_BOOTLOADERS`. Updates never replace the bootloader (only a USB install does), so never
remove an older rollback-capable bootloader hash from `KNOWN_GOOD_BOOTLOADERS` — doing so would
permanently block Bluetooth updates on bulbs already in the field.
