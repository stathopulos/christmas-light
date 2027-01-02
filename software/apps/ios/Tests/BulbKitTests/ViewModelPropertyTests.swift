import Network
import XCTest
@testable import BulbKit

/// The app shows a change before the bulb confirms it, so it has to know what the bulb will do.
/// Random taps go through the view model to a Rust bulb. What the app showed right after them is
/// compared with the bulb once it has handled them, and must stay on screen until then.
///
/// A failure prints its seed. Set `BULB_TEST_SEED` to that number to repeat it, or `BULB_TEST_CASES`
/// to try more of them.
@MainActor
final class ViewModelPropertyTests: XCTestCase {
    func testTapsShowWhatTheSimulatorThenDoes() async throws {
        try await forAll { g in
            let clock = Clock()
            let bulb = try XCTUnwrap(clock.vm.simTransport.bulb())
            try g.age(bulb)
            clock.vm.selectSimDevice("sim-1")
            try await self.check(clock, bulb, remote: false, &g)
        }
    }

    /// Over the hub, as over Bluetooth, the app only knows what the bulb reports. It starts without
    /// the presets, and can't tell a sleep timer from a fade it didn't start.
    func testTapsShowWhatARemoteBulbThenDoes() async throws {
        let hub = try Hub()
        let url = await hub.start()
        try await forAll { g in
            hub.bulb = RustVirtualBulb()
            hub.writes = 0
            try g.age(hub.bulb)
            let clock = Clock()
            let vm = clock.vm
            vm.connectWSHub(url: url)
            for _ in 0..<2000 where vm.activeDeviceId != "bulb" { try await Task.sleep(for: .milliseconds(1)) }
            XCTAssertTrue(vm.readyForCommands)
            try await self.check(clock, hub.bulb, remote: true, &g) { hub.writes }
            vm.disconnectWSHub()
        }
    }

    func testHubDropDiscardsSliderDraftAndIgnoresDisconnectedEdits() async throws {
        let hub = try Hub()
        let url = await hub.start()
        let vm = BulbViewModel(startBackgroundTick: false)
        vm.debounceNanoseconds = 10_000_000_000
        vm.connectWSHub(url: url)
        for _ in 0..<2000 where vm.activeDeviceId != "bulb" { try await Task.sleep(for: .milliseconds(1)) }
        XCTAssertTrue(vm.readyForCommands)
        let original = vm.state.brightness
        vm.setBrightness(original ^ 1)
        XCTAssertNotEqual(vm.state.brightness, original)
        hub.drop()
        for _ in 0..<2000 where vm.wsStatus != .disconnected { try await Task.sleep(for: .milliseconds(1)) }
        XCTAssertEqual(vm.wsStatus, .disconnected)
        XCTAssertEqual(vm.state.brightness, original)
        vm.setBrightness(original ^ 2)
        XCTAssertEqual(vm.state.brightness, original)
        XCTAssertEqual(hub.writes, 0)
    }

    func testCancellingASwitchKeepsControlOfTheCurrentBulb() async throws {
        let hub = try Hub()
        let url = await hub.start()
        let vm = BulbViewModel(startBackgroundTick: false)
        vm.connectWSHub(url: url)
        for _ in 0..<2000 where vm.activeDeviceId != "bulb" { try await Task.sleep(for: .milliseconds(1)) }
        vm.selectWSDevice("other")
        await Task.yield()
        vm.cancelConnection(for: .wsHub)
        vm.setBrightness(vm.state.brightness ^ 1, debounced: false)
        for _ in 0..<2000 where hub.writes == 0 { try await Task.sleep(for: .milliseconds(1)) }
        XCTAssertEqual(hub.writes, 1)
        XCTAssertEqual(vm.activeDeviceId, "bulb")
        vm.disconnectWSHub()
    }

