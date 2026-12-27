import Foundation
import SwiftUI

// MARK: - Hardware Geometry (Rev A LED PCB: 9x SKC6812RGBW-WS Serpentine)

/// Hardware constants and physical 3x3 serpentine LED mapping matching `crates/bulb-core/src/hardware.rs`.
public enum BulbHardware {
    public static let ledCount: Int = 9
    public static let gridWidth: Int = 3
    public static let gridHeight: Int = 3
    public static let maxCustomStops: Int = 8
    public static let presetCount: Int = 8
    public static let defaultPowerLimitMa: UInt16 = 370
    public static let minPowerLimitMa: UInt16 = 50
    public static let maxPowerLimitMa: UInt16 = 370
    public static let defaultBatteryCapacityMah: UInt16 = 5000
    public static let defaultLowBatteryMv: UInt16 = 3200
    public static let centerLedIndex: Int = 4

    /// Physical `(x, y)` grid coordinates for each LED in daisy-chain wire order (`0..9` = LED9..LED1).
    /// `x`: 0 = left, 1 = middle, 2 = right; `y`: 0 = top, 1 = middle, 2 = bottom.
    public static let ledCoords: [(x: Int, y: Int)] = [
        (2, 2), // idx 0: LED9 (bottom-right)
        (2, 1), // idx 1: LED8 (mid-right)
        (2, 0), // idx 2: LED7 (top-right)
        (1, 0), // idx 3: LED6 (top-mid)
        (1, 1), // idx 4: LED5 (center)
        (1, 2), // idx 5: LED4 (bottom-mid)
        (0, 2), // idx 6: LED3 (bottom-left)
        (0, 1), // idx 7: LED2 (mid-left)
        (0, 0), // idx 8: LED1 (top-left)
    ]

    /// PCB silkscreen designators indexed by daisy-chain wire index (`0..9`).
    public static let ledDesignators: [String] = [
        "LED9", "LED8", "LED7", "LED6", "LED5", "LED4", "LED3", "LED2", "LED1",
    ]

    /// Wire indices ordered left-to-right, top-to-bottom for 3x3 visual grid layout.
    public static let rowMajorWireIndices: [Int] = [
        8, 3, 2, // y = 0: LED1, LED6, LED7
        7, 4, 1, // y = 1: LED2, LED5, LED8
        6, 5, 0, // y = 2: LED3, LED4, LED9
    ]

    /// Map physical `(x, y)` coordinates (`0..2`, `0..2`) to daisy-chain wire index (`0..8`).
    public static func xyToIndex(x: Int, y: Int) -> Int? {
        switch (x, y) {
        case (0, 0): return 8 // LED1
        case (1, 0): return 3 // LED6
        case (2, 0): return 2 // LED7
        case (0, 1): return 7 // LED2
        case (1, 1): return 4 // LED5
        case (2, 1): return 1 // LED8
        case (0, 2): return 6 // LED3
        case (1, 2): return 5 // LED4
        case (2, 2): return 0 // LED9
        default: return nil
        }
    }

    /// Map daisy-chain wire index (`0..8`) to physical `(x, y)` grid coordinates.
    public static func indexToXY(_ index: Int) -> (x: Int, y: Int)? {
        guard index >= 0 && index < ledCount else { return nil }
        return ledCoords[index]
    }

    /// Map daisy-chain wire index (`0..8`) to silkscreen designator (`"LED9"`..`"LED1"`).
    public static func indexToDesignator(_ index: Int) -> String? {
        guard index >= 0 && index < ledCount else { return nil }
        return ledDesignators[index]
    }
}

// MARK: - Color Model

/// 4-channel RGBW pixel matching `bulb_core::Rgbw`.
public struct Rgbw: Codable, Equatable, Hashable, Sendable {
    public var r: UInt8
    public var g: UInt8
    public var b: UInt8
    public var w: UInt8

    public init(r: UInt8, g: UInt8, b: UInt8, w: UInt8 = 0) {
        self.r = r
        self.g = g
        self.b = b
        self.w = w
    }

    public static let black = Rgbw(r: 0, g: 0, b: 0, w: 0)
    public static let warmWhite = Rgbw(r: 24, g: 8, b: 0, w: 255)
    public static let coolWhite = Rgbw(r: 120, g: 165, b: 255, w: 190)

