# Software builds and tests

Commands and code paths in this guide are relative to the `software/` directory.

## Quick start

[Install Nix](https://nix.dev/install-nix) on Linux (x86-64 or ARM64) or
an Apple silicon Mac. CI uses Nix 2.36.1. Enable flakes if your installation
doesn't already include them. For the current terminal, run
`export NIX_CONFIG='extra-experimental-features = nix-command flakes'`.

From the `software/` directory, try a simulated bulb without installing a global
Rust toolchain or connecting hardware.

```sh
nix run .#headless -- --state-file none status
```

| Goal | Command |
| --- | --- |
| CLI with Bluetooth, simulator and WebSockets | `nix run .#cli -- --help` |
| CLI development, tests and coverage | `nix develop` |
| Web development | `nix develop .#web` |
| Board development and serial tools | `nix develop .#firmware` |
| Run the checks for this system | `nix flake check -L` |
| Build a release for the ESP32-C3 | [Firmware instructions](firmware.md#production-images) |

The first build downloads tools and crates. Nix reuses them on later builds.
Use `git add` for new source files so Nix sees them. The shells also support
normal iterative Cargo builds, which can fetch crates into your own Cargo cache.
Run `nix flake show` to see available outputs.

## CLI and VPS

```sh
nix build .#cli
./result/bin/bulb --state-file none --json status

# On a VPS, install the simulator and WebSocket CLI without a Bluetooth stack.
nix profile add .#headless
bulb sim-server
```

The hub listens on loopback. On your laptop, use
`ssh -L 9753:127.0.0.1:9753 user@vps` and connect to `ws://127.0.0.1:9753/ws`.
Use `nix run .#headless -- sim-server` for a temporary instance.
The iPhone hub console accepts one command at a time. A reply timeout closes
the connection because a late reply could be mistaken for the next command.
Reconnect and check the state before repeating a change.
`bulb update` installs new firmware on [a bulb that you own](firmware.md#updates-over-bluetooth).
The Nix CLI packages depend on their store closures. Use the downloadable
archives below to run outside Nix.

### Scripting and recovery

A one-shot control command exits successfully when it has a result. With
`--json`, runtime failures return a nonzero exit status and an object with
`ok: false` and `error`. Argument parsing errors go to stderr. The JSON REPL
continues after command errors, so check each line's `ok` field. Opening the
REPL syncs the clock. Use one-shot `status` for a read without sync.
`--json watch` prints a JSON object with `ok`, `state`, `telemetry` and `frame`
on each line. `--json sim-server` reports the bound `http` and `ws` URLs at startup.

With several bulbs, use the full ID printed by `bulb --transport ble devices`.
Names can match more than one device. Omitting the selector chooses by signal
strength and a blank Bluetooth selector fails. After a timeout or a failed
refresh, reconnect and read status before repeating a command such as `toggle`.

A missing simulator state file starts with two virtual bulbs. An empty file,
unsupported format, duplicate ID or unknown pattern stops the command. The
simulator also checks every bulb and preset for sequences outside the allowed
range of one to eight stops. It leaves an invalid file untouched. Keep a copy
for recovery and use `--state-file none` for a fresh in-memory session.

For the local simulator, a blank selector keeps the default bulb. A new name
must fit in 24 UTF-8 bytes so the same selector can find it again. The hub and
Bluetooth client reject blank targets. Omit the selector to use the default.
`sim-server` starts a fresh in-memory hub and rejects a state file path.
To keep edits on disk, use the local simulator with `--state-file`.

The CLI accepts a regular firmware file up to 8 MiB or a directory containing
`app.bin`. It checks the image before opening the owner key or the connection.

## Web controller

```sh
nix develop .#web
cd crates/bulb-web
trunk serve --locked
```

Open [localhost:8080](http://127.0.0.1:8080/). To test a deployable build,
run these commands from the `software/` directory. Set `CHROME` to the browser
executable if `google-chrome` is unavailable on `PATH`.

```sh
nix build .#web --out-link result-web
nix run .#smoke-web -- result-web
```

This tests the finished app in Chrome. The app also connects to a simulated bulb
through a [fake Bluetooth radio](../crates/smoke-web/src/bluetooth.js), so you
need neither a bulb nor an adapter.

Serve the contents of `result-web/` over HTTPS or localhost for Web Bluetooth.

## Web firmware updates

The Nix web build includes the owner updater in `update/`. Trunk alone serves
only the controller. In the deployed controller, open **Bulbs → Update bulb
firmware** to load the separate signing worker. Use a trusted copy of the site
and a trusted local `app.bin`. The [current Bluetooth image](https://stathopulos.github.io/christmas-light/flash/app.bin)
is the same application the USB installer writes. Save it to Files on iPhone
or download it to your computer. A local Nix firmware build also includes
`app.bin`. The image checksum detects corruption but cannot identify the publisher. Web Bluetooth reconnects to the selected device and
does not authenticate the bulb.

[Claim the bulb over USB](firmware.md#updates-over-bluetooth) with the CLI
first. Select the encrypted OpenSSH key from that claim, enter its passphrase
and check the versions before signing. Keep the tab awake through restart and
confirmation. If interrupted, check the installed version after the five-minute
rollback window. A transfer that stopped early must start again.

The smoke test drives the same worker with a synthetic image and test key,
checking the signed writes, interruptions, rollback and lost replies.

## Web installer

[apps/flasher](../apps/flasher/) is a static page that writes the production
firmware to the controller over Web Serial. Build it with the image it installs,
then serve `result-flasher/` over HTTPS or localhost.

```sh
nix build .#flasher --out-link result-flasher
```

The build embeds the complete USB image digest in the installer. The browser
checks it before reading erase addresses, then verifies the flash layout and
application digest. Publish the script and image together. A stale copy of either
can prevent installation. Reload the page if the files do not match. Obtain both
from a trusted build, since a matching digest alone cannot identify the publisher.

The [Pages workflow](../../.github/workflows/pages.yml) serves the controller with
the installer under `flash/` (`nix build .#site`). Before a deploy it verifies
the firmware and tests the finished site in Chrome for Testing. The test
exercises [color, sequence and preset controls](controls.md), then installs the
firmware from the page onto an ESP32-C3 in QEMU. Only successful runs on `main`
can deploy the tested directory. After a deploy, the workflow downloads the
installer's firmware from the live site and compares it with the tested file.
Browser execution happens outside the Nix build sandbox.

## Embed the web tools

Each tool works alone in an `<iframe>`, with no script or styles to add to your
site. Your page must use HTTPS.

Controller:

```html
<iframe
  src="https://stathopulos.github.io/christmas-light/"
  title="Christmas bulb controller"
  allow="bluetooth; loopback-network"
  loading="lazy"
  style="width: 100%; height: 800px; border: 0; border-radius: 16px"
></iframe>
```

Installer:

```html
<iframe
  src="https://stathopulos.github.io/christmas-light/flash/"
  title="Christmas bulb firmware installer"
  allow="serial"
  loading="lazy"
  style="width: 100%; height: 480px; border: 0; border-radius: 16px"
></iframe>
```

The browser blocks Bluetooth and USB in the frame without `allow`.
`loopback-network` is only for connecting to `bulb sim-server`, so you can leave
it out. If your site sends a `Permissions-Policy` header, it must allow the same
features for `https://stathopulos.github.io`.

Embedded tools update with this site. To host your own copy, serve the output of
`nix build .#web` or `nix build .#flasher` from any directory. Neither needs the
other.

## Checks on pull requests

Most workflows skip pull requests that don't touch the files they cover.
`All checks` runs on every pull request to `main`. It
[reads the other workflows' filters](../../.github/workflows/required.yml),
waits for the ones the changes start, and fails if any of them fails, is
cancelled or never starts. A new workflow with a `pull_request` trigger is
included automatically.

After you re-run a failed job, `All checks`
[runs again](../../.github/workflows/required-recheck.yml) by itself. If it is
missing, for example because the pull request used to target another branch,
push a commit or close and reopen the pull request.

## Targeted checks

On x86-64 Linux, the same checks as CI are available individually. For another
platform, use its system name in place of `x86_64-linux`. The last two
commands require x86-64 Linux.

```sh
nix build -L .#checks.x86_64-linux.workspace --out-link result-checks
nix build -L --no-link .#cli .#headless
nix build -L --no-link .#checks.x86_64-linux.web .#web
nix build -L --no-link .#checks.x86_64-linux.pcb
nix build -L --no-link .#checks.x86_64-linux.firmware
nix run -L .#verify-firmware
```

The workspace checks cover formatting, Clippy, rustdoc, doctests, core feature
combinations and the Nextest suite with LLVM coverage. The LCOV report is
in `result-checks/tests/coverage` and uses paths relative to `software/`.
The firmware check does the same for its workspace, with paths relative to
`software/firmware/`. It leaves out the code that only runs on the ESP32-C3.
Both CLI variants run integration tests. In `nix develop`, use
`cargo nextest run --locked --workspace --all-features` for a quick test
cycle. Chrome, Apple builds, the firmware rebuild comparison and physical
board tests are separate from `nix flake check`.

[flake.lock](../flake.lock) pins Nixpkgs, the Rust overlay and Crane.
[rust-toolchain.toml](../rust-toolchain.toml) selects stable Rust and the
WASM and RISC-V targets for both Nix and rustup. Each Cargo workspace has its
own lockfile. Use `nix flake update nixpkgs` for a targeted update and review
the lockfile diff. Keep [Trunk's tool versions](../crates/bulb-web/Trunk.toml)
in sync with `wasm-bindgen` in Cargo.lock and Binaryen in Nixpkgs. Verify a
[clean firmware rebuild](firmware.md#reproduce-a-ci-build) after tool changes.

[Benchmarks](benchmarks.md) cover the firmware's instruction counts and memory,
the size of the web app, and the speed of the CLI.

### Known vulnerabilities

The [Dependency advisories workflow](../../.github/workflows/advisories.yml)
looks up every package in the Cargo and npm lockfiles in the
[OSV database](https://osv.dev/). It runs each Monday and when a lockfile
changes, and fails if a package has a known vulnerability or is unmaintained.
To run the same check from `software/`:

```sh
nix run --inputs-from . nixpkgs#osv-scanner -- scan source --recursive --config osv-scanner.toml .
```

If you can't update or replace the package, add the advisory to
[osv-scanner.toml](../osv-scanner.toml) with the reason it is acceptable.

The web installer's npm packages are pinned in [nix/flasher](../nix/flasher/).
After changing a version in `package.json`, run
`npm install --package-lock-only` in that directory.

GitHub pauses this workflow after 60 days without activity in the repository.
`All checks` then fails on pull requests that change a lockfile. Turn the workflow
back on with `gh workflow enable advisories.yml`, then close and reopen the
pull request.

### Property tests

Each `properties` test checks a rule against random input, such as "every
command survives the wire" or "firmware and simulator stay in step". They run
with the other tests. After changing the protocol or state machine, try more
cases with `PROPTEST_CASES=5000 cargo nextest run --workspace` here and in
`firmware/`.

[bulb-testkit](../crates/bulb-testkit/src/lib.rs) generates the shared types
for both workspaces. Start there when adding a command, field or mode. The
Swift copy is in
[ProtocolPropertyTests.swift](../apps/ios/Tests/BulbKitTests/ProtocolPropertyTests.swift).
[ViewModelPropertyTests.swift](../apps/ios/Tests/BulbKitTests/ViewModelPropertyTests.swift)
checks that what the iPhone app shows after a tap is what the bulb then does.
For more cases there, use `BULB_TEST_CASES=2000 swift test --package-path apps/ios`.

A failure prints the smallest input it can find and saves its seed in a
`.regressions` file beside the test. Later runs replay it. Fix the bug or the
rule, then delete the file or commit it to keep that case.

### Format fixtures

The `formats` tests read what [earlier versions](../crates/bulb-testkit/fixtures/README.md)
sent and saved. If one fails, a change would break an installed app or erase
the settings of a bulb. The fixture is right, so don't edit it.

### Mutation tests

Coverage shows which lines ran, not whether a test would notice if they were
wrong. [cargo-mutants](https://mutants.rs/) breaks the code in small ways, such
as `<` for `<=`, and lists the breaks that pass every test. Run it on a file
from `nix develop`, starting in `software/`. The first command covers the shared
crates and the second the firmware.

```sh
cargo mutants --jobs 4 --file crates/bulb-core/src/sim.rs
(cd firmware && cargo mutants --in-place --file bulb-fw-core/src/power.rs)
```

`--in-place` edits your checkout and restores it afterwards. The firmware needs
it because it uses crates outside its workspace. Commit first, and look at
`git diff` if you interrupt it. The list is in `mutants.out/missed.txt`. Both
workspaces have their settings in `.cargo/mutants.toml`.

Many survivors are harmless. The two versions may do the same thing, or differ
by a rounding step or the wording of a message. Ask what a person would notice.
If the answer is a dark bulb, a drained battery or lost settings, add a test
that fails on the break. Prefer a rule that covers many breaks to one case each.
The `behavior.rs` tests started this way.

On a pull request, the [mutation tests](../../.github/workflows/mutants.yml) try
only the changed lines and stop after eight minutes. They point out survivors in
the diff and never fail.

#### Color and pattern audit (#50)

The [render tests](../crates/bulb-core/tests/pattern_color/) check what changes
on the grid and in the mixed light. For example, a single red palette isolates
brightness. Averaging opposite sides measures shared flicker, while subtracting
them reveals local motion. Compare changes over 60 ms for flicker and 200 ms
for gusts. Count peaks over minutes of simulated time so the tests can tolerate
different noise samples. These are software proxies for appearance.

Focused host runs with cargo-mutants 27.1.0 against the sources at `14a8a9f`
and the revised tests included mutations normally filtered out by CI.

| Source | Total | Caught | Missed | Timeout | Unviable |
| --- | ---: | ---: | ---: | ---: | ---: |
| color.rs | 404 | 382 | 12 | 0 | 10 |
| pattern.rs | 473 | 441 | 22 | 10 | 0 |

From `software/`, run once per file. Use `-C --tests` in place of
`-C --test=pattern_color` for `color.rs`.

```sh
CARGO_BUILD_JOBS=1 CARGO_PROFILE_MUTANTS_INCREMENTAL=true cargo mutants \
  --no-config --profile mutants --jobs 3 --timeout 12 -p bulb-core \
  -C --config=profile.mutants.package.bulb-core.opt-level=0 \
  -C --lib -C --test=pattern_color -f crates/bulb-core/src/pattern.rs
```

- All 12 color misses preserve output at tied channels, clamp boundaries or
  disjoint hex nibbles. Eight non-const defaults and two overflows failed to compile.
- Eight pattern misses preserve output at the power and fade guards, Twinkle
  endpoint, Rainbow hue wrap, Christmas fade boundaries and sequence bounds.
  Five more exchange XOR for OR on disjoint seed bits.
- Nine changes can alter individual frames. Five change hash mixing, one reverses
  Fire noise and three change Twinkle offsets or rolls. They passed the checks for
  cadence, contrast and coordination. Exact random samples are deliberately free
  to vary. No hardware visibility threshold was measured.
- All ten timeouts changed a loop increment to multiplication by one.

## Native builds

With [rustup](https://rustup.rs/) and a native compiler installed, run
`cargo build --locked --release -p bulb-cli`. Linux Bluetooth builds need
`libdbus-1-dev` and `pkg-config` on Ubuntu. Add `--no-default-features` for
a simulator and WebSocket build without D-Bus. On Windows use a Visual Studio
developer shell with MSVC C++ tools and a Windows SDK, then run
`target\release\bulb.exe`. WSL2 is the Linux option.

The [native CLI jobs](../../.github/workflows/ci.yml) use the same Rust release,
remap build paths, smoke-test the executable and normalize archive metadata.
Changes to the host SDK or linker can affect these builds. The byte comparison
applies to [firmware](firmware.md#production-images).

For iOS use an Apple silicon Mac with Xcode and rustup outside the Nix shell.
Run `rustup target add aarch64-apple-ios aarch64-apple-ios-sim`. CI uses
macOS 26 and Xcode 26.6. `cargo xtask ios` builds the XCFramework and
`cargo xtask check-ios` also runs Swift tests on macOS and builds the simulator app.
Those tests connect the app to a simulated bulb through a
[fake Bluetooth radio](../apps/ios/Tests/BulbKitTests/FakeBluetooth.swift), so they
need neither an iPhone nor a bulb.

To run the full BulbKitTests suite on iOS, choose an available iPhone simulator
and replace `SIMULATOR_UDID` with its identifier.

```sh
xcrun simctl list devices available
apps/ios/test-simulator.sh SIMULATOR_UDID
```

The script rebuilds the XCFramework, runs the Swift package tests with the
iOS Simulator Rust library and removes its temporary DerivedData on exit.
It uses the fake radio. Check Bluetooth permissions, discovery and transfers
with a real iPhone and bulb using the [physical iPhone checklist](iphone-check.md).

For an opt-in UI smoke test, run these commands from `software` with an
English-language iPhone simulator. Replace `SIMULATOR_UDID` as above.

```sh
cargo xtask ios
xcodebuild test -project apps/ios/ChristmasBulb.xcodeproj \
    -scheme ChristmasBulbUITests \
    -destination 'platform=iOS Simulator,id=SIMULATOR_UDID' \
    -parallel-testing-enabled NO
```

XCUITest launches the app, sets different sleep timers on Porch Left and
Tree Top, revisits both bulbs to check their selections, then cycles power
on Tree Top. A second test disables Bluetooth wake on Porch Left, cancels
and then confirms turning off Button wake, reopens Timer to verify both
are off, and restores Button wake without changing the selected timer.
Each launch creates two fresh local Rust virtual bulbs. No Bluetooth
device or simulator hub is required.

### Download builds

Open the successful [CI](https://github.com/stathopulos/christmas-light/actions/workflows/ci.yml),
[GitHub Pages](https://github.com/stathopulos/christmas-light/actions/workflows/pages.yml)
or [Firmware](https://github.com/stathopulos/christmas-light/actions/workflows/firmware.yml)
run for the commit you want. Sign in to GitHub and scroll to **Artifacts**.
Workflows run for relevant changes and can also be started manually.
Downloads expire after 14 days. To identify firmware later, use its
[build ID](firmware.md#find-the-commit-behind-a-build).

| Artifact | Contents |
| --- | --- |
| `bulb-linux-x86_64.tar.gz` | Release CLI for x86-64 Linux, built on Ubuntu 24.04 |
| `bulb-macos-arm64.tar.gz` | Release CLI for Apple silicon Macs |
| `coverage.lcov` | Rust workspace coverage from the Linux test run |
| `firmware-coverage.lcov` | Firmware job. Coverage of the firmware logic, board simulator and test tool |
| `bulb-web` | GitHub Pages job. Web controller, with the installer and its firmware in `flash`. Serve over HTTPS or localhost |
| `bulb-fw-esp32c3` | Firmware job. Production ELF, app and merged images, bootloader, partition table, build info, checksums and test reports |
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