    func testHubConsoleCannotMisattributeAnUntaggedReply() async throws {
        let hub = try Hub()
        let url = await hub.start()
        let vm = BulbViewModel(startBackgroundTick: false)
        vm.connectWSHub(url: url)
        for _ in 0..<2000 where vm.activeDeviceId != "bulb" { try await Task.sleep(for: .milliseconds(1)) }
        XCTAssertTrue(vm.readyForCommands)
        hub.holdStatus = true
        let first = Task { await vm.runTextCommand("status") }
        for _ in 0..<2000 where !hub.holdingReply { try await Task.sleep(for: .milliseconds(1)) }
        XCTAssertTrue(hub.holdingReply)
        let second = await vm.runTextCommand("off")
        XCTAssertFalse(second.ok)
        XCTAssertTrue(second.message.contains("pending"))
        let timedOut = await first.value
        XCTAssertTrue(timedOut.message.contains("Timed out"))
        XCTAssertEqual(vm.consoleHistory.last?.message, timedOut.message)
        XCTAssertEqual(vm.wsStatus, .disconnected)
    }

    func testInspectingSaveDoesNotInvalidateHubPreset() async throws {
        let hub = try Hub()
        let url = await hub.start()
        let vm = BulbViewModel(startBackgroundTick: false)
        vm.connectWSHub(url: url)
        for _ in 0..<2000 where vm.activeDeviceId != "bulb" { try await Task.sleep(for: .milliseconds(1)) }
        XCTAssertTrue(vm.readyForCommands)

        vm.savePreset(0)
        XCTAssertTrue(vm.presets[0].occupied)
        for _ in 0..<2000 where hub.writes == 0 { try await Task.sleep(for: .milliseconds(1)) }

        // `ble preset save 1` inspects the GATT packet without executing on the bulb.
        let inspected = await vm.runTextCommand("ble preset save 1")
        XCTAssertTrue(inspected.ok)
        XCTAssertNotNil(inspected.gattHex)
        XCTAssertTrue(vm.presets[0].occupied, "Inspect-only `ble preset save` must not invalidate cached preset")

        // Real `preset save 1` executes on the bulb and must invalidate the cached preview.
        let executed = await vm.runTextCommand("preset save 1")
        XCTAssertTrue(executed.ok)
        XCTAssertFalse(vm.presets[0].occupied, "Executed remote console save must invalidate cached preset")
        vm.disconnectWSHub()
    }

    /// Here the bulb reports its telemetry all the time, and slider steps can be skipped.
    func testTapsShowWhatABluetoothBulbThenDoes() async throws {
        try await forAll { g in
            let radio = FakeBluetooth()
            let bulb = FakeBulb("Bulb", rssi: -50)
            radio.add(bulb)
            try g.age(bulb.bulb)
            let clock = Clock()
            let vm = clock.vm
            func until(_ condition: () -> Bool) async throws {
                for _ in 0..<5000 where !condition() { try await Task.sleep(for: .milliseconds(1)) }
            }
            vm.bleTransport.makeCentral = { radio.start($0, as: .poweredOn) }
            vm.startBLEScan()
            try await until { !vm.bleDevices.isEmpty }
            vm.connectBLEDevice(bulb.identifier.uuidString)
            try await until { vm.readyForCommands && bulb.accepted.count == 1 && bulb.isIdle }
            XCTAssertTrue(vm.readyForCommands)
            try await self.check(clock, bulb.bulb, remote: true, &g, writes: { bulb.accepted.count }) { line in
                try bulb.change(line)
                try await until { bulb.isIdle }
            }
            vm.disconnectBLEDevice()
            XCTAssertEqual(radio.misuse, [])
        }
    }

    private func forAll(_ count: Int = 60, _ body: @MainActor (inout Generator) async throws -> Void) async throws {
        let environment = ProcessInfo.processInfo.environment
        let fixed = environment["BULB_TEST_SEED"].flatMap(UInt64.init)
        for _ in 0..<(fixed == nil ? environment["BULB_TEST_CASES"].flatMap(Int.init) ?? count : 1) {
            let seed = fixed ?? .random(in: .min ... .max)
            var generator = Generator(state: seed)
            let failures = testRun?.totalFailureCount ?? 0
            try await body(&generator)
            if (testRun?.totalFailureCount ?? 0) > failures {
                print("Failed with BULB_TEST_SEED=\(seed)")
                return
            }
        }
    }