    // The board reports RGBW. Match the RGB tints emitted by the
    // temperature control, even when the white LED level has changed.
    private static let temperatures: [Rgbw: UInt16] = {
        var lookup: [Rgbw: UInt16] = [
            Rgbw(r: warmWhite.r, g: warmWhite.g, b: warmWhite.b): 2800,
            Rgbw(r: coolWhite.r, g: coolWhite.g, b: coolWhite.b): 6500,
            Rgbw(r: 40, g: 12, b: 0): 2400,
            Rgbw(r: 140, g: 170, b: 255): 6000,
        ]
        for k in stride(from: UInt16(1800), through: 6500, by: 50) {
            var tint = BulbCoreBridge.kelvinToRgbw(k)
            tint.w = 0
            lookup[tint] = k
        }
        return lookup
    }()

    var whiteTemperature: UInt16? {
        self == .black ? nil : Self.temperatures[Rgbw(r: r, g: g, b: b)]
    }

    /// SwiftUI preview color computed via Rust `bulb_picker_preview`.
    public var previewColor: Color {
        let rgb = BulbCoreBridge.pickerRGB(self)
        return Color(red: rgb.r, green: rgb.g, blue: rgb.b)
    }

    /// Approximate brightness luminance (0.0...1.0) for ambient background tinting.
    public var previewLuminance: Double {
        let rgb = BulbCoreBridge.pickerRGB(self)
        return 0.2126 * rgb.r + 0.7152 * rgb.g + 0.0722 * rgb.b
    }

    /// Compact hex representation (`#rrggbb` or `#rrggbbww`).
    public var hexString: String {
        if w == 0 {
            return String(format: "#%02x%02x%02x", r, g, b)
        }
        return String(format: "#%02x%02x%02x%02x", r, g, b, w)
    }

    var driveHex: String { String(format: "#%02X%02X%02X%02X", r, g, b, w) }

    init?(driveHex: String) {
        let digits = driveHex.hasPrefix("#") ? String(driveHex.dropFirst()) : driveHex
        guard [6, 8].contains(digits.count), digits.allSatisfy(\.isHexDigit),
              let bytes = BulbCoreBridge.hexToData(digits) else { return nil }
        self.init(r: bytes[0], g: bytes[1], b: bytes[2], w: bytes.count == 4 ? bytes[3] : 0)
    }
}

struct PickerHSV: Equatable {
    var h: UInt16
    var s: UInt8
    var v: UInt8
}

// MARK: - Patterns & Custom Modes

/// Built-in animated lighting patterns matching `bulb_core::BuiltinPattern`.
public enum BuiltinPattern: String, CaseIterable, Codable, Equatable, Hashable, Sendable, Identifiable {
    case solid
    case fire
    case candle
    case breathe
    case twinkle
    case rainbow
    case aurora
    case christmas
    case snowfall

    public var id: String { rawValue }

    /// Numeric pattern ID matching `BuiltinPattern::id()` in Rust (`0..=8`).
    public var patternID: UInt8 {
        switch self {
        case .solid: return 0
        case .fire: return 1
        case .candle: return 2
        case .breathe: return 3
        case .twinkle: return 4
        case .rainbow: return 5
        case .aurora: return 6
        case .christmas: return 7
        case .snowfall: return 8
        }
    }

    /// The 8 animated patterns displayed in the 2x4 Patterns grid.
    public static let animatedCases: [BuiltinPattern] = [
        .fire, .candle, .breathe, .twinkle,
        .rainbow, .aurora, .christmas, .snowfall,
    ]

    public var displayName: String {
        switch self {
        case .solid: return "Solid"
        case .fire: return "Fire"
        case .candle: return "Candle"
        case .breathe: return "Breathe"
        case .twinkle: return "Twinkle"
        case .rainbow: return "Rainbow"
        case .aurora: return "Aurora"
        case .christmas: return "Holiday"
        case .snowfall: return "Snow"
        }
    }

    public var symbolName: String {
        switch self {
        case .solid: return "circle.fill"
        case .fire: return "flame.fill"
        case .candle: return "flame"
        case .breathe: return "wind"
        case .twinkle: return "sparkle"
        case .rainbow: return "rainbow"
        case .aurora: return "sparkles"
        case .christmas: return "tree.fill"
        case .snowfall: return "snowflake"
        }
    }

