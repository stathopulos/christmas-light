# Benchmarks

Commands and code paths in this guide are relative to the `software/` directory.

| What | How it is measured | Checked in CI |
| --- | --- | --- |
| Firmware instructions, stack and heap | Emulated ESP32-C3, same result every run | Yes |
| Firmware flash and RAM | Size of the release image | Yes |
| Web controller and installer downloads | Size of the release bundle | Yes |
| Frame time and memory with the radio on | `hw perf` on a real board | No |
| CLI startup and hub speed | Wall clock on an idle computer | Only that they run |

## Firmware

[Firmware CI](../../.github/workflows/firmware.yml) runs these and shows them in
the job summary. On x86-64 Linux, `nix run -L .#verify-firmware` does the same.

The [benchmark cases](../firmware/bulb-fw-esp32c3/src/bench.rs) run on the
emulated chip, which counts instructions exactly. Each result is the most
expensive run of that case.

- `frame/*` is one LED frame of each pattern. At 160 MHz there are 2.56 million
  clock cycles between frames, shared with Bluetooth.
- `minute/lit` and `minute/standby` are one minute of the main loop at its own
  pace. They also grow when something runs more often. Standby skips the time in
  light sleep.
- `heap_bytes` is everything the case allocated, even if it was freed again.

The same cases on a Rev A board ran within 3% of these instruction counts. A
minute took 1.3 cycles per instruction, which is 0.6% of the processor's time
when lit. QEMU does not model slow flash reads. Code that has
not run for a while took up to 13 times as many cycles as instructions, so use
the counts to compare versions and [a board](#on-a-board) for real time. Nothing
here measures power. The LEDs, the radio and sleep current need
the [board test](board-test.md#step-7-sleep-and-button).

### When the check fails

Results are compared with
[bench-baseline.json](../firmware/bench-baseline.json), and the report marks
what went over its limit.

| Result | Allowed growth |
| --- | --- |
| Instructions, heap | 3% |
| Stack | 10%, or 256 bytes if that is more |
| Image flash and RAM | 2% |

If the growth is worth it, download `firmware-test-reports` from the failed run
and copy the results you meant to change from `bench-candidate.json` into the
baseline. Leave the others, so that unrelated growth still adds up to a failure.
Do the same after adding a benchmark. To keep an improvement from slipping back,
use the file from `test-reports` in the `bulb-fw-esp32c3` download of the
passing run.

### On your computer

Get the `riscv32` build of [Espressif's QEMU](https://github.com/espressif/qemu/releases)
in the version that [esp-qemu.nix](../nix/esp-qemu.nix) pins, and install
`espflash`. The Mac build needs `brew install pixman libgcrypt sdl2`. Then, from
the `software/` directory:

```sh
export ESP_QEMU_BIN=/path/to/qemu/bin/qemu-system-riscv32
cd firmware
cargo fw bench
```

This builds the current checkout first. It leaves out the image size, because a
plain Cargo build differs by about 1% between computers. The Nix build
[does not](firmware.md#how-builds-stay-identical).

### On a board

`hw perf` on the [serial console](firmware.md#flashing-and-serial-console)
prints the highest heap and stack use since boot, and the time from when each
frame was due until the loop had sent it and finished its other work. Frame times start over with every call, so
call it twice and read the second result. A flash save that erases a sector holds
up one frame by about 20 ms, and the first `hw perf` can by a few milliseconds.

| Rev A board, frame time | Average | Longest |
| --- | --- | --- |
| Any built-in pattern, no Bluetooth client | 0.8 to 1.0 ms | 4.0 ms |
| Client with live updates | 1.3 ms | 3.9 ms |
| Client sending commands non-stop | 1.6 ms | 5.5 ms |

The heap peaked at 37 of 102 kB and the stack at 10 of 217 kB.

The USB test suite records the same numbers in its report.

## CLI and hub

Close other programs, then compare two versions on the same computer, from the
`software/` directory.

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
fails above a fixed limit, one for the controller and one for the installer.
The [Pages workflow](../../.github/workflows/pages.yml) runs it.
