import Foundation
import XCTest
@testable import BulbKit

final class BulbKitTests: XCTestCase {
    // MARK: - Protocol UUIDs & Hardware Geometry

    func testUUIDsMatchProtocolSpec() {
        XCTAssertEqual(BulbCoreBridge.serviceUUID, "c1050001-b01b-4c48-9a54-786d61730001")
        XCTAssertEqual(BulbCoreBridge.commandUUID, "c1050002-b01b-4c48-9a54-786d61730001")
        XCTAssertEqual(BulbCoreBridge.stateUUID, "c1050003-b01b-4c48-9a54-786d61730001")
        XCTAssertEqual(BulbCoreBridge.telemetryUUID, "c1050004-b01b-4c48-9a54-786d61730001")
        XCTAssertEqual(BulbCoreBridge.frameUUID, "c1050005-b01b-4c48-9a54-786d61730001")
    }

    func testSerpentineLedGeometryMatchesRevAPcb() {
        XCTAssertEqual(BulbHardware.ledCoords.count, 9)
        XCTAssertEqual(BulbHardware.xyToIndex(x: 2, y: 2), 0) // LED9
        XCTAssertEqual(BulbHardware.xyToIndex(x: 1, y: 1), 4) // LED5 center
        XCTAssertEqual(BulbHardware.xyToIndex(x: 0, y: 0), 8) // LED1
        XCTAssertNil(BulbHardware.xyToIndex(x: 3, y: 0))

        XCTAssertEqual(BulbHardware.indexToDesignator(0), "LED9")
        XCTAssertEqual(BulbHardware.indexToDesignator(4), "LED5")
        XCTAssertEqual(BulbHardware.indexToDesignator(8), "LED1")

        // Bijection across all 9 grid positions
        var seen = Set<Int>()
        for y in 0..<3 {
            for x in 0..<3 {
                let idx = try! XCTUnwrap(BulbHardware.xyToIndex(x: x, y: y))
                seen.insert(idx)
                let back = try! XCTUnwrap(BulbHardware.indexToXY(idx))
                XCTAssertEqual(back.x, x)
                XCTAssertEqual(back.y, y)
            }
        }
        XCTAssertEqual(seen.count, 9)
    }

    // MARK: - Binary BLE GATT Encode / Write / Decode Roundtrips

