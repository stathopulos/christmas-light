import Foundation
import XCTest
@testable import BulbKit

/// The Swift models are a hand-written copy of the `bulb-core` types. Random values go through the
/// real Rust library to show that no field is renamed, dropped or given a different default.
///
/// A failure prints its seed. Set `BULB_TEST_SEED` to that number to repeat it.
final class ProtocolPropertyTests: XCTestCase {
    private func forAll(_ count: Int = 300, _ body: (inout Generator) throws -> Void) {
        let fixed = ProcessInfo.processInfo.environment["BULB_TEST_SEED"].flatMap(UInt64.init)
        for _ in 0..<(fixed == nil ? count : 1) {
            let seed = fixed ?? .random(in: .min ... .max)
            let failures = testRun?.totalFailureCount ?? 0
            var generator = Generator(state: seed)
            do {
                try body(&generator)
            } catch {
                XCTFail("BULB_TEST_SEED=\(seed): \(error)")
            }
            if (testRun?.totalFailureCount ?? 0) > failures {
                print("Failed with BULB_TEST_SEED=\(seed)")
                return
            }
        }
    }

    func testEveryCommandReachesTheBulbIntact() {
        forAll { g in
            let command = g.command()
            let json = try JSONEncoder().encode(command)
            XCTAssertEqual(try JSONDecoder().decode(BulbCommand.self, from: json), command)

            let bulb = RustVirtualBulb()
            try bulb.writeGatt(BulbCoreBridge.encodeCommand(command))
            let state = try bulb.state()
            let telemetry = try bulb.telemetry()

            switch command {
            case let .setPower(on): XCTAssertEqual(state.power, on)
            case let .setBrightness(brightness): XCTAssertEqual(state.brightness, brightness)
            case let .setSolidColor(color): XCTAssertEqual(state.mode, .solid(color: color))
            case let .setBuiltinPattern(pattern, params):
                XCTAssertEqual(state.mode, .builtin(pattern: pattern, params: params))
            case let .setCustomPattern(custom): XCTAssertEqual(state.mode, .custom(custom: custom))
            case var .setSleepConfig(sleep):
                sleep.timerMins = min(sleep.timerMins, 1440)
                sleep.fadeOutSecs = min(sleep.fadeOutSecs, 600)
                XCTAssertEqual(state.sleep, sleep)
            case let .sleepNow(fadeOutSecs):
                XCTAssertEqual(telemetry.isSleeping, fadeOutSecs == 0)
                XCTAssertEqual(telemetry.sleepRemainingSecs, UInt32(min(fadeOutSecs, 600)))
            case let .syncClock(localMinuteOfDay, _):
                XCTAssertTrue(telemetry.clockSynced)
                XCTAssertEqual(telemetry.localMinuteOfDay, localMinuteOfDay)
            case let .setName(name): XCTAssertEqual(state.name, name)
            case let .savePreset(slot):
                XCTAssertEqual(state.activePreset, slot)
                let saved = PresetSlot(occupied: true, mode: state.mode, brightness: state.brightness)
                XCTAssertEqual(try bulb.presets()[Int(slot)], saved)
            case let .recallPreset(slot):
                let preset = try bulb.presets()[Int(slot)]
                XCTAssertEqual(state.activePreset, preset.occupied ? slot : nil)
            case let .setPowerLimit(limitMa):
                let range = BulbHardware.minPowerLimitMa...BulbHardware.maxPowerLimitMa
                XCTAssertEqual(state.powerLimitMa, min(max(limitMa, range.lowerBound), range.upperBound))
            case let .setBatteryCapacity(capacityMah):
                XCTAssertEqual(state.batteryCapacityMah, min(max(capacityMah, 500), 30_000))
            case .wake, .identify, .requestState: XCTAssertEqual(state, BulbState())
            }
        }
    }

    /// The simulator reports JSON, and a real bulb reports bytes. The app must see one state.
    func testStateAndTelemetryMatchOverJSONAndBluetooth() {
        forAll { g in
            let bulb = RustVirtualBulb()
            for _ in 0..<Int.random(in: 1...8, using: &g) {
                try bulb.writeGatt(BulbCoreBridge.encodeCommand(g.command()))
                bulb.tick(deltaMs: .random(in: 0...120_000, using: &g))
            }
            let state = try bulb.state()
            XCTAssertEqual(try BulbCoreBridge.decodeState(bulb.readStateGatt()), state)
            XCTAssertEqual(try BulbCoreBridge.decodeTelemetry(bulb.readTelemetryGatt()), try bulb.telemetry())
            let json = try JSONEncoder().encode(state)
            XCTAssertEqual(try JSONDecoder().decode(BulbState.self, from: json), state)
        }
    }

