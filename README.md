# Rechargeable RGB Christmas Bulb
> [!NOTE]
> The hardware is a work in progress. You can try the web and iOS controllers with simulated bulbs.

These replacement boards give the *Home Depot 3ft LED Bulb* programmable RGBW LEDs, rechargeable Li-ion batteries and Bluetooth control.


| Front | Back |
| ----- | ----- |
| ![3d render of the front of the Controller PCB](img/controller-front.png) | ![3d render of the back of the Contoller PCB](img/controller-back.png)|
| ![3d render of the front of the LED PCB](img/leds-front.png) | ![3d render of the back of the LED PCB](img/leds-back.png)|

## Control a bulb

<img src="img/bulb-web.png" alt="Aurora pattern and live preview in the web controller" width="74%"> <img src="img/bulb-ios.png" alt="Warm white controls on iPhone" width="21%">

Choose the bulb name to switch simulators, connect over Bluetooth or join a simulator hub. Tap the preview to see the nine LEDs in board order. Browsing **White**, **Color**, **Patterns** and **Custom** leaves the light alone until you change a setting or press **Play**.

Use **Presets → Save current** to store a look in one of eight slots. **Timer** includes a sleep countdown, fade and daily schedule. Open settings next to the power button to rename or identify a bulb, check its battery or run a command.

Try the [hosted web controller](https://stathopulos.github.io/christmas-light/) with simulated bulbs or Web Bluetooth. To run it locally, enter `nix develop .#web`, then run `cd crates/bulb-web && trunk serve --locked` and open [localhost:8080](http://127.0.0.1:8080/).

For a quick CLI demo on a laptop or VPS, run `nix run .#headless -- --state-file none status`. See [builds and downloads](docs/builds.md) for Nix setup, native CLI builds and iPhone setup.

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

## Build and test firmware

Build and test the ESP32-C3 images on x86-64 Linux with [Nix](docs/builds.md#quick-start).
No board is required.

```sh
nix build --no-update-lock-file .#firmware
nix build --no-link --rebuild .#firmware
nix run .#verify-firmware
```

See [firmware images and flashing](docs/firmware.md#production-images) for
artifact verification, local development and physical board tests.