    func testGattRoundtripAcrossCommandsStateAndTelemetry() throws {
        let bulb = RustVirtualBulb(name: "Mantel")

        // 1. SetName + SetBrightness + SetSolidColor
        let customColor = Rgbw(r: 220, g: 48, b: 14, w: 60)
        for cmd: BulbCommand in [
            .setName(name: "Porch Star"),
            .setBrightness(brightness: 185),
            .setSolidColor(color: customColor),
            .setPowerLimit(limitMa: 280),
            .setBatteryCapacity(capacityMah: 6000),
            .syncClock(localMinuteOfDay: 19 * 60 + 30, unixSecs: 1_766_174_400),
        ] {
            let gatt = try BulbCoreBridge.encodeCommand(cmd)
            XCTAssertFalse(gatt.isEmpty)
            XCTAssertEqual(gatt[0], 0x01, "Protocol version byte must be 0x01")
            try bulb.writeGatt(gatt)
        }

        let stateBytes = try bulb.readStateGatt()
        let decodedState = try BulbCoreBridge.decodeState(stateBytes)
        XCTAssertEqual(decodedState.name, "Porch Star")
        XCTAssertEqual(decodedState.brightness, 185)
        XCTAssertEqual(decodedState.mode, .solid(color: customColor))
        XCTAssertEqual(decodedState.powerLimitMa, 280)
        XCTAssertEqual(decodedState.batteryCapacityMah, 6000)
        XCTAssertTrue(decodedState.power)

        let telBytes = try bulb.readTelemetryGatt()
        XCTAssertEqual(telBytes.count, 27, "Telemetry GATT packet is exactly 27 bytes per protocol.md")
        let decodedTel = try BulbCoreBridge.decodeTelemetry(telBytes)
        XCTAssertNil(decodedTel.fullInMins)
        XCTAssertEqual(decodedTel.batteryTime.label, "Estimated runtime")
        var sleeping = telBytes
        sleeping[4] |= 2
        sleeping[7] = 255
        sleeping[8] = 255
        let legacy = try BulbCoreBridge.decodeTelemetry(sleeping.prefix(23))
        XCTAssertEqual(legacy.batteryTime.value, "—")
        sleeping[4] |= 8
        let standby = try BulbCoreBridge.decodeTelemetry(sleeping)
        XCTAssertEqual(standby.batteryTime.label, "Standby after disconnect")
        let constructed = DeviceTelemetry(estimatedRuntimeMins: .max, standbyRuntime: true)
        XCTAssertEqual(constructed.batteryTime.label, standby.batteryTime.label)
        XCTAssertEqual(constructed.batteryTime.value, standby.batteryTime.value)
        XCTAssertEqual(standby.batteryTime.value, "45+ days")
        for (minutes, expected) in [(65534, "45+ days"), (64800, "45+ days"), (64799, "~45 days")] {
            sleeping[7] = UInt8(truncatingIfNeeded: minutes)
            sleeping[8] = UInt8(minutes >> 8)
            XCTAssertEqual(try BulbCoreBridge.decodeTelemetry(sleeping).batteryTime.value, expected)
        }
        bulb.setCharging(true)
        let charging = try BulbCoreBridge.decodeTelemetry(try bulb.readTelemetryGatt())
        XCTAssertEqual(charging.chargeMa, 1500)
        XCTAssertEqual(charging.batteryTime.label, "Time to full")
        // Firmware from before the charging fields sends 23 bytes.
        let older = try BulbCoreBridge.decodeTelemetry(try bulb.readTelemetryGatt().prefix(23))
        XCTAssertEqual(older.batteryTime.value, "—")
        bulb.setCharging(false)
        XCTAssertTrue(decodedTel.clockSynced)
        XCTAssertEqual(decodedTel.localMinuteOfDay, 19 * 60 + 30)
        XCTAssertEqual(decodedTel.hwRev, 1)
        XCTAssertGreaterThan(decodedTel.batteryMv, 3500)

        // 2. Builtin Pattern roundtrip
        let auroraParams = BulbCoreBridge.defaultPatternParams(for: .aurora)
        try bulb.writeGatt(try BulbCoreBridge.encodeCommand(.setBuiltinPattern(pattern: .aurora, params: auroraParams)))
        let auroraState = try BulbCoreBridge.decodeState(try bulb.readStateGatt())
        XCTAssertEqual(auroraState.mode, .builtin(pattern: .aurora, params: auroraParams))

        // 3. Custom Sequence roundtrip
        let seq = CustomPattern.sequence(
            stops: [
                CustomStop(color: Rgbw(r: 255, g: 0, b: 0, w: 0), durationDs: 12),
                CustomStop(color: Rgbw(r: 0, g: 255, b: 40, w: 0), durationDs: 18),
            ],
            len: 2,
            transition: .ripple,
            speed: 160
        )
        try bulb.writeGatt(try BulbCoreBridge.encodeCommand(.setCustomPattern(custom: seq)))
        let seqState = try BulbCoreBridge.decodeState(try bulb.readStateGatt())
        if case let .custom(.sequence(stops, len, transition, speed)) = seqState.mode {
            XCTAssertEqual(len, 2)
            XCTAssertEqual(transition, .ripple)
            XCTAssertEqual(speed, 160)
            XCTAssertEqual(stops[0].color, Rgbw(r: 255, g: 0, b: 0, w: 0))
            XCTAssertEqual(stops[1].durationDs, 18)
        } else {
            XCTFail("Expected CustomPattern.sequence, got \(seqState.mode)")
        }

        // 4. Custom Paint3x3 roundtrip
        var grid = Array(repeating: Rgbw.black, count: BulbHardware.ledCount)
        grid[4] = Rgbw(r: 255, g: 200, b: 20, w: 80) // LED5 center
        grid[8] = Rgbw(r: 20, g: 120, b: 255, w: 0)  // LED1 top-left
        let paint = CustomPattern.paint3x3(leds: grid, motion: .rotate, speed: 140)
        try bulb.writeGatt(try BulbCoreBridge.encodeCommand(.setCustomPattern(custom: paint)))
        let paintState = try BulbCoreBridge.decodeState(try bulb.readStateGatt())
        XCTAssertEqual(paintState.mode, .custom(custom: paint))

        // 5. SleepConfig + Presets + Power Off
        let sleepCfg = SleepConfig(
            timerMins: 45,
            fadeOutSecs: 20,
            schedule: DailySchedule(enabled: true, onMinute: 17 * 60, offMinute: 22 * 60 + 30),
            lowBatteryMv: 3250,
            wakeOnButton: true,
            bleWakeIntervalSecs: 60
        )
        try bulb.writeGatt(try BulbCoreBridge.encodeCommand(.setSleepConfig(sleep: sleepCfg)))
        let sleepState = try BulbCoreBridge.decodeState(try bulb.readStateGatt())
        XCTAssertEqual(sleepState.sleep, sleepCfg)

        try bulb.writeGatt(try BulbCoreBridge.encodeCommand(.savePreset(slot: 6)))
        let presets = try bulb.presets()
        XCTAssertEqual(presets.count, 8)
        XCTAssertTrue(presets[6].occupied)
        XCTAssertEqual(presets[6].mode, .custom(custom: paint))

        try bulb.writeGatt(try BulbCoreBridge.encodeCommand(.setPower(on: false)))
        XCTAssertFalse(try BulbCoreBridge.decodeState(try bulb.readStateGatt()).power)
    }

    // MARK: - 60fps Frame Rendering & Color Utilities