    /// Rust reads the app's `BulbState` JSON to fill in whatever a text command leaves out.
    func testRustReadsTheStateSwiftSends() {
        forAll { g in
            var state = BulbState(power: .random(using: &g), sleep: g.sleepConfig())
            XCTAssertEqual(
                BulbCoreBridge.parseTextCommandToGatt("toggle", state: state),
                try BulbCoreBridge.encodeCommand(.setPower(on: !state.power))
            )
            var sleep = state.sleep
            sleep.lowBatteryMv = .random(in: 0...4200, using: &g)
            XCTAssertEqual(
                BulbCoreBridge.parseTextCommandToGatt("sleep lowbatt \(sleep.lowBatteryMv)", state: state),
                try BulbCoreBridge.encodeCommand(.setSleepConfig(sleep: sleep))
            )

            var params = g.patternParams()
            let pattern = g.pick(BuiltinPattern.allCases)
            state.mode = .builtin(pattern: pattern, params: params)
            params.speed = g.byte()
            XCTAssertEqual(
                BulbCoreBridge.parseTextCommandToGatt("pattern \(pattern.rawValue) speed=\(params.speed)", state: state),
                try BulbCoreBridge.encodeCommand(.setBuiltinPattern(pattern: pattern, params: params))
            )
        }
    }

    func testHexRoundtrip() {
        forAll { g in
            let data = Data((0..<Int.random(in: 0...64, using: &g)).map { _ in g.byte() })
            XCTAssertEqual(BulbCoreBridge.hexToData(BulbCoreBridge.dataToHex(data)), data)
        }
    }
}

/// SplitMix64, with a value generator for each protocol type.
private struct Generator: RandomNumberGenerator {
    var state: UInt64

    mutating func next() -> UInt64 {
        state &+= 0x9E37_79B9_7F4A_7C15
        var z = state
        z = (z ^ (z >> 30)) &* 0xBF58_476D_1CE4_E5B9
        z = (z ^ (z >> 27)) &* 0x94D0_49BB_1331_11EB
        return z ^ (z >> 31)
    }

    mutating func byte() -> UInt8 { .random(in: .min ... .max, using: &self) }
    mutating func word() -> UInt16 { .random(in: .min ... .max, using: &self) }
    mutating func pick<T>(_ values: [T]) -> T { values.randomElement(using: &self)! }
    mutating func color() -> Rgbw { Rgbw(r: byte(), g: byte(), b: byte(), w: byte()) }

    mutating func patternParams() -> PatternParams {
        PatternParams(speed: byte(), intensity: byte(), primary: color(), secondary: color())
    }

    mutating func customPattern() -> CustomPattern {
        if Bool.random(using: &self) {
            let leds = (0..<BulbHardware.ledCount).map { _ in color() }
            return .paint3x3(leds: leds, motion: pick(PaintMotion.allCases), speed: byte())
        }
        let len = Int.random(in: 1...BulbHardware.maxCustomStops, using: &self)
        let stops = (0..<len).map { _ in CustomStop(color: color(), durationDs: word()) }
        return .sequence(
            stops: CustomPattern.normalizedStops(stops),
            len: UInt8(len),
            transition: pick(TransitionMode.allCases),
            speed: byte()
        )
    }

    mutating func sleepConfig() -> SleepConfig {
        SleepConfig(
            timerMins: word(),
            fadeOutSecs: word(),
            schedule: DailySchedule(
                enabled: .random(using: &self),
                onMinute: .random(in: 0..<1440, using: &self),
                offMinute: .random(in: 0..<1440, using: &self)
            ),
            lowBatteryMv: .random(in: 0...3600, using: &self),
            wakeOnButton: .random(using: &self),
            bleWakeIntervalSecs: word()
        )
    }

    mutating func name() -> String {
        let characters: [Character] = ["a", "Z", "7", "-", "é", "🎄", "\"", "\\"]
        return String((0..<Int.random(in: 1...6, using: &self)).map { _ in pick(characters) })
    }

    mutating func command() -> BulbCommand {
        let slot = UInt8.random(in: 0..<UInt8(BulbHardware.presetCount), using: &self)
        return switch Int.random(in: 0..<16, using: &self) {
        case 0: .setPower(on: .random(using: &self))
        case 1: .setBrightness(brightness: byte())
        case 2: .setSolidColor(color: color())
        case 3: .setBuiltinPattern(pattern: pick(BuiltinPattern.allCases), params: patternParams())
        case 4: .setCustomPattern(custom: customPattern())
        case 5: .setSleepConfig(sleep: sleepConfig())
        case 6: .sleepNow(fadeOutSecs: pick([0, 1, 30, word()]))
        case 7: .wake
        case 8: .syncClock(localMinuteOfDay: .random(in: 0..<1440, using: &self), unixSecs: next())
        case 9: .setName(name: name())
        case 10: .savePreset(slot: slot)
        case 11: .recallPreset(slot: slot)
        case 12: .identify
        case 13: .setPowerLimit(limitMa: word())
        case 14: .setBatteryCapacity(capacityMah: word())
        default: .requestState
        }
    }
}