    private func check(
        _ clock: Clock, _ bulb: RustVirtualBulb, remote: Bool, _ g: inout Generator, writes: () -> Int = { 0 },
        console: ((String) async throws -> Void)? = nil
    ) async throws {
        let vm = clock.vm
        // Bluetooth has no console command for what happens to the bulb without the app.
        let console = console ?? { line in
            let result = await vm.runTextCommand(line)
            XCTAssertTrue(result.ok, result.message)
        }
        var history: [String] = []
        /// The end of the last fade the app started, on the app's clock.
        var ownFade: UInt64?

        func pass(_ ms: Int) async throws {
            history.append("wait \(ms) ms")
            clock.ms += UInt64(ms)
            try await console("sim tick \(ms)ms")
        }

        /// Compare what the app shows with the bulb.
        func compare(_ shown: Shown, _ moment: String) throws {
            let actual = try bulb.snapshot(nowMs: clock.ms)
            let log = "\(moment) \(history.joined(separator: ", "))"
            XCTAssertEqual(shown.state, actual.state, log)
            XCTAssertEqual(shown.telemetry.isSleeping, actual.telemetry.isSleeping, "sleeping \(log)")
            XCTAssertEqual(shown.telemetry.clockSynced, actual.telemetry.clockSynced, "clock \(log)")
            XCTAssertEqual(shown.telemetry.localMinuteOfDay, actual.telemetry.localMinuteOfDay, "clock \(log)")
            for (slot, preset) in shown.presets.enumerated() where preset.occupied || !remote {
                XCTAssertEqual(preset, actual.presets[slot], "preset \(slot) \(log)")
            }
            guard !remote || actual.fadeTotalMs == 0 || actual.fadeUntilMs == ownFade else { return }
            let countdown = actual.telemetry.sleepRemainingSecs
            XCTAssertEqual(shown.telemetry.sleepRemainingSecs, countdown, "countdown \(log)")
            // A sleep timer that ends together with the app's fade looks the same to it.
            if remote, countdown > 0, actual.fadeTotalMs == 0, let ownFade,
               abs(Int(ownFade) - Int(clock.ms) - Int(countdown) * 1000) <= 3000 { return }
            XCTAssertEqual(shown.frame, bulb.renderFrame(timeMs: clock.ms), "preview \(log)")
        }

        for _ in 0..<Int.random(in: 1...8, using: &g) {
            // Leave time for an identify flash from before the app connected.
            let wait = history.isEmpty ? 2000 : g.pick([500, 1500, 20_000, .random(in: 500...3_600_000, using: &g)])
            try await pass(wait)
            try compare(Shown(vm), "after")

            // Someone else controls the bulb too.
            if g.chance() {
                let line = g.consoleLine(remote: remote)
                history.append("'\(line)'")
                try await console(line)
                try compare(Shown(vm), "after")
            }

            var guessed = true
            var fades = false
            for index in 0..<Int.random(in: 1...3, using: &g) {
                let tap = g.tap()
                switch tap {
                case let .recall(slot) where !vm.presets[Int(slot)].occupied:
                    // The simulator's empty slots are disabled. Only a remote bulb knows what its slots hold.
                    guard remote, index == 0 else { continue }
                    guessed = false
                case .identify where !guessed, .sleepNow where !guessed:
                    continue // What these do depends on that answer, and the bulb won't report it.
                case .sleepNow where remote:
                    // This can't outlast a fade that is already running, and the bulb only reports a countdown.
                    let live = try bulb.snapshot(nowMs: clock.ms)
                    if live.fadeTotalMs > 0, live.fadeUntilMs != vm.shown.fadeUntilMs { continue }
                default: break
                }
                history.append("\(tap)")
                tap.perform(on: vm)
                if case .sleepNow = tap { fades = true }
            }
            let shown = Shown(vm)
            let expected = vm.shown.withoutReadings
            var seen: [BulbSnapshot] = []
            let watch = vm.$shown.dropFirst().sink { seen.append($0.withoutReadings) }
            defer { watch.cancel() }
            // The bulb's answer must not switch the tab the user has moved on to.
            let tab = g.pick(BulbTab.allCases)
            vm.selectedTab = tab

            // Let slider edits go out, then ask until no more writes arrive ahead of the question.
            while !vm.pendingWrites.isEmpty { try await Task.sleep(for: .milliseconds(1)) }
            await Task.yield()
            var received: Int
            repeat {
                received = writes()
                try await console("status")
            } while writes() != received
            if fades { ownFade = try bulb.snapshot(nowMs: clock.ms).fadeUntilMs }

            if guessed {
                try compare(shown, "right after")
                // Answers to earlier taps must not undo later ones on the way.
                let fade = try bulb.snapshot(nowMs: clock.ms).fadeUntilMs
                if !remote || fade == 0 || fade == ownFade, let flicker = seen.first(where: { $0 != expected }) {
                    XCTAssertEqual(flicker, expected, "flicker after \(history.joined(separator: ", "))")
                }
                XCTAssertEqual(vm.selectedTab, tab, "tab after \(history.joined(separator: ", "))")
            } else {
                try await pass(1000) // A bulb reports its telemetry once a second.
            }
            try compare(Shown(vm), "confirmed after")
            if (testRun?.totalFailureCount ?? 0) > 0 { return }
        }
    }
}