    public var tileGradient: [Color] {
        switch self {
        case .solid:
            return [Color(red: 1.0, green: 0.85, blue: 0.65), Color(red: 0.9, green: 0.65, blue: 0.35)]
        case .fire:
            return [Color(red: 1.0, green: 0.25, blue: 0.05), Color(red: 1.0, green: 0.72, blue: 0.12)]
        case .candle:
            return [Color(red: 0.92, green: 0.45, blue: 0.08), Color(red: 1.0, green: 0.86, blue: 0.55)]
        case .breathe:
            return [Color(red: 0.95, green: 0.22, blue: 0.35), Color(red: 0.52, green: 0.12, blue: 0.48)]
        case .twinkle:
            return [Color(red: 0.12, green: 0.24, blue: 0.58), Color(red: 0.65, green: 0.80, blue: 1.0)]
        case .rainbow:
            return [
                Color(red: 1.0, green: 0.22, blue: 0.28),
                Color(red: 1.0, green: 0.82, blue: 0.12),
                Color(red: 0.15, green: 0.88, blue: 0.45),
                Color(red: 0.22, green: 0.52, blue: 1.0),
            ]
        case .aurora:
            return [Color(red: 0.0, green: 0.86, blue: 0.58), Color(red: 0.52, green: 0.18, blue: 0.95)]
        case .christmas:
            return [Color(red: 0.92, green: 0.12, blue: 0.12), Color(red: 0.08, green: 0.72, blue: 0.24)]
        case .snowfall:
            return [Color(red: 0.10, green: 0.38, blue: 0.84), Color(red: 0.75, green: 0.90, blue: 1.0)]
        }
    }
}

/// Adjustable parameters for built-in patterns matching `bulb_core::PatternParams`.
public struct PatternParams: Codable, Equatable, Hashable, Sendable {
    public var speed: UInt8
    public var intensity: UInt8
    public var primary: Rgbw
    public var secondary: Rgbw

    public init(speed: UInt8, intensity: UInt8, primary: Rgbw, secondary: Rgbw) {
        self.speed = speed
        self.intensity = intensity
        self.primary = primary
        self.secondary = secondary
    }

    public static var `default`: PatternParams {
        BulbCoreBridge.defaultPatternParams(for: .fire)
    }
}

/// Transition behavior between consecutive stops of a custom color sequence.
public enum TransitionMode: String, CaseIterable, Codable, Equatable, Hashable, Sendable, Identifiable {
    case snap
    case fade
    case ripple
    case sparkle

    public var id: String { rawValue }

    public var symbolName: String {
        switch self {
        case .snap: return "bolt.fill"
        case .fade: return "circle.lefthalf.filled"
        case .ripple: return "dot.radiowaves.left.and.right"
        case .sparkle: return "sparkles"
        }
    }

    public var shortLabel: String {
        switch self {
        case .snap: return "Snap"
        case .fade: return "Fade"
        case .ripple: return "Ripple"
        case .sparkle: return "Sparkle"
        }
    }
}

/// Motion overlay for a custom 3x3 per-LED painted pattern.
public enum PaintMotion: String, CaseIterable, Codable, Equatable, Hashable, Sendable, Identifiable {
    case `static` = "static"
    case breathe
    case shimmer
    case rotate

    public var id: String { rawValue }

    public var symbolName: String {
        switch self {
        case .static: return "stop.circle.fill"
        case .breathe: return "wind"
        case .shimmer: return "sparkles"
        case .rotate: return "arrow.2.circlepath"
        }
    }

    public var shortLabel: String {
        switch self {
        case .static: return "Still"
        case .breathe: return "Breathe"
        case .shimmer: return "Shimmer"
        case .rotate: return "Rotate"
        }
    }
}

/// One stop in a custom color sequence matching `bulb_core::CustomStop`.
public struct CustomStop: Codable, Equatable, Hashable, Sendable, Identifiable {
    public var color: Rgbw
    /// Duration of this stop in deciseconds (`1...6000`, e.g. `15` = 1.5s).
    public var durationDs: UInt16

    public var id: String {
        "\(color.r)-\(color.g)-\(color.b)-\(color.w)-\(durationDs)"
    }

    public init(color: Rgbw = .warmWhite, durationDs: UInt16 = 15) {
        self.color = color
        self.durationDs = durationDs
    }

    private enum CodingKeys: String, CodingKey {
        case color
        case durationDs = "duration_ds"
    }
}

/// User-authored pattern matching `bulb_core::CustomPattern` (`#[serde(tag = "kind", rename_all = "snake_case")]`).
public enum CustomPattern: Equatable, Hashable, Sendable {
    case sequence(stops: [CustomStop], len: UInt8, transition: TransitionMode, speed: UInt8)
    case paint3x3(leds: [Rgbw], motion: PaintMotion, speed: UInt8)

