# Bootloader

`bootloader.bin` is the second-stage bootloader of
[ESP-IDF v5.5.7](https://github.com/espressif/esp-idf/tree/v5.5.7) for the ESP32-C3. It differs from
the one inside `espflash` in one setting that matters, `CONFIG_BOOTLOADER_APP_ROLLBACK_ENABLE`. With
it, new firmware that crashes or hangs before it was confirmed is replaced by the previous one.
Without it, the bulb would start the broken firmware for ever.

`./build.sh` builds it from source and compares the result with this file.
[CI](../../../../.github/workflows/bootloader.yml) does the same when anything here changes. To move
to another ESP-IDF release, change the version in `build.sh` and run `./build.sh --update`.

The firmware refuses Bluetooth updates unless exactly this bootloader is installed. Updates never
replace it. Only a USB install does.