/// A view model whose time only passes when a test says so.
@MainActor
private final class Clock {
    let vm = BulbViewModel(startBackgroundTick: false)
    var ms: UInt64 = 10_000

    init() {
        vm.debounceNanoseconds = 1_000_000
        // Half a millisecond more, so that rounding a date can't lose one.
        vm.now = { [unowned self, start = vm.clockStart] in start.addingTimeInterval((Double(self.ms) + 0.5) / 1000) }
    }
}

/// Everything on screen that depends on the bulb.
@MainActor
private struct Shown {
    let state: BulbState
    let telemetry: DeviceTelemetry
    let presets: [PresetSlot]
    let frame: [Rgbw]

    init(_ vm: BulbViewModel) {
        state = vm.state
        telemetry = vm.telemetry
        presets = vm.presets
        frame = vm.renderFrame(at: vm.now())
    }
}

private extension BulbSnapshot {
    /// Battery readings change on their own.
    var withoutReadings: BulbSnapshot {
        var copy = self
        copy.telemetry = DeviceTelemetry(
            sleepRemainingSecs: telemetry.sleepRemainingSecs, isSleeping: telemetry.isSleeping,
            clockSynced: telemetry.clockSynced, localMinuteOfDay: telemetry.localMinuteOfDay
        )
        return copy
    }
}

/// Something a person can do in the app.
private enum Tap {
    case power, on(Bool), brightness(UInt8, debounced: Bool)
    case color(Rgbw, debounced: Bool), kelvin(UInt16), whiteChannel(UInt8)
    case pattern(BuiltinPattern), patternParams(PatternParams, debounced: Bool)
    case addStep, duplicateStep, removeStep, moveStep(Int), matchSteps
    case stepColor(Rgbw, debounced: Bool), stepLength(UInt16)
    case paint(Int, Rgbw), fill(Rgbw), clearPaint
    case timer(UInt16), fade(UInt16), schedule(Bool, on: UInt16, off: UInt16)
    case sleepNow, wake, recall(UInt8), save(UInt8), identify
    case powerLimit(UInt16), name(String), syncClock