    public static func defaultSequence() -> CustomPattern {
        var stops = Array(repeating: CustomStop(), count: BulbHardware.maxCustomStops)
        let colors = BulbCoreBridge.paletteSwatches()
        for (index, swatch) in [3, 4, 13, 17].enumerated() {
            stops[index] = CustomStop(color: colors[swatch], durationDs: 10)
        }
        return .sequence(stops: stops, len: 4, transition: .fade, speed: 116)
    }

    public static func defaultPaint3x3() -> CustomPattern {
        let colors = BulbCoreBridge.paletteSwatches()
        let leds = (0..<BulbHardware.ledCount).map { i in
            colors[i == BulbHardware.centerLedIndex ? 5 : (i.isMultiple(of: 2) ? 3 : 6)]
        }
        return .paint3x3(leds: leds, motion: .shimmer, speed: 128)
    }

    /// Normalize a stop array to exact fixed length 8 expected by Rust `[CustomStop; 8]`.
    public static func normalizedStops(_ input: [CustomStop]) -> [CustomStop] {
        var out = Array(input.prefix(BulbHardware.maxCustomStops))
        while out.count < BulbHardware.maxCustomStops {
            out.append(CustomStop())
        }
        return out
    }

    /// Normalize an LED array to exact fixed length 9 expected by Rust `[Rgbw; 9]`.
    public static func normalizedLeds(_ input: [Rgbw]) -> [Rgbw] {
        var out = Array(input.prefix(BulbHardware.ledCount))
        while out.count < BulbHardware.ledCount {
            out.append(.black)
        }
        return out
    }
}

extension CustomPattern: Codable {
    private enum CodingKeys: String, CodingKey {
        case kind
        case stops
        case len
        case transition
        case speed
        case leds
        case motion
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let kind = try container.decode(String.self, forKey: .kind)
        switch kind {
        case "sequence":
            let rawStops = try container.decode([CustomStop].self, forKey: .stops)
            let len = try container.decode(UInt8.self, forKey: .len)
            let transition = try container.decode(TransitionMode.self, forKey: .transition)
            let speed = try container.decode(UInt8.self, forKey: .speed)
            self = .sequence(
                stops: Self.normalizedStops(rawStops),
                len: min(max(len, 1), UInt8(BulbHardware.maxCustomStops)),
                transition: transition,
                speed: speed
            )
        case "paint3x3":
            let rawLeds = try container.decode([Rgbw].self, forKey: .leds)
            let motion = try container.decode(PaintMotion.self, forKey: .motion)
            let speed = try container.decode(UInt8.self, forKey: .speed)
            self = .paint3x3(leds: Self.normalizedLeds(rawLeds), motion: motion, speed: speed)
        default:
            throw DecodingError.dataCorruptedError(
                forKey: .kind,
                in: container,
                debugDescription: "Unknown CustomPattern kind '\(kind)'"
            )
        }
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case let .sequence(stops, len, transition, speed):
            try container.encode("sequence", forKey: .kind)
            try container.encode(Self.normalizedStops(stops), forKey: .stops)
            let clampedLen = min(max(len, 1), UInt8(BulbHardware.maxCustomStops))
            try container.encode(clampedLen, forKey: .len)
            try container.encode(transition, forKey: .transition)
            try container.encode(speed, forKey: .speed)
        case let .paint3x3(leds, motion, speed):
            try container.encode("paint3x3", forKey: .kind)
            try container.encode(Self.normalizedLeds(leds), forKey: .leds)
            try container.encode(motion, forKey: .motion)
            try container.encode(speed, forKey: .speed)
        }
    }
}

/// Active illumination mode matching `bulb_core::LightMode` (`#[serde(tag = "kind", rename_all = "snake_case")]`).
public enum LightMode: Equatable, Hashable, Sendable {
    case solid(color: Rgbw)
    case builtin(pattern: BuiltinPattern, params: PatternParams)
    case custom(custom: CustomPattern)
    /// A mode, pattern, transition or motion from a newer version. No `BulbCommand` can hold it.
    case unknown
}

extension LightMode: Codable {
    private enum CodingKeys: String, CodingKey {
        case kind
        case color
        case pattern
        case params
        case custom
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let kind = try container.decode(String.self, forKey: .kind)
        // As in Rust, anything this version can't read is a newer mode.
        self = (try? Self.known(kind, in: container)) ?? .unknown
    }

