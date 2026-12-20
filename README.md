# Rechargable RGB Christmas Bulb
> [!NOTE]
> This is a work-in-progress. I haven't recieved boards yet. There is no firmware, bringup, or control software yet

A set of replacement boards for modifying the *Home Depot 3ft LED Bulb* to replace the monochrome LEDs and D Cell batteries with programmable RGB LEDs and rechargable Li-ion batteries, controllable via BLE


| Front | Back |
| ----- | ----- |
| ![3d render of the front of the Controller PCB](img/controller-front.png) | ![3d render of the back of the Contoller PCB](img/controller-back.png)|
| ![3d render of the front of the LED PCB](img/leds-front.png) | ![3d render of the back of the LED PCB](img/leds-back.png)|

## Build requirements

| Item | Qty | Notes |
| ---- | --- | ----- |
| [LED Board](pcb/leds/) | 1 | |
| [Controller Board](pcb/controller/) | 1 | |
| 3.7V Lithium Batteries | 1-2+ | Recommended 2x 18650 or 21700 cells in parallel |
| Battery holder | AR. | |
| Battery Wire | AR. | Min 22-24AWG for 2A battery max |
| LED board Wire | AR. | Min 26-28AWG for <0.5A LED max |
| Solder | AR. | Should match the HASL type for your board|
| [Home Depot 3ft Bulb, White](https://www.homedepot.com/p/Home-Accents-Holiday-3-ft-Battery-Operated-LED-Giant-Bulb-24PA02589/329329471) | 1 | Internet # 329329471<br>Model # 24PA02589<br>Store SKU # 1011141065 |



## Firmware Installation

```
Install instrucions coming soon
```

## Software builds and tests

Run `cargo xtask ci` from the repository root to run the checks supported on
your machine. The Apple checks run only on Apple silicon Macs. To run an
individual task, use `cargo xtask <task>`.

| Task | Checks or output |
| --- | --- |
| `fmt` | Rust formatting |
| `lint` | Clippy on all workspace targets and rustdoc with warnings denied |
| `test` | Nextest with all features, then doctests |
| `check-features` | Core feature variants including no_std, then client tests without BLE |
| `coverage` | Workspace coverage with cargo-llvm-cov and nextest |
| `web` | WASM Clippy, release bundle, JavaScript syntax and web assets |
| `smoke-web` | Load the bundle built by `web` in headless Chrome and verify the bulb canvas mounts |
| `ios` | Build the device, simulator and macOS libraries into `apps/ios/Frameworks/BulbFFI.xcframework` |
| `check-ios` | Build the framework, run Swift tests and build the unsigned simulator app |

### Matching CI locally

Use rustup so [rust-toolchain.toml](rust-toolchain.toml) selects Rust, its
components and the WASM target. Cargo builds use the checked-in lockfile.
Install only the tools needed for the tasks you run.

- On Ubuntu 24.04, install `libdbus-1-dev` and `pkg-config` for Bluetooth.
- Use cargo-nextest 0.9.111 and cargo-llvm-cov 0.6.21 for tests and coverage.
- Use Trunk 0.22.2 and Node.js 26.13.1 for web builds. The [Trunk configuration](crates/bulb-web/Trunk.toml)
  pins wasm-bindgen and wasm-opt. Keep wasm-bindgen in sync with Cargo.lock.
- The web job runs Chrome for Testing 159.0.8154.112 on Ubuntu 22.04
  so the pinned browser can start its sandbox. Set `CHROME` to
  the browser executable if it isn't available as `google-chrome` on PATH.
  On macOS the standard Chrome executable is
  `/Applications/Google Chrome.app/Contents/MacOS/Google Chrome`.
- Apple builds require Xcode and `rustup target add aarch64-apple-ios aarch64-apple-ios-sim`.
  CI uses macOS 26 and Xcode 26.6. Set `DEVELOPER_DIR` to the selected
  Xcode installation's `Contents/Developer` directory.

The [workflow](.github/workflows/ci.yml) pins CI tool versions and action
commits. Local commands use installed tools. Hosted runner images and
system packages can change within the selected OS release.

### Download builds

Open a successful [CI run](https://github.com/stathopulos/christmas-light/actions/workflows/ci.yml)
for the commit you want and scroll to **Artifacts**. Sign in to GitHub to
download them. Pull requests and pushes to `main` produce these builds,
which expire after 14 days.

| Artifact | Contents |
| --- | --- |
| `bulb-linux-x86_64.tar.gz` | Release CLI for x86-64 Linux, built on Ubuntu 24.04 |
| `bulb-macos-arm64.tar.gz` | Release CLI for Apple silicon Macs |
| `bulb-web` | Release WebAssembly bundle and static assets, ready to serve over HTTP |
| `bulb-apple.tar.gz` | BulbFFI XCFramework and unsigned debug app for the Apple silicon iOS Simulator |

Extract the CLI archive and run `./bulb --help`. The simulator app cannot
be installed on a physical iPhone.