    @MainActor
    func perform(on vm: BulbViewModel) {
        switch self {
        case .power: vm.togglePower()
        case let .on(on): vm.setPower(on)
        case let .brightness(level, debounced): vm.setBrightness(level, debounced: debounced)
        case let .color(color, debounced): vm.setSolidColor(color, debounced: debounced)
        case let .kelvin(kelvin): vm.setKelvin(kelvin)
        case let .whiteChannel(white): vm.setWhiteChannel(white)
        case let .pattern(pattern): vm.selectBuiltinPattern(pattern)
        case let .patternParams(params, debounced): vm.updatePatternParams(params, debounced: debounced)
        case .addStep: vm.addSequenceStop()
        case .duplicateStep: vm.duplicateSequenceStop()
        case .removeStep: vm.removeSequenceStop(at: vm.selectedStopIndex)
        case let .moveStep(offset): vm.moveSequenceStop(by: offset)
        case .matchSteps: vm.matchStepLengths()
        case let .stepColor(color, debounced): vm.updateSelectedStopColor(color, debounced: debounced)
        case let .stepLength(ds): vm.updateSelectedStopDuration(ds: ds)
        case let .paint(led, color): vm.paintLed(wireIndex: led, color: color)
        case let .fill(color): vm.fillAllPaint(color)
        case .clearPaint: vm.clearPaint()
        case let .timer(minutes): vm.setSleepTimer(minutes: minutes)
        case let .fade(secs): vm.setFadeOutSecs(secs)
        case let .schedule(enabled, on, off): vm.setSchedule(enabled: enabled, onMinute: on, offMinute: off)
        case .sleepNow: vm.sleepNow()
        case .wake: vm.wake()
        case let .recall(slot): vm.recallPreset(slot)
        case let .save(slot): vm.savePreset(slot)
        case .identify: vm.identify()
        case let .powerLimit(ma): vm.setPowerLimit(ma)
        case let .name(name): vm.setName(name)
        case .syncClock: vm.syncClockNow()
        }
    }
}

private extension Generator {
    mutating func chance() -> Bool { .random(using: &self) }

    mutating func tap() -> Tap {
        let slot = UInt8.random(in: 0..<UInt8(BulbHardware.presetCount), using: &self)
        return switch Int.random(in: 0..<30, using: &self) {
        case 0: .power
        case 1: .on(chance())
        case 2, 3: .brightness(pick([0, byte()]), debounced: chance())
        case 4: .color(color(), debounced: chance())
        case 5: .kelvin(.random(in: 1800...6500, using: &self))
        case 6: .whiteChannel(byte())
        case 7: .pattern(pick(BuiltinPattern.allCases))
        case 8: .patternParams(patternParams(), debounced: chance())
        case 9: pick([.addStep, .duplicateStep, .removeStep, .matchSteps, .moveStep(1), .moveStep(-1)])
        case 10: .stepColor(color(), debounced: chance())
        case 11: .stepLength(word())
        case 12: .paint(.random(in: 0..<BulbHardware.ledCount, using: &self), color())
        case 13: pick([.fill(color()), .clearPaint])
        case 14, 15: .timer(pick([0, 15, 30, 60, 120, 240]))
        case 16: .fade(.random(in: 0...600, using: &self))
        case 17: .schedule(chance(), on: .random(in: 0..<1440, using: &self), off: .random(in: 0..<1440, using: &self))
        case 18, 19, 20: .sleepNow
        case 21: .wake
        case 22, 23: .recall(slot)
        case 24: .save(slot)
        case 25, 26: .identify
        case 27: .powerLimit(word())
        case 28: .name(name())
        default: .syncClock
        }
    }

    /// The physical button, or a command from another phone or the CLI.
    mutating func consoleLine(remote: Bool) -> String {
        var lines = [
            "sim button", "on", "off", "wake", "color red", "brightness 0", "brightness 40%", "pattern fire",
            "sleep now fade=0", "sleep now fade=20", "sleep timer 30m", "sleep timer 1m", "sleep off", "preset load 1",
        ]
        // A remote bulb doesn't report these, so the app can't know about them.
        if !remote { lines += ["identify", "preset save 2"] }
        return pick(lines)
    }

    /// Give a bulb a random past.
    mutating func age(_ bulb: RustVirtualBulb) throws {
        for _ in 0..<Int.random(in: 0...6, using: &self) {
            try bulb.writeGatt(BulbCoreBridge.encodeCommand(command()))
            bulb.tick(deltaMs: .random(in: 0...120_000, using: &self))
        }
    }
}