    private static func known(_ kind: String, in container: KeyedDecodingContainer<CodingKeys>) throws -> LightMode? {
        switch kind {
        case "solid":
            return .solid(color: try container.decode(Rgbw.self, forKey: .color))
        case "builtin":
            return .builtin(
                pattern: try container.decode(BuiltinPattern.self, forKey: .pattern),
                params: try container.decode(PatternParams.self, forKey: .params)
            )
        case "custom":
            return .custom(custom: try container.decode(CustomPattern.self, forKey: .custom))
        default:
            return nil
        }
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case let .solid(color):
            try container.encode("solid", forKey: .kind)
            try container.encode(color, forKey: .color)
        case let .builtin(pattern, params):
            try container.encode("builtin", forKey: .kind)
            try container.encode(pattern, forKey: .pattern)
            try container.encode(params, forKey: .params)
        case let .custom(custom):
            try container.encode("custom", forKey: .kind)
            try container.encode(custom, forKey: .custom)
        case .unknown:
            try container.encode("unknown", forKey: .kind)
        }
    }
}

// MARK: - Sleep, Presets, State, Telemetry

/// Daily auto-on / auto-sleep schedule matching `bulb_core::DailySchedule`.
public struct DailySchedule: Codable, Equatable, Hashable, Sendable {
    public var enabled: Bool
    public var onMinute: UInt16
    public var offMinute: UInt16

    public init(enabled: Bool = false, onMinute: UInt16 = 17 * 60, offMinute: UInt16 = 23 * 60) {
        self.enabled = enabled
        self.onMinute = onMinute
        self.offMinute = offMinute
    }

    private enum CodingKeys: String, CodingKey {
        case enabled
        case onMinute = "on_minute"
        case offMinute = "off_minute"
    }
}

/// Configurable sleep, fade-out, schedule, and battery-protection settings matching `bulb_core::SleepConfig`.
public struct SleepConfig: Codable, Equatable, Hashable, Sendable {
    public var timerMins: UInt16
    public var fadeOutSecs: UInt16
    public var schedule: DailySchedule
    public var lowBatteryMv: UInt16
    public var wakeOnButton: Bool
    public var bleWakeIntervalSecs: UInt16

    public init(
        timerMins: UInt16 = 0,
        fadeOutSecs: UInt16 = 30,
        schedule: DailySchedule = DailySchedule(),
        lowBatteryMv: UInt16 = BulbHardware.defaultLowBatteryMv,
        wakeOnButton: Bool = true,
        bleWakeIntervalSecs: UInt16 = 30
    ) {
        self.timerMins = timerMins
        self.fadeOutSecs = fadeOutSecs
        self.schedule = schedule
        self.lowBatteryMv = lowBatteryMv
        self.wakeOnButton = wakeOnButton
        self.bleWakeIntervalSecs = bleWakeIntervalSecs
    }

    private enum CodingKeys: String, CodingKey {
        case timerMins = "timer_mins"
        case fadeOutSecs = "fade_out_secs"
        case schedule
        case lowBatteryMv = "low_battery_mv"
        case wakeOnButton = "wake_on_button"
        case bleWakeIntervalSecs = "ble_wake_interval_secs"
    }
}

/// One storable favorite preset slot (`0..7`) matching `bulb_core::PresetSlot`.
public struct PresetSlot: Codable, Equatable, Hashable, Sendable {
    public var occupied: Bool
    public var mode: LightMode
    public var brightness: UInt8

    public init(occupied: Bool = false, mode: LightMode = .solid(color: .warmWhite), brightness: UInt8 = 200) {
        self.occupied = occupied
        self.mode = mode
        self.brightness = brightness
    }
}

/// Full canonical bulb state matching `bulb_core::BulbState`.
public struct BulbState: Codable, Equatable, Hashable, Sendable {
    public var power: Bool
    public var brightness: UInt8
    public var mode: LightMode
    public var sleep: SleepConfig
    public var activePreset: UInt8?
    public var powerLimitMa: UInt16
    public var batteryCapacityMah: UInt16
    public var name: String

    public init(
        power: Bool = true,
        brightness: UInt8 = 200,
        mode: LightMode = .solid(color: .warmWhite),
        sleep: SleepConfig = SleepConfig(),
        activePreset: UInt8? = nil,
        powerLimitMa: UInt16 = BulbHardware.defaultPowerLimitMa,
        batteryCapacityMah: UInt16 = BulbHardware.defaultBatteryCapacityMah,
        name: String = "Christmas Bulb"
    ) {
        self.power = power
        self.brightness = brightness
        self.mode = mode
        self.sleep = sleep
        self.activePreset = activePreset
        self.powerLimitMa = powerLimitMa
        self.batteryCapacityMah = batteryCapacityMah
        self.name = name
    }

