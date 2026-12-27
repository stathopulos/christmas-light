# Color and custom patterns

<img src="../img/color-editor.png" width="71%" alt="Peach selected in the web palette"> <img src="../img/sequence-editor.png" width="25%" alt="The iPhone sequencer with step one selected and step two playing">

## Set a color

Use **Color** for the palette, HSV or exact RGBW values. Selecting a white swatch keeps the palette open. Switch to **White** to adjust the temperature. The white channel adds light from a separate LED die. Moving its slider leaves red, green and blue alone.

The hue control compensates for the strong green die in warm mixes. At full saturation and value, 30° sends red 255 and green 30. **RGBW** accepts six or eight hex digits. The last pair sets the white channel and defaults to zero. The brightness slider and current limit still apply to the whole bulb.

Choose **Primary** or **Accent** to edit a pattern color. **Reset** restores that pattern’s defaults. Holiday holds red and green across all nine LEDs. Increasing **Fade sharpness** shortens the dip between them. The new Holiday timing needs [updated firmware](firmware.md#production-images). Previously saved presets retain their stored colors.

**Newer pattern** means that the bulb plays something this version of the app doesn't know. Brightness, power, the timer and presets still work, and the pattern stays until you choose another one. Update the app to see and adjust it.

## Build a loop

1. Open **Custom → Sequence** and tap a numbered step. Its outline marks the step you’re editing. The small bar follows playback in the app preview. The physical bulb runs on its own clock.
2. Pick a color and duration. **Duplicate** copies both into the next slot. Use the arrows to move a step or **Add step** to append one, up to eight.
3. **Match all lengths** copies the selected duration to the whole loop. **Rest** sets a step to black. Use **Snap** for a silent interval or **Fade** to fade out and back in. A 0.5-second step at 1× gives 120 beats per minute.
4. Edits play immediately. **Stop** turns off the light and keeps the sequence. **Play** turns it back on. Use **Presets → Save current** and choose a slot to store the loop on the bulb.

For **Paint LEDs**, pick a brush, then tap a cell or fill the grid. Tap the bulb preview to inspect the nine LEDs. Colors from adjacent cells blend in the shell.

## Choose how the bulb wakes

Open **Sleep timer** to change **Button wake** or **Bluetooth wake**. With the default 30-second interval, the sleeping bulb is discoverable for five seconds after each 30-second wait. Shorter waits make reconnecting faster. Longer waits save battery. The bulb keeps an interval set in the [console](protocol.md#sleep-settings) until you select another one, up to a ten-minute wait.

Turning off Bluetooth wake hides a sleeping bulb from apps. Leave button wake on to wake it with a press. If both are off, plan to use a daily schedule or the USB console. Allow up to ten minutes for USB to appear. Changing sleep settings restarts a running timer. A bulb switched off with the power button uses its own [standby timing](firmware.md#6-sleep-policy-and-sw1-io9).

## Try it from the CLI

The same [commands](protocol.md#3-shared-text-command-interface) work in the controller console without the leading `bulb`.

```sh
bulb color hsv 30 255 255
bulb color "#ff1e0020"
bulb custom sequence snap 500 blush sky lavender black
bulb custom sequence fade 1000 peach@400 seafoam sky@1600
```
