# Rechargable RGB Christmas Bulb

[![CI](https://github.com/stathopulos/christmas-light/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/stathopulos/christmas-light/actions/workflows/ci.yml?query=branch%3Amain)
[![Firmware](https://github.com/stathopulos/christmas-light/actions/workflows/firmware.yml/badge.svg?branch=main)](https://github.com/stathopulos/christmas-light/actions/workflows/firmware.yml?query=branch%3Amain)
[![GitHub Pages](https://github.com/stathopulos/christmas-light/actions/workflows/pages.yml/badge.svg?branch=main)](https://github.com/stathopulos/christmas-light/actions/workflows/pages.yml?query=branch%3Amain)

> [!NOTE]
> Rev A software has been tested on hardware. See the [software stability checklist](software/docs/stability.md) for remaining battery, phone and update checks.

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

## Control

<img src="software/img/bulb-web.png" alt="Aurora pattern and live preview in the web controller" width="74%"> <img src="software/img/bulb-ios.png" alt="Warm white controls on iPhone" width="21%">

Try the [web controller](https://stathopulos.github.io/christmas-light/) (simulated bulbs or Web Bluetooth), or run it locally. Run the commands below from [`software/`](software/):

```sh
nix develop .#web
cd crates/bulb-web && trunk serve --locked
```

CLI demo
```sh
nix run .#headless -- --state-file none status
```

See [software/docs/builds.md](software/docs/builds.md) for setup, downloads, iPhone builds, and [embedding the web tools](software/docs/builds.md#embed-the-web-tools) in another site.

## Install firmware

Plug the controller into a computer over USB-C and open the [web installer](https://stathopulos.github.io/christmas-light/flash/) in Chrome or Edge.

Once you’ve [claimed the bulb over USB](software/docs/firmware.md#updates-over-bluetooth),
you can [download app.bin](https://stathopulos.github.io/christmas-light/flash/app.bin)
and install it with the [Bluetooth updater](https://stathopulos.github.io/christmas-light/update/)
or the iPhone app. Use the encrypted key from the claim and keep the device nearby until the bulb restarts and confirms the update.

## Build and test firmware

Build and test the ESP32-C3 firmware on Linux(x86-64) with [Nix](software/docs/builds.md#quick-start) (no board required). Run these from [`software/`](software/):

```sh
nix build --no-update-lock-file .#firmware
nix build --no-link --rebuild .#firmware
nix run .#verify-firmware
```

See [software/docs/firmware.md](software/docs/firmware.md#production-images) for detailed build, flash, and testing instructions.