    private enum CodingKeys: String, CodingKey {
        case power
        case brightness
        case mode
        case sleep
        case activePreset = "active_preset"
        case powerLimitMa = "power_limit_ma"
        case batteryCapacityMah = "battery_capacity_mah"
        case name
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.power = try c.decode(Bool.self, forKey: .power)
        self.brightness = try c.decode(UInt8.self, forKey: .brightness)
        self.mode = try c.decode(LightMode.self, forKey: .mode)
        self.sleep = try c.decode(SleepConfig.self, forKey: .sleep)
        self.activePreset = try c.decodeIfPresent(UInt8.self, forKey: .activePreset)
        self.powerLimitMa = try c.decode(UInt16.self, forKey: .powerLimitMa)
        self.batteryCapacityMah = try c.decode(UInt16.self, forKey: .batteryCapacityMah)
        self.name = try c.decode(String.self, forKey: .name)
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(power, forKey: .power)
        try c.encode(brightness, forKey: .brightness)
        try c.encode(mode, forKey: .mode)
        try c.encode(sleep, forKey: .sleep)
        if let activePreset {
            try c.encode(activePreset, forKey: .activePreset)
        } else {
            try c.encodeNil(forKey: .activePreset)
        }
        try c.encode(powerLimitMa, forKey: .powerLimitMa)
        try c.encode(batteryCapacityMah, forKey: .batteryCapacityMah)
        try c.encode(name, forKey: .name)
    }
}

/// Live device telemetry matching `bulb_core::DeviceTelemetry`.
public struct DeviceTelemetry: Codable, Equatable, Hashable, Sendable {
    public var batteryMv: UInt16
    public var batteryPct: UInt8
    public var charging: Bool
    public var estimatedMa: UInt16
    public var estimatedRuntimeMins: UInt16
    public var standbyRuntime: Bool?
    public var uptimeSecs: UInt32
    public var sleepRemainingSecs: UInt32
    public var isSleeping: Bool
    public var clockSynced: Bool
    public var localMinuteOfDay: UInt16
    public var fwMajor: UInt8
    public var fwMinor: UInt8
    public var fwPatch: UInt8
    public var hwRev: UInt8
    /// Current into the battery while on USB power. `nil` on battery, or if not reported.
    public var chargeMa: UInt16?
    /// Minutes until the battery is full, `0` once it is. `nil` on battery, or if not known.
    public var fullInMins: UInt16?

    public init(
        batteryMv: UInt16 = 4050,
        batteryPct: UInt8 = 91,
        charging: Bool = false,
        estimatedMa: UInt16 = 165,
        estimatedRuntimeMins: UInt16 = 1650,
        uptimeSecs: UInt32 = 0,
        sleepRemainingSecs: UInt32 = 0,
        isSleeping: Bool = false,
        clockSynced: Bool = false,
        localMinuteOfDay: UInt16 = 0,
        fwMajor: UInt8 = 0,
        fwMinor: UInt8 = 1,
        fwPatch: UInt8 = 0,
        hwRev: UInt8 = 1,
        chargeMa: UInt16? = nil,
        fullInMins: UInt16? = nil,
        standbyRuntime: Bool? = nil
    ) {
        self.batteryMv = batteryMv
        self.batteryPct = batteryPct
        self.charging = charging
        self.estimatedMa = estimatedMa
        self.estimatedRuntimeMins = estimatedRuntimeMins
        self.uptimeSecs = uptimeSecs
        self.sleepRemainingSecs = sleepRemainingSecs
        self.isSleeping = isSleeping
        self.clockSynced = clockSynced
        self.localMinuteOfDay = localMinuteOfDay
        self.fwMajor = fwMajor
        self.fwMinor = fwMinor
        self.fwPatch = fwPatch
        self.hwRev = hwRev
        self.chargeMa = chargeMa
        self.fullInMins = fullInMins
        self.standbyRuntime = standbyRuntime
    }

    private enum CodingKeys: String, CodingKey {
        case batteryMv = "battery_mv"
        case batteryPct = "battery_pct"
        case charging
        case estimatedMa = "estimated_ma"
        case standbyRuntime = "standby_runtime"
        case estimatedRuntimeMins = "estimated_runtime_mins"
        case uptimeSecs = "uptime_secs"
        case sleepRemainingSecs = "sleep_remaining_secs"
        case isSleeping = "is_sleeping"
        case clockSynced = "clock_synced"
        case localMinuteOfDay = "local_minute_of_day"
        case fwMajor = "fw_major"
        case fwMinor = "fw_minor"
        case fwPatch = "fw_patch"
        case hwRev = "hw_rev"
        case chargeMa = "charge_ma"
        case fullInMins = "full_in_mins"
    }