    func testRenderFrameForSolidFireAuroraAndPaint3x3() throws {
        // Solid Warm White
        let solidState = BulbState(power: true, brightness: 255, mode: .solid(color: .warmWhite))
        let solidFrame = try BulbCoreBridge.renderFrame(state: solidState, timeMs: 1000)
        XCTAssertEqual(solidFrame.count, 9)
        XCTAssertTrue(solidFrame.allSatisfy { $0.w > 0 })

        // Fire animates over time & produces non-zero warm colors
        let fireState = BulbState(
            power: true,
            brightness: 240,
            mode: .builtin(pattern: .fire, params: BulbCoreBridge.defaultPatternParams(for: .fire))
        )
        let fireT0 = try BulbCoreBridge.renderFrame(state: fireState, timeMs: 0)
        let fireT1 = try BulbCoreBridge.renderFrame(state: fireState, timeMs: 750)
        XCTAssertEqual(fireT0.count, 9)
        XCTAssertTrue(fireT0.contains(where: { $0.r > 0 }))
        XCTAssertNotEqual(fireT0, fireT1)

        // Aurora animates smoothly across 9 pixels
        let auroraState = BulbState(
            power: true,
            brightness: 230,
            mode: .builtin(pattern: .aurora, params: BulbCoreBridge.defaultPatternParams(for: .aurora))
        )
        let auroraT0 = try BulbCoreBridge.renderFrame(state: auroraState, timeMs: 100)
        let auroraT1 = try BulbCoreBridge.renderFrame(state: auroraState, timeMs: 1800)
        XCTAssertEqual(auroraT0.count, 9)
        XCTAssertTrue(auroraT0.contains(where: { $0.g > 0 || $0.b > 0 }))
        XCTAssertNotEqual(auroraT0, auroraT1)

        // Custom Paint3x3 Static preserves center LED lit & outer black
        var leds = Array(repeating: Rgbw.black, count: 9)
        leds[BulbHardware.centerLedIndex] = Rgbw(r: 255, g: 40, b: 10, w: 0)
        let paintState = BulbState(
            power: true,
            brightness: 255,
            mode: .custom(custom: .paint3x3(leds: leds, motion: .static, speed: 128))
        )
        let paintFrame = try BulbCoreBridge.renderFrame(state: paintState, timeMs: 500)
        XCTAssertEqual(paintFrame.count, 9)
        XCTAssertGreaterThan(paintFrame[BulbHardware.centerLedIndex].r, 0)
        XCTAssertEqual(paintFrame[0], .black)

        // Color utilities from Rust
        let swatches = BulbCoreBridge.paletteSwatches()
        XCTAssertEqual(swatches[17], Rgbw(r: 60, g: 0, b: 156, w: 162))

        let warmK = BulbCoreBridge.kelvinToRgbw(2000)
        let coolK = BulbCoreBridge.kelvinToRgbw(6200)
        XCTAssertGreaterThan(warmK.r, coolK.r)
        XCTAssertGreaterThan(coolK.b, warmK.b)

        let preview = BulbCoreBridge.rgbwToPreviewColor(.warmWhite)
        XCTAssertGreaterThan(preview.r, 0.9)
        XCTAssertGreaterThan(preview.g, 0.7)

        let gatt = BulbCoreBridge.parseTextCommandToGatt("pattern fire", state: solidState)
        XCTAssertNotNil(gatt)
        XCTAssertEqual(gatt?.first, 0x01)
    }

    // MARK: - Shared Text Command Engine via Rust FFI

    func testExecTextCommandDecodesSuccessAndErrorResults() throws {
        let bulb = RustVirtualBulb(name: "Test Bulb")

        // Valid command decodes full TextResult (state, telemetry, frame, gatt_hex)
        let fireRes = try bulb.execTextCommand("pattern fire speed=180 intensity=220")
        XCTAssertTrue(fireRes.ok)
        XCTAssertNotNil(fireRes.gattHex)
        XCTAssertEqual(fireRes.frame.count, BulbHardware.ledCount)
        if case let .builtin(pattern, params) = fireRes.state.mode {
            XCTAssertEqual(pattern, .fire)
            XCTAssertEqual(params.speed, 180)
            XCTAssertEqual(params.intensity, 220)
        } else {
            XCTFail("Expected builtin fire pattern")
        }

        // Invalid command decodes ok == false without throwing
        let badRes = try bulb.execTextCommand("definitely-not-a-valid-command")
        XCTAssertFalse(badRes.ok)
        XCTAssertFalse(badRes.message.isEmpty)
    }

    // MARK: - BulbViewModel State Transitions

