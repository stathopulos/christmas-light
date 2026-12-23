# Benchmarks

| What | How it is measured | Checked in CI |
| --- | --- | --- |
| Firmware instructions, stack and heap | Emulated ESP32-C3, same result every run | Yes |
| Firmware flash and RAM | Size of the release image | Yes |
| Web app download | Size of the release bundle | Yes |
| Frame time and memory with the radio on | `hw perf` on a real board | No |
| CLI startup and hub speed | Wall clock on an idle computer | Only that they run |

## Firmware

[Firmware CI](../.github/workflows/firmware.yml) runs these and shows them in
the job summary. On x86-64 Linux, `nix run -L .#verify-firmware` does the same.

The [benchmark cases](../firmware/bulb-fw-esp32c3/src/bench.rs) run on the
emulated chip, which counts instructions exactly. Each result is the most
expensive run of that case. `frame/*` is one LED frame of each pattern. At
160 MHz there are 2.56 million clock cycles between frames, shared with
Bluetooth. An instruction takes one cycle or more, and QEMU does not model
slow flash reads, so use the counts to compare versions and
[a board](#on-a-board) for real time.

### When the check fails

Results are compared with
[bench-baseline.json](../firmware/bench-baseline.json). Growth of more than
10% fails, or 2% for the image. Stack can always grow by 256 bytes.

If the growth is worth it, download `firmware-test-reports` from the failed
run and commit its `bench-baseline.json` in place of the old one. Do the same
after adding a benchmark. To keep an improvement from slipping back, take the
file from `test-reports` in the `bulb-fw-esp32c3` download of the passing run.

### On a Mac or without Nix

Get the `riscv32` build of [Espressif's QEMU](https://github.com/espressif/qemu/releases)
in the version that [esp-qemu.nix](../nix/esp-qemu.nix) pins, and install
`espflash`. The Mac build needs `brew install pixman libgcrypt sdl2`.

```sh
export ESP_QEMU_BIN=/path/to/qemu/bin/qemu-system-riscv32
cd firmware/bulb-fw-esp32c3
cargo build --locked --release --no-default-features --features qemu
espflash save-image --chip esp32c3 --flash-size 4mb --partition-table partitions.csv \
  --merge target/riscv32imc-unknown-none-elf/release/bulb-fw-esp32c3 target/qemu.bin
cd ..
cargo fw bench --qemu-image bulb-fw-esp32c3/target/qemu.bin
```

### On a board

`hw perf` on the [serial console](firmware.md#flashing-and-serial-console)
prints the highest heap and stack use since boot, and the time from when each
frame was due until it was sent. Frame times start over with every call, so
call it twice and read the second result. A flash save can hold up a frame.
The USB test suite records the same numbers in its report.

## CLI and hub

Close other programs, then compare two versions on the same computer.

```sh
git switch main
cargo bench -p bulb-cli --bench cli -- --save-baseline main
git switch -
cargo bench -p bulb-cli --bench cli -- --baseline main
```

`hub/command/32_listeners` sends one command while 32 other clients get the
update.

## Web app

[smoke-web](../crates/smoke-web/src/main.rs) lists the size of each file and
fails above a fixed limit. The [Pages workflow](../.github/workflows/pages.yml)
runs it.