    /// Label and value for how long the battery lasts, or takes to fill up while on USB power.
    /// Matches `bulb_core::text_cmd::battery_time`.
    public var batteryTime: (label: String, value: String) {
        if charging {
            guard let fullInMins else { return ("Time to full", "—") }
            if fullInMins == 0 { return ("Time to full", "Full") }
            let current = chargeMa.map { " (\($0) mA)" } ?? ""
            return ("Time to full", "~\(Self.format(minutes: fullInMins))\(current)")
        }
        if standbyRuntime == true {
            let time = estimatedRuntimeMins >= 45 * 1440 ? "45+ days" : "~\(Self.format(minutes: estimatedRuntimeMins))"
            return ("Standby after disconnect", time)
        }
        if isSleeping || estimatedRuntimeMins == .max { return ("Estimated runtime", "—") }
        return ("Estimated runtime", "~\(Self.format(minutes: estimatedRuntimeMins))")
    }

    /// Format an estimated time without more precision than it has: `45m`, `1h 40m`, `17h`, `7 days`.
    static func format(minutes: UInt16) -> String {
        let minutes = Int(minutes)
        let tens = (minutes + 5) / 10
        let hours = (minutes + 30) / 60
        if minutes < 60 { return "\(minutes)m" }
        if tens < 60 { return tens % 6 == 0 ? "\(tens / 6)h" : "\(tens / 6)h \(tens % 6)0m" }
        return hours < 48 ? "\(hours)h" : "\((hours + 12) / 24) days"
    }

    /// SF Symbol matching battery charge level & charging status.
    public var batterySymbolName: String {
        if charging {
            return "battery.100.bolt"
        }
        switch batteryPct {
        case 85...100: return "battery.100"
        case 60..<85: return "battery.75"
        case 35..<60: return "battery.50"
        case 12..<35: return "battery.25"
        default: return "battery.0"
        }
    }
}

// MARK: - BLE GATT Control Commands

/// Control commands matching `bulb_core::Command` (`#[serde(tag = "cmd", rename_all = "snake_case")]`).
public enum BulbCommand: Equatable, Hashable, Sendable {
    case setPower(on: Bool)
    case setBrightness(brightness: UInt8)
    case setSolidColor(color: Rgbw)
    case setBuiltinPattern(pattern: BuiltinPattern, params: PatternParams)
    case setCustomPattern(custom: CustomPattern)
    case setSleepConfig(sleep: SleepConfig)
    case sleepNow(fadeOutSecs: UInt16)
    case wake
    case syncClock(localMinuteOfDay: UInt16, unixSecs: UInt64)
    case setName(name: String)
    case savePreset(slot: UInt8)
    case recallPreset(slot: UInt8)
    case identify
    case setPowerLimit(limitMa: UInt16)
    case setBatteryCapacity(capacityMah: UInt16)
    case requestState
}