    @MainActor
    func testSimulatorWakeChoicesAndConfirmation() async throws {
        let vm = BulbViewModel(startBackgroundTick: false)
        let bulb = try XCTUnwrap(vm.simTransport.bulb())
        XCTAssertEqual(TimerView.intervals, [5, 30, 60, 300, 600, 0])
        XCTAssertEqual(TimerView.intervalTitle(65), "65 seconds")
        XCTAssertEqual(TimerView.intervalTitle(900), "10 min (capped)")
        var expected = SleepConfig(timerMins: 15, schedule: DailySchedule(enabled: true),
                                   lowBatteryMv: 3300, bleWakeIntervalSecs: 900)
        await vm.sendCommandNow(.setSleepConfig(sleep: expected))
        XCTAssertNil(vm.requestWakeEdit(.button(false)))
        expected.wakeOnButton = false
        XCTAssertEqual(vm.state.sleep, expected)
        XCTAssertNil(vm.requestWakeEdit(.button(true)))
        expected.wakeOnButton = true
        for seconds in TimerView.intervals {
            XCTAssertNil(vm.requestWakeEdit(.bluetooth(seconds)))
            expected.bleWakeIntervalSecs = seconds
            XCTAssertEqual(vm.state.sleep, expected)
        }
        let request = try XCTUnwrap(vm.requestWakeEdit(.button(false)))
        XCTAssertNil(vm.requestWakeEdit(.bluetooth(30)))
        vm.confirmWakeEdit(request)
        expected.bleWakeIntervalSecs = 30
        expected.wakeOnButton = false
        XCTAssertEqual(vm.state.sleep, expected)
        let deadline = ContinuousClock.now + .seconds(2)
        while try bulb.state().sleep != expected, ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(5))
        }
        XCTAssertEqual(try bulb.state().sleep, expected)

        let stale = try XCTUnwrap(vm.requestWakeEdit(.bluetooth(0)))
        vm.selectSimDevice("sim-2")
        let other = vm.state.sleep
        vm.confirmWakeEdit(stale)
        XCTAssertEqual(vm.state.sleep, other)
        vm.selectSimDevice("sim-1")
        vm.confirmWakeEdit(stale)
        XCTAssertEqual(vm.state.sleep, expected)
    }

    @MainActor
    func testSleepConsoleIncludesPendingSliderEdit() async throws {
        let vm = BulbViewModel(startBackgroundTick: false)
        vm.debounceNanoseconds = 10_000_000_000
        vm.setFadeOutSecs(45)
        let result = await vm.runTextCommand("sleep blewake off")
        XCTAssertTrue(result.ok)
        XCTAssertEqual(result.state.sleep.fadeOutSecs, 45)
        XCTAssertEqual(result.state.sleep.bleWakeIntervalSecs, 0)
        XCTAssertEqual(vm.state.sleep, result.state.sleep)
    }

    @MainActor
    func testViewModelStateTransitionsAndTextConsole() async throws {
        let vm = BulbViewModel(startBackgroundTick: false)

        // Default active virtual bulb is sim-1 ("Porch Left")
        XCTAssertEqual(vm.activeTransportKind, .simulator)
        XCTAssertEqual(vm.activeDeviceId, "sim-1")
        XCTAssertEqual(vm.state.name, "Porch Left")
        XCTAssertEqual(vm.simDevices.count, 2)
        XCTAssertEqual(vm.presets.count, 8)

        // Direct command dispatch updates state through real GATT
        await vm.sendCommandNow(.setBrightness(brightness: 150))
        XCTAssertEqual(vm.state.brightness, 150)

        await vm.sendCommandNow(.setBuiltinPattern(
            pattern: .christmas,
            params: BulbCoreBridge.defaultPatternParams(for: .christmas)
        ))
        XCTAssertEqual(vm.activeBuiltinPattern, .christmas)

        // Render 60fps frame directly from ViewModel
        let frame = vm.renderFrame(at: Date())
        XCTAssertEqual(frame.count, 9)
        XCTAssertTrue(frame.contains(where: { $0.r > 0 || $0.g > 0 }))

        // Text command console updates ViewModel state & records history with GATT hex
        let res = await vm.runTextCommand("color #12ab34")
        XCTAssertTrue(res.ok)
        XCTAssertNotNil(res.gattHex)
        XCTAssertEqual(vm.state.mode, .solid(color: Rgbw(r: 0x12, g: 0xab, b: 0x34, w: 0)))
        XCTAssertEqual(vm.consoleHistory.count, 1)

        // Switch to second virtual bulb ("Tree Top" - Fire)
        vm.selectSimDevice("sim-2")
        XCTAssertEqual(vm.state.name, "Tree Top")
        XCTAssertEqual(vm.activeBuiltinPattern, .fire)

        // Builder paint3x3 updates active mode
        vm.selectedBrush = Rgbw(r: 255, g: 16, b: 16, w: 0)
        vm.paintLed(wireIndex: BulbHardware.centerLedIndex)
        if case let .custom(.paint3x3(leds, _, _)) = vm.state.mode {
            XCTAssertEqual(leds[BulbHardware.centerLedIndex], Rgbw(r: 255, g: 16, b: 16, w: 0))
        } else {
            XCTFail("Expected Paint3x3 mode after paintLed")
        }

        // Kelvin & White channel updates
        vm.setKelvin(2200, debounced: false)
        if case let .solid(color) = vm.state.mode {
            XCTAssertEqual(color, BulbCoreBridge.kelvinToRgbw(2200))
        } else {
            XCTFail("Expected solid mode after setKelvin")
        }

        vm.setWhiteChannel(180, debounced: false)
        if case let .solid(color) = vm.state.mode {
            XCTAssertEqual(color.w, 180)
        } else {
            XCTFail("Expected solid mode after setWhiteChannel")
        }

        // Sequence stop add/remove + per-stop duration update + preset save/recall
        let beforeCount = vm.sequenceStops.count
        vm.selectedStopIndex = 1
        vm.updateSelectedStopDuration(ds: 32, debounced: false)
        XCTAssertEqual(vm.sequenceStops[0].durationDs, 10)
        XCTAssertEqual(vm.sequenceStops[1].durationDs, 32)
        vm.addSequenceStop(color: Rgbw(r: 0, g: 200, b: 255, w: 0))
        XCTAssertEqual(vm.sequenceStops.count, beforeCount + 1)
        vm.removeSequenceStop(at: vm.sequenceStops.count - 1)
        XCTAssertEqual(vm.sequenceStops.count, beforeCount)

        vm.savePreset(7)
        try await Task.sleep(for: .milliseconds(80))
        XCTAssertEqual(try vm.simTransport.bulb()?.presets()[7].mode, vm.state.mode)
        XCTAssertEqual(vm.state.activePreset, 7)

        // Switching pattern during a local fade-out clears the fade overlay cleanly
        vm.setFadeOutSecs(10, debounced: false)
        vm.sleepNow()
        vm.selectBuiltinPattern(.fire)
        let afterPatternFrame = vm.renderFrame(at: Date().addingTimeInterval(20))
        XCTAssertTrue(afterPatternFrame.contains(where: { $0.r > 0 || $0.g > 0 || $0.b > 0 || $0.w > 0 }))

        // Let the queued pattern write reach the bulb before it falls asleep.
        try await Task.sleep(for: .milliseconds(80))

        // Sleep timer + deterministic simulator tick transitions bulb to deep sleep
        await vm.sendCommandNow(.setSleepConfig(sleep: SleepConfig(timerMins: 1, fadeOutSecs: 5)))
        XCTAssertGreaterThan(vm.telemetry.sleepRemainingSecs, 0)
        vm.simTransport.stepTick(deltaMs: 70_000, emitTelemetry: true)
        XCTAssertTrue(vm.telemetry.isSleeping)
        XCTAssertFalse(vm.state.power)

        // Wake restores power
        await vm.sendCommandNow(.wake)
        XCTAssertFalse(vm.telemetry.isSleeping)
        XCTAssertTrue(vm.state.power)
    }

    @MainActor
    func testPickerUsesRustHueAndKeepsWhiteSwatchesInColor() async throws {
        let vm = BulbViewModel(startBackgroundTick: false)
        vm.selectedTab = .color
        for swatch in vm.paletteSwatches.prefix(3) {
            vm.setSolidColor(swatch)
            try await Task.sleep(for: .milliseconds(80))
            XCTAssertEqual(vm.selectedTab, .color)
            XCTAssertEqual(vm.solidDraft, swatch)
            XCTAssertEqual(vm.whiteDraft, swatch)
        }
        // A late echo of the first tap must not undo the second or change tabs.
        vm.setSolidColor(vm.paletteSwatches[0])
        let late = vm.state
        vm.setSolidColor(vm.paletteSwatches[2])
        vm.simTransport.onStateUpdate?(late)
        XCTAssertEqual(vm.selectedTab, .color)
        XCTAssertEqual(vm.solidDraft, vm.paletteSwatches[2])
        vm.setWhiteChannel(42)
        XCTAssertEqual(vm.solidDraft, Rgbw(r: 140, g: 170, b: 255, w: 42))
        let hsv = PickerHSV(h: 30, s: 255, v: 255)
        let orange = BulbCoreBridge.pickerColor(hsv, white: 12)
        XCTAssertEqual(orange, Rgbw(driveHex: "#ff1e000c"))
        XCTAssertEqual(BulbCoreBridge.pickerHSV(orange), hsv)
        XCTAssertEqual(Rgbw(driveHex: "FF8000"), Rgbw(r: 255, g: 128, b: 0))
        XCTAssertNil(Rgbw(driveHex: "#ff0000zz"))
    }

    @MainActor
    func testStepEditsKeepTimingAndSelectionTogether() {
        let vm = BulbViewModel(startBackgroundTick: false)
        vm.selectedTab = .custom
        vm.updateSelectedStopDuration(ds: 3)
        vm.updateSelectedStopColor(vm.paletteSwatches[15])
        let original = vm.sequenceStops[0]
        vm.duplicateSequenceStop()
        vm.moveSequenceStop(by: 1)
        XCTAssertEqual(vm.selectedStopIndex, 2)
        XCTAssertEqual(vm.sequenceStops[2], original)
        vm.matchStepLengths()
        XCTAssertEqual(vm.loopSeconds, 1.5)
        for _ in 0..<10 { vm.duplicateSequenceStop() }
        XCTAssertEqual(vm.sequenceStops.count, 8)
        for _ in 0..<10 { vm.removeSequenceStop(at: vm.selectedStopIndex) }
        XCTAssertEqual(vm.sequenceStops, [original])
        XCTAssertEqual(vm.selectedStopIndex, 0)
    }

    @MainActor
    func testWhiteChannelPreservesRGBAndPresetRecallSupersedesPendingEdits() async throws {
        let vm = BulbViewModel(startBackgroundTick: false)
        var warm = Rgbw.warmWhite
        warm.w = 37
        await vm.sendCommandNow(.setSolidColor(color: warm))
        await vm.sendCommandNow(.savePreset(slot: 7))
        await vm.sendCommandNow(.setSolidColor(color: Rgbw(r: 12, g: 80, b: 49)))
        XCTAssertEqual(vm.selectedTab, .color)
        vm.setWhiteChannel(92)
        XCTAssertEqual(vm.state.mode, .solid(color: Rgbw(r: 12, g: 80, b: 49, w: 92)))
        vm.setBrightness(3)
        vm.recallPreset(7)
        try await Task.sleep(for: .milliseconds(150))
        let actual = try await vm.simTransport.readState()
        XCTAssertEqual(actual.mode, .solid(color: warm))
        XCTAssertEqual(actual.brightness, vm.presets[7].brightness)
        XCTAssertEqual(vm.selectedTab, .white)
        XCTAssertEqual(vm.selectedKelvin, 2800)
        XCTAssertEqual(vm.whiteModeWhiteCh, 37)
    }

    @MainActor
    func testSaveAndPowerOffApplyPendingSliderValuesInOrder() async throws {
        let vm = BulbViewModel(startBackgroundTick: false)
        vm.setBrightness(33)
        vm.setKelvin(4500)
        await vm.sendCommandNow(.savePreset(slot: 6))
        XCTAssertEqual(vm.presets[6].brightness, 33)
        XCTAssertEqual(vm.presets[6].mode, .solid(color: BulbCoreBridge.kelvinToRgbw(4500)))

        vm.setKelvin(2200)
        await vm.sendCommandNow(.setPower(on: false))
        let actual = try await vm.simTransport.readState()
        XCTAssertEqual(actual.mode, .solid(color: BulbCoreBridge.kelvinToRgbw(2200)))
        XCTAssertFalse(actual.power)
    }

    @MainActor
    func testSwitchCancelsQueuedBrightness() async throws {
        let vm = BulbViewModel(startBackgroundTick: false)
        let second = try XCTUnwrap(vm.simTransport.bulb(for: "sim-2"))
        let initial = try second.state().brightness
        let mode = try second.state().mode
        // An unconfirmed edit must not follow the user to a bulb with the old mode.
        await vm.sendCommandNow(.recallPreset(slot: 1))
        XCTAssertEqual(vm.state.mode, mode)
        vm.setSolidColor(.black)
        vm.setBrightness(42)
        vm.selectSimDevice("sim-2")
        try await Task.sleep(for: .milliseconds(150))
        XCTAssertEqual(vm.activeDeviceId, "sim-2")
        XCTAssertEqual(vm.selectedTab, .patterns)
        XCTAssertEqual(vm.state.brightness, initial)
        XCTAssertEqual(vm.state.mode, mode)
        XCTAssertEqual(try second.state().brightness, initial)
    }

    @MainActor
    func testScheduleWarningFollowsAcknowledgedTime() async {
        let vm = BulbViewModel(startBackgroundTick: false)
        XCTAssertFalse(vm.scheduleNeedsClock)
        let sleep = SleepConfig(timerMins: 1, schedule: DailySchedule(enabled: true))
        await vm.sendCommandNow(.setSleepConfig(sleep: sleep))
        XCTAssertTrue(vm.scheduleNeedsClock)
        await vm.sendCommandNow(.syncClock(localMinuteOfDay: 18 * 60, unixSecs: 1_700_000_000))
        XCTAssertTrue(vm.telemetry.clockSynced)
        XCTAssertFalse(vm.scheduleNeedsClock)
        XCTAssertEqual(vm.state.sleep.schedule, sleep.schedule)
    }

    @MainActor
    func testTimerSupersedesQueuedFadeSettings() async throws {
        let vm = BulbViewModel(startBackgroundTick: false)
        vm.setFadeOutSecs(12)
        vm.setSleepTimer(minutes: 15)
        try await Task.sleep(for: .milliseconds(150))
        let sleep = try await vm.simTransport.readState().sleep
        XCTAssertEqual(sleep.timerMins, 15)
        XCTAssertEqual(sleep.fadeOutSecs, 12)
    }

    @MainActor
    func testTimerFadeMatchesSimulatedFrame() async throws {
        let vm = BulbViewModel(startBackgroundTick: false)
        let now = Date()
        vm.now = { now }
        await vm.sendCommandNow(.setSleepConfig(sleep: SleepConfig(timerMins: 1, fadeOutSecs: 10)))
        vm.simTransport.stepTick(deltaMs: 65_000)
        let bulb = try XCTUnwrap(vm.simTransport.bulb())
        XCTAssertEqual(vm.renderFrame(at: now), bulb.renderFrame(timeMs: 65_000))
    }

    @MainActor
    func testEchoesFollowBrightnessAndRepeatedPresets() async throws {
        let vm = BulbViewModel(startBackgroundTick: false)
        // A late echo of the first level must not undo the second.
        vm.setBrightness(40, debounced: false)
        let late = vm.state
        vm.setBrightness(90, debounced: false)
        vm.simTransport.onStateUpdate?(late)
        XCTAssertEqual(vm.state.brightness, 90)

        // Tapping a preset twice must not hide what someone else does next.
        vm.recallPreset(1)
        vm.recallPreset(1)
        try await Task.sleep(for: .milliseconds(20))
        _ = await vm.runTextCommand("brightness 10%")
        XCTAssertEqual(vm.state.brightness, 26)
    }

    /// A view model for a remote bulb. The test sends the bulb's reports and moves the clock.
    @MainActor
    private final class Remote {
        let vm = BulbViewModel(startBackgroundTick: false)
        var seconds = 100.0

        private let hub: Hub
        private let receiveState: (BulbState) -> Void
        private let receiveTelemetry: (DeviceTelemetry) -> Void

        init(_ state: BulbState = BulbState(), _ telemetry: DeviceTelemetry = DeviceTelemetry()) async throws {
            hub = try Hub()
            vm.connectWSHub(url: await hub.start())
            for _ in 0..<2000 where !vm.readyForCommands || vm.activeTransportKind != .wsHub {
                try await Task.sleep(for: .milliseconds(1))
            }
            XCTAssertTrue(vm.readyForCommands && vm.activeTransportKind == .wsHub)
            // Keep the real connection and acknowledgements. Deliver only the reports
            // chosen by the test, at the times chosen by the test.
            receiveState = try XCTUnwrap(vm.wsTransport.onStateUpdate)
            receiveTelemetry = try XCTUnwrap(vm.wsTransport.onTelemetryUpdate)
            vm.wsTransport.onStateUpdate = nil
            vm.wsTransport.onTelemetryUpdate = nil
            vm.now = { [unowned self, start = vm.clockStart] in start.addingTimeInterval(self.seconds) }
            report(state)
            report(telemetry)
        }

        var level: UInt8 { vm.renderFrame(at: vm.now())[0].w }
        func report(_ state: BulbState) { receiveState(state) }
        func report(_ telemetry: DeviceTelemetry) { receiveTelemetry(telemetry) }

        /// Do something in the app, and let its command go out.
        func tap(_ action: (BulbViewModel) -> Void) async throws {
            let writes = hub.writes
            action(vm)
            for _ in 0..<2000 where writes == hub.writes || vm.wsTransport.hasPendingWrite {
                try await Task.sleep(for: .milliseconds(1))
            }
            XCTAssertGreaterThan(hub.writes, writes)
            XCTAssertFalse(vm.wsTransport.hasPendingWrite)
        }
    }

    /// Reports take a while, so ones from before a tap still arrive after it.
    @MainActor
    func testLateReportsDoNotUndoATap() async throws {
        let asleep = DeviceTelemetry(isSleeping: true)
        let bulb = try await Remote(BulbState(power: false, sleep: SleepConfig(timerMins: 1)), asleep)
        try await bulb.tap { $0.wake() }
        bulb.seconds += 1 // Longer than usual, but the bulb hasn't answered.
        bulb.report(asleep)
        XCTAssertFalse(bulb.vm.telemetry.isSleeping)
        XCTAssertEqual(bulb.vm.telemetry.sleepRemainingSecs, 60)
        bulb.report(bulb.vm.state)
        bulb.report(asleep) // The bulb has answered, so this one is new.
        XCTAssertTrue(bulb.vm.telemetry.isSleeping)
    }

    /// The bulb can join the reports of quick edits into one.
    @MainActor
    func testEditsThatEndWhereTheyStartedAreConfirmed() async throws {
        let bulb = try await Remote(BulbState(brightness: 110))
        try await bulb.tap { $0.setBrightness(111, debounced: false) }
        let between = bulb.vm.state
        try await bulb.tap { $0.setBrightness(110, debounced: false) }
        bulb.report(BulbState(brightness: 110))
        bulb.seconds += 1
        bulb.report(DeviceTelemetry(batteryPct: 10))
        XCTAssertEqual(bulb.vm.telemetry.batteryPct, 10)

        // That report may have been from before the edits, with the others still on their way.
        bulb.report(between)
        XCTAssertEqual(bulb.vm.state.brightness, 110)
        bulb.report(BulbState(brightness: 110))
        XCTAssertEqual(bulb.vm.state.brightness, 110)
    }

    @MainActor
    func testALostCommandDoesNotFreezeTheScreen() async throws {
        let bulb = try await Remote()
        try await bulb.tap { $0.setBrightness(9, debounced: false) }
        bulb.seconds += 3
        bulb.report(DeviceTelemetry(batteryPct: 10))
        XCTAssertEqual(bulb.vm.telemetry.batteryPct, 10)
        bulb.report(BulbState())
        XCTAssertEqual(bulb.vm.state.brightness, BulbState().brightness)
    }

    @MainActor
    func testSwitchingBulbsRightAfterATapShowsTheNewOne() throws {
        let vm = BulbViewModel(startBackgroundTick: false)
        let other = try XCTUnwrap(vm.simTransport.bulb(for: "sim-2"))
        other.setCharging(true)
        vm.wake()
        vm.selectSimDevice("sim-2")
        XCTAssertEqual(vm.presets, try other.presets())
        XCTAssertEqual(vm.telemetry, try other.telemetry())
    }

    @MainActor
    func testDelayedDuplicateCountdownDoesNotCancelAFade() async throws {
        let bulb = try await Remote(BulbState(sleep: SleepConfig(timerMins: 1, fadeOutSecs: 60)))
        let lit = bulb.level
        try await bulb.tap { $0.sleepNow() }
        bulb.seconds += 1
        let sample = DeviceTelemetry(uptimeSecs: 10, sleepRemainingSecs: 60)
        bulb.report(sample)
        bulb.seconds += 20
        bulb.report(sample)
        bulb.report(DeviceTelemetry(uptimeSecs: 30, sleepRemainingSecs: 40))
        XCTAssertLessThan(bulb.level, lit)

        // A new report with the full timer means the bulb woke again.
        bulb.report(DeviceTelemetry(uptimeSecs: 31, sleepRemainingSecs: 60))
        XCTAssertEqual(bulb.level, lit)
    }

    /// The bulb doesn't report fades. Its countdown shows when something else has woken it.
    @MainActor
    func testAFadeEndsWhenSomethingElseWakesTheBulb() async throws {
        // After so many seconds of a 90 second fade, with a sleep timer of so many minutes.
        for (elapsed, timer) in [(10.0, 0), (10, 1), (10, 30), (89, 0), (89, 1), (89, 30)] {
            let bulb = try await Remote(BulbState(sleep: SleepConfig(timerMins: UInt16(timer), fadeOutSecs: 90)))
            let lit = bulb.level
            try await bulb.tap { $0.sleepNow() }
            bulb.seconds += elapsed
            bulb.report(DeviceTelemetry(sleepRemainingSecs: UInt32(90 - elapsed)))
            XCTAssertLessThan(bulb.level, lit)
            bulb.report(DeviceTelemetry(sleepRemainingSecs: UInt32(timer * 60)))
            XCTAssertEqual(bulb.level, lit, "woken after \(elapsed) s with \(timer) min")
        }
    }

    @MainActor
    func testIdentifyEndsWhenTheBulbFallsAsleep() async throws {
        let bulb = try await Remote()
        let lit = bulb.level
        try await bulb.tap { $0.identify() }
        bulb.seconds += 1
        bulb.report(DeviceTelemetry(isSleeping: true))
        try await bulb.tap { $0.wake() }
        XCTAssertFalse(bulb.vm.animatesPreview)
        XCTAssertEqual(bulb.level, lit)
    }

    /// Slot 7 is empty as far as the app knows, but a remote bulb may have something in it.
    @MainActor
    func testSavingAnUnknownPresetDoesNotGuessWhatIsInIt() async throws {
        let bulb = try await Remote()
        try await bulb.tap { $0.recallPreset(6) }
        try await bulb.tap { $0.savePreset(0) }
        XCTAssertFalse(bulb.vm.presets[0].occupied)
        bulb.report(BulbState(mode: .solid(color: .black), activePreset: 0))
        try await bulb.tap { $0.savePreset(1) }
        XCTAssertEqual(bulb.vm.presets[1], PresetSlot(occupied: true, mode: .solid(color: .black)))
    }

    @MainActor
    func testAFadeDoesNotFollowTheSimulatorsSteps() async throws {
        let vm = BulbViewModel(startBackgroundTick: false)
        var clock = vm.clockStart.addingTimeInterval(100)
        vm.now = { clock }
        await vm.sendCommandNow(.sleepNow(fadeOutSecs: 5))
        clock += 0.1
        let before = vm.renderFrame(at: clock)
        vm.simTransport.stepTick(deltaMs: 250)
        XCTAssertEqual(vm.renderFrame(at: clock), before)
    }

    @MainActor
    func testDragOnASleepingBulbIgnoresReportsFromBeforeIt() async throws {
        let vm = BulbViewModel(startBackgroundTick: false)
        await vm.sendCommandNow(.sleepNow(fadeOutSecs: 0))
        vm.setKelvin(3000)
        vm.simTransport.stepTick(deltaMs: 250) // Reports a bulb that is still asleep.
        XCTAssertTrue(vm.state.power)
        XCTAssertFalse(vm.telemetry.isSleeping)
        XCTAssertNotEqual(vm.renderFrame()[0], .black)

        // Only the last value of a drag is sent, and zero doesn't wake the bulb.
        vm.selectSimDevice("sim-1")
        vm.setBrightness(80)
        vm.setBrightness(0)
        XCTAssertTrue(vm.telemetry.isSleeping)
    }

    func testFfiErrorHandlingAndHexCodec() {
        XCTAssertThrowsError(try BulbCoreBridge.decodeState(Data([0xFF, 0x00])))
        XCTAssertThrowsError(try BulbCoreBridge.decodeTelemetry(Data([0x01, 0x02])))
        XCTAssertNil(BulbCoreBridge.parseTextCommandToGatt("status"))
        XCTAssertNil(BulbCoreBridge.parseTextCommandToGatt("totally_invalid_command"))

        let sample = Data([0x01, 0x0a, 0xff, 0x00])
        let hex = BulbCoreBridge.dataToHex(sample)
        XCTAssertEqual(hex, "010aff00")
        XCTAssertEqual(BulbCoreBridge.hexToData(hex), sample)
        XCTAssertNil(BulbCoreBridge.hexToData("abc"))
        XCTAssertNil(BulbCoreBridge.hexToData("zz"))
    }
}