/// Stands in for `bulb sim-server`, with one bulb behind a real WebSocket.
@MainActor
final class Hub {
    var bulb = RustVirtualBulb()
    /// Commands received.
    var writes = 0
    private let listener: NWListener
    private var connection: NWConnection?
    var holdStatus = false
    var holdingReply = false
    func drop() { connection?.cancel() }

    private struct Device: Encodable {
        let id = "bulb"
        let name: String
        let state: BulbState
        let telemetry: DeviceTelemetry
    }

    private struct Message: Encodable {
        let type: String
        var device_id = "bulb"
        var devices: [Device]?
        var char: String?
        var hex: String?
        var req_id: UInt64?
        var result: TextResult?
    }

    private struct Incoming: Decodable {
        let hex: String?
        let line: String?
        let req_id: UInt64?
    }

    init() throws {
        let parameters = NWParameters.tcp
        parameters.requiredLocalEndpoint = .hostPort(host: "127.0.0.1", port: .any)
        parameters.defaultProtocolStack.applicationProtocols.insert(NWProtocolWebSocket.Options(), at: 0)
        listener = try NWListener(using: parameters)
    }

    deinit { listener.cancel() }

    func start() async -> String {
        listener.newConnectionHandler = { [weak self] connection in
            MainActor.assumeIsolated { self?.accept(connection) }
        }
        await withCheckedContinuation { ready in
            listener.stateUpdateHandler = { if case .ready = $0 { ready.resume() } }
            listener.start(queue: .main)
        }
        return "ws://127.0.0.1:\(listener.port!.rawValue)/ws"
    }

    private func accept(_ connection: NWConnection) {
        self.connection = connection
        connection.start(queue: .main)
        receive(from: connection)
        guard let state = try? bulb.state(), let telemetry = try? bulb.telemetry() else { return }
        send(Message(type: "devices", devices: [Device(name: state.name, state: state, telemetry: telemetry)]))
    }

    private func send(_ message: Message) {
        let context = NWConnection.ContentContext(
            identifier: message.type, metadata: [NWProtocolWebSocket.Metadata(opcode: .text)]
        )
        connection?.send(content: try? JSONEncoder().encode(message), contentContext: context, completion: .idempotent)
    }

    private func receive(from connection: NWConnection) {
        connection.receiveMessage { [weak self] data, _, _, error in
            MainActor.assumeIsolated {
                guard let self, let data, error == nil else { return }
                try? self.handle(data)
                self.receive(from: connection)
            }
        }
    }

    private func handle(_ data: Data) throws {
        let message = try JSONDecoder().decode(Incoming.self, from: data)
        if let command = message.hex.flatMap(BulbCoreBridge.hexToData) {
            writes += 1
            try bulb.writeGatt(command)
            send(Message(type: "gatt_notify", char: "state", hex: BulbCoreBridge.dataToHex(try bulb.readStateGatt()), req_id: message.req_id))
            send(Message(type: "gatt_notify", char: "telemetry", hex: BulbCoreBridge.dataToHex(try bulb.readTelemetryGatt()), req_id: message.req_id))
        } else if let line = message.line {
            if holdStatus && line == "status" {
                holdingReply = true
                send(Message(type: "text_result", device_id: "another", result: try bulb.execTextCommand(line)))
            } else if line.hasPrefix("ble ") {
                let inner = String(line.dropFirst(4))
                let state = try bulb.state()
                let telemetry = try bulb.telemetry()
                let gatt = BulbCoreBridge.parseTextCommand(inner, state: state)
                    .flatMap { try? BulbCoreBridge.encodeCommand($0) }
                let result = TextResult(
                    ok: gatt != nil,
                    message: "inspect",
                    gattHex: gatt.map(BulbCoreBridge.dataToHex),
                    state: state,
                    telemetry: telemetry
                )
                send(Message(type: "text_result", result: result))
            } else {
                send(Message(type: "text_result", result: try bulb.execTextCommand(line)))
            }
        }
    }
}