extension BulbCommand: Codable {
    private enum CodingKeys: String, CodingKey {
        case cmd
        case on
        case brightness
        case color
        case pattern
        case params
        case custom
        case sleep
        case fadeOutSecs = "fade_out_secs"
        case localMinuteOfDay = "local_minute_of_day"
        case unixSecs = "unix_secs"
        case name
        case slot
        case limitMa = "limit_ma"
        case capacityMah = "capacity_mah"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let cmd = try c.decode(String.self, forKey: .cmd)
        switch cmd {
        case "set_power":
            self = .setPower(on: try c.decode(Bool.self, forKey: .on))
        case "set_brightness":
            self = .setBrightness(brightness: try c.decode(UInt8.self, forKey: .brightness))
        case "set_solid_color":
            self = .setSolidColor(color: try c.decode(Rgbw.self, forKey: .color))
        case "set_builtin_pattern":
            self = .setBuiltinPattern(
                pattern: try c.decode(BuiltinPattern.self, forKey: .pattern),
                params: try c.decode(PatternParams.self, forKey: .params)
            )
        case "set_custom_pattern":
            self = .setCustomPattern(custom: try c.decode(CustomPattern.self, forKey: .custom))
        case "set_sleep_config":
            self = .setSleepConfig(sleep: try c.decode(SleepConfig.self, forKey: .sleep))
        case "sleep_now":
            self = .sleepNow(fadeOutSecs: try c.decode(UInt16.self, forKey: .fadeOutSecs))
        case "wake":
            self = .wake
        case "sync_clock":
            self = .syncClock(
                localMinuteOfDay: try c.decode(UInt16.self, forKey: .localMinuteOfDay),
                unixSecs: try c.decode(UInt64.self, forKey: .unixSecs)
            )
        case "set_name":
            self = .setName(name: try c.decode(String.self, forKey: .name))
        case "save_preset":
            self = .savePreset(slot: try c.decode(UInt8.self, forKey: .slot))
        case "recall_preset":
            self = .recallPreset(slot: try c.decode(UInt8.self, forKey: .slot))
        case "identify":
            self = .identify
        case "set_power_limit":
            self = .setPowerLimit(limitMa: try c.decode(UInt16.self, forKey: .limitMa))
        case "set_battery_capacity":
            self = .setBatteryCapacity(capacityMah: try c.decode(UInt16.self, forKey: .capacityMah))
        case "request_state":
            self = .requestState
        default:
            throw DecodingError.dataCorruptedError(
                forKey: .cmd,
                in: c,
                debugDescription: "Unknown BulbCommand cmd '\(cmd)'"
            )
        }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case let .setPower(on):
            try c.encode("set_power", forKey: .cmd)
            try c.encode(on, forKey: .on)
        case let .setBrightness(brightness):
            try c.encode("set_brightness", forKey: .cmd)
            try c.encode(brightness, forKey: .brightness)
        case let .setSolidColor(color):
            try c.encode("set_solid_color", forKey: .cmd)
            try c.encode(color, forKey: .color)
        case let .setBuiltinPattern(pattern, params):
            try c.encode("set_builtin_pattern", forKey: .cmd)
            try c.encode(pattern, forKey: .pattern)
            try c.encode(params, forKey: .params)
        case let .setCustomPattern(custom):
            try c.encode("set_custom_pattern", forKey: .cmd)
            try c.encode(custom, forKey: .custom)
        case let .setSleepConfig(sleep):
            try c.encode("set_sleep_config", forKey: .cmd)
            try c.encode(sleep, forKey: .sleep)
        case let .sleepNow(fadeOutSecs):
            try c.encode("sleep_now", forKey: .cmd)
            try c.encode(fadeOutSecs, forKey: .fadeOutSecs)
        case .wake:
            try c.encode("wake", forKey: .cmd)
        case let .syncClock(localMinuteOfDay, unixSecs):
            try c.encode("sync_clock", forKey: .cmd)
            try c.encode(localMinuteOfDay, forKey: .localMinuteOfDay)
            try c.encode(unixSecs, forKey: .unixSecs)
        case let .setName(name):
            try c.encode("set_name", forKey: .cmd)
            try c.encode(name, forKey: .name)
        case let .savePreset(slot):
            try c.encode("save_preset", forKey: .cmd)
            try c.encode(slot, forKey: .slot)
        case let .recallPreset(slot):
            try c.encode("recall_preset", forKey: .cmd)
            try c.encode(slot, forKey: .slot)
        case .identify:
            try c.encode("identify", forKey: .cmd)
        case let .setPowerLimit(limitMa):
            try c.encode("set_power_limit", forKey: .cmd)
            try c.encode(limitMa, forKey: .limitMa)
        case let .setBatteryCapacity(capacityMah):
            try c.encode("set_battery_capacity", forKey: .cmd)
            try c.encode(capacityMah, forKey: .capacityMah)
        case .requestState:
            try c.encode("request_state", forKey: .cmd)
        }
    }
}

// MARK: - Text Command Result

/// Result returned by Rust `bulb_core::text_cmd::execute_text_on_sim` / `bulb_sim_exec_text_cmd`.
public struct TextResult: Codable, Equatable, Sendable {
    public var ok: Bool
    public var message: String
    public var gattHex: String?
    public var state: BulbState
    public var telemetry: DeviceTelemetry
    public var frame: [Rgbw]

    public init(
        ok: Bool,
        message: String,
        gattHex: String?,
        state: BulbState,
        telemetry: DeviceTelemetry,
        frame: [Rgbw]
    ) {
        self.ok = ok
        self.message = message
        self.gattHex = gattHex
        self.state = state
        self.telemetry = telemetry
        self.frame = frame
    }

    private enum CodingKeys: String, CodingKey {
        case ok
        case message
        case gattHex = "gatt_hex"
        case state
        case telemetry
        case frame
    }
}
