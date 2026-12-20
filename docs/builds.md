# Software builds and tests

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
| `xcode` | Build the framework and open the app in Xcode for local signing |
| `ipa` | Build a release IPA for local signing at `target/ChristmasBulb-unsigned.ipa` |
| `check-ios` | Build the framework, run Swift tests and build the unsigned simulator app |

### Matching CI locally

Use rustup so [rust-toolchain.toml](../rust-toolchain.toml) selects Rust, its
components and the WASM target. Cargo builds use the checked-in lockfile.
Install only the tools needed for the tasks you run.

- On Ubuntu 24.04, install `libdbus-1-dev` and `pkg-config` for Bluetooth.
- Use cargo-nextest 0.9.111 and cargo-llvm-cov 0.6.21 for tests and coverage.
- Use Trunk 0.22.2 and Node.js 26.13.1 for web builds. The [Trunk configuration](../crates/bulb-web/Trunk.toml)
  pins wasm-bindgen and wasm-opt. Keep wasm-bindgen in sync with Cargo.lock.
- The web job runs Chrome for Testing 159.0.8154.112 on Ubuntu 22.04
  so the pinned browser can start its sandbox. Set `CHROME` to
  the browser executable if it isn't available as `google-chrome` on PATH.
  On macOS the standard Chrome executable is
  `/Applications/Google Chrome.app/Contents/MacOS/Google Chrome`.
- Apple builds require Xcode and `rustup target add aarch64-apple-ios aarch64-apple-ios-sim`.
  CI uses macOS 26 and Xcode 26.6. Set `DEVELOPER_DIR` to the selected
  Xcode installation's `Contents/Developer` directory.

The [workflow](../.github/workflows/ci.yml) pins CI tool versions and action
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
| `ChristmasBulb-unsigned.ipa` | Release build for physical iPhones running iOS 17 or later, requires signing |
| `bulb-apple.tar.gz` | BulbFFI XCFramework and unsigned debug app for the Apple silicon iOS Simulator |

Extract the CLI archive and run `./bulb --help`. The simulator app cannot
be installed on a physical iPhone.

### Run on your iPhone with Xcode

Run `cargo xtask xcode` on an Apple silicon Mac. This builds the Rust
framework and opens the app project. Add your Apple account in Xcode
Settings, select the ChristmasBulb target under **Signing & Capabilities**,
leave automatic signing enabled, and choose your team for **Debug**.
If the bundle ID is unavailable, choose a unique one for Debug.
Select the connected iPhone as the destination and press **⌘R**.
Run the task again after changing Rust code.

To keep personal settings out of the shared project, you can instead put
these values in the Git-ignored `apps/ios/Signing.local.xcconfig` before
opening Xcode. Replace both examples with your own values.

```xcconfig
DEVELOPMENT_TEAM = ABCDE12345
PRODUCT_BUNDLE_IDENTIFIER = com.example.yourname.christmasbulb
```

Only Debug reads this file. The Release IPA stays unsigned.

### Sideload a downloaded IPA

Download `ChristmasBulb-unsigned.ipa` from a trusted build of `main` or
build it locally with `cargo xtask ipa`. The IPA contains the device app.
It needs a signature and provisioning profile for your phone before iOS
will install it.

With [AltStore Classic](https://faq.altstore.io/altstore-classic/your-altstore) set up on your iPhone, keep AltServer running on
your computer. Save the IPA to Files, then select it using **+** under
**My Apps** in AltStore Classic to sign and install it. Refresh the app
before its provisioning expires.

With [Sideloadly](https://sideloadly.io/), connect your iPhone to the
computer, select it in Sideloadly, and drag in the IPA. Enter your Apple ID
in Sideloadly and select **Start** to sign and install the app.
