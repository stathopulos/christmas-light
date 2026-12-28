# Physical iPhone checklist

After simulator tests, use a [signed build](builds.md#run-on-your-iphone-with-xcode)
and one charged, awake, lit bulb on confirmed firmware. Disconnect other clients.
Start outside any scheduled transition with no active countdown. Sleep edits restart
a running timer. Leave the schedule alone.

- [ ] **Connect and control.** Tap the bulb name at the top → **Find Bluetooth bulbs**.
  Allow Bluetooth if prompted. If blocked, look for **Bluetooth permission denied**
  or **Bluetooth is powered off**, enable access or the radio in iPhone Settings
  and scan again. Pick the **Bluetooth** row (usually shows dBm). Wait for
  **Bluetooth** in the header and a battery reading. Note **Brightness**, move
  it, check the actual LEDs and put it back.
- [ ] **Leave and return.** Go Home briefly, then reopen the app. Check control
  again. If the link dropped, expect **Disconnected** with controls unavailable,
  then tap **Reconnect Bluetooth** and verify fresh state. For a repeatable drop,
  switch Bluetooth off and back on in Settings while connected. Firmware transfers
  have separate [background cancellation checks](board-test.md#repeat-step-94-on-iphone-and-in-a-browser).
- [ ] **Change and read back.** Open the moon shortcut (**Timer**) → **Sleep timer**.
  Record **Button wake**, **Bluetooth wake** and **Fade out**. If the original
  interval isn't selectable, skip the edit and standby checks.
  Otherwise set **Bluetooth wake** to **1 minute** (use **30 sec (default)** if
  already at one minute), then flip **Button wake**. Wait for each change to settle.
  Close the sheet. Tap the bulb name → **Disconnect Bluetooth**. Expect **Simulator**. Find and
  select the bulb again and verify both values in **Sleep timer**.
- [ ] **Catch a standby window.** With **Bluetooth wake** at **30 sec (default)**,
  enable **Button wake**. Unplug USB. Tap **Sleep now**, close the sheet and wait
  through the fade for **Sleeping**. Disconnect explicitly. Wait 10 s
  (standby starts after 5 s idle). Start timing, scan and select the same bulb,
  even if already listed. Stay in front through a full **30 s sleep + 5 s window**.
  Keep production timings unchanged. Record seconds to usable **Bluetooth** and
  any missed windows. Expect dark LEDs until you tap **Sleeping** → **Wake bulb**.
- [ ] **Restore even after a failure.** If needed, briefly press the bulb button
  with button wake enabled and reconnect. Wake the bulb, restore the recorded
  settings and brightness. Confirm **Turn Off** only if both wake methods
  were originally off. Disconnect and reconnect to check, then disconnect.

## Separate GATT check

- [ ] Use the [pinned Diagnostics upgrade](board-test.md#pinned-diagnostics-upgrade)
  only with a suitable test bulb already on the earlier build and an iPhone that
  has never seen its newer table. Check app control and disconnect before the
  upgrade. In the same iPhone BLE inspector, verify Update present and Diagnostics
  absent on 0.1.0, then disconnect. After the computer installs and confirms
  0.1.1, reconnect to the same identifier without clearing caches, forgetting
  the device or cycling Bluetooth. Read the new Diagnostics characteristic
  (`c1050007…`, normally `01 00 00` with no crash). Disconnect the inspector
  and recheck app control. A same-table reinstall or working brightness alone
  leaves rediscovery **untested**.

Report one line per check. Keep identifiers local and omit keys and passphrases.

`iPhone model / iOS | app commit | firmware build ID(s) | check PASS/FAIL/SKIP | steps, elapsed seconds, expected vs actual or exact error | restored?`

For upgrades include slots, confirmation outcome and before/after UUID and read results.
