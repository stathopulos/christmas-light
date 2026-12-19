import Combine
import Foundation
import SwiftUI

// MARK: - Navigation & Console Models

public enum BulbTab: String, CaseIterable, Identifiable, Sendable {
    case color
    case patterns
    case builder
    case sleep

    public var id: String { rawValue }

    public var title: String {
        switch self {
        case .color: return "Color"
        case .patterns: return "Patterns"
        case .builder: return "Build"
        case .sleep: return "Sleep"
        }
    }

    public var symbolName: String {
        switch self {
        case .color: return "paintpalette.fill"
        case .patterns: return "sparkles"
        case .builder: return "square.grid.3x3.fill"
        case .sleep: return "moon.zzz.fill"
        }
    }
}

public enum ColorSubmode: String, CaseIterable, Identifiable, Sendable {
    case color
    case white

    public var id: String { rawValue }

    public var title: String {
        switch self {
        case .color: return "Color"
        case .white: return "White"
        }
    }

    public var symbolName: String {
        switch self {
        case .color: return "drop.fill"
        case .white: return "thermometer.medium"
        }
    }
}

public enum BuilderSubmode: String, CaseIterable, Identifiable, Sendable {
    case sequence
    case paint3x3

    public var id: String { rawValue }

    public var title: String {
        switch self {
        case .sequence: return "Sequence"
        case .paint3x3: return "3×3 Paint"
        }
    }

    public var symbolName: String {
        switch self {
        case .sequence: return "film.stack"
        case .paint3x3: return "square.grid.3x3.fill"
        }
    }
}

public struct ConsoleEntry: Identifiable, Equatable, Sendable {
    public let id: UUID
    public let timestamp: Date
    public let command: String
    public let ok: Bool
    public let message: String
    public let gattHex: String?

    public init(
        id: UUID = UUID(),
        timestamp: Date = Date(),
        command: String,
        ok: Bool,
        message: String,
        gattHex: String?
    ) {
        self.id = id
        self.timestamp = timestamp
        self.command = command
        self.ok = ok
        self.message = message
        self.gattHex = gattHex
    }
}

// MARK: - BulbViewModel

/// Main SwiftUI view model driving the Rechargeable RGB Christmas Bulb app.
/// Routes every control action through Rust `BulbCoreBridge` binary BLE GATT encoding.
@MainActor
public final class BulbViewModel: ObservableObject {
    // MARK: Transports

    public let simTransport: SimBulbTransport
    public let bleTransport: CoreBluetoothTransport
    public let wsTransport: WsSimTransport

    private var activeTransport: any BulbTransport {
        switch activeTransportKind {
        case .simulator: return simTransport
        case .ble: return bleTransport
        case .wsHub: return wsTransport
        }
    }

    // MARK: Published State

    @Published public var state: BulbState
    @Published public var telemetry: DeviceTelemetry
    @Published public var presets: [PresetSlot]

    @Published public var selectedTab: BulbTab = .color
    @Published public var activeTransportKind: BulbDeviceKind = .simulator
    @Published public var activeDeviceId: String = "sim-1"

    @Published public var simDevices: [BulbDeviceDescriptor] = []
    @Published public var bleDevices: [BulbDeviceDescriptor] = []
    @Published public var wsDevices: [BulbDeviceDescriptor] = []

    @Published public var bleStatus: BulbConnectionStatus = .disconnected
    @Published public var wsStatus: BulbConnectionStatus = .disconnected
    @Published public var wsURLString: String = WsSimTransport.defaultURLString

    @Published public var showLedInspector: Bool = false
    @Published public var showConsoleSheet: Bool = false
    @Published public var consoleHistory: [ConsoleEntry] = []
    @Published public var lastError: String?

    // Independent Color vs White sub-mode UI helpers (never fight each other)
    @Published public var colorSubmode: ColorSubmode = .white
    @Published public var selectedHue: Double = 22.0 / 360.0
    @Published public var selectedSat: Double = 220.0 / 255.0
    @Published public var colorWhiteMix: UInt8 = 0
    @Published public var selectedKelvin: Double = 2800
    @Published public var whiteModeWhiteCh: UInt8 = 255
    @Published public var paletteSwatches: [Rgbw]

    // Custom Pattern Builder draft state
    @Published public var builderSubmode: BuilderSubmode = .sequence
    @Published public var sequenceStops: [CustomStop] = [
        CustomStop(color: Rgbw(r: 255, g: 24, b: 16, w: 0), durationDs: 16),
        CustomStop(color: Rgbw(r: 255, g: 190, b: 10, w: 40), durationDs: 16),
        CustomStop(color: Rgbw(r: 12, g: 230, b: 36, w: 0), durationDs: 16),
    ]
    @Published public var selectedStopIndex: Int = 0
    @Published public var sequenceTransition: TransitionMode = .fade
    @Published public var sequenceSpeed: UInt8 = 128

    @Published public var paintLeds: [Rgbw] = {
        var leds = Array(repeating: Rgbw(r: 12, g: 230, b: 36, w: 0), count: BulbHardware.ledCount)
        leds[BulbHardware.centerLedIndex] = Rgbw(r: 255, g: 190, b: 10, w: 40)
        return leds
    }()
    @Published public var paintMotion: PaintMotion = .shimmer
    @Published public var paintSpeed: UInt8 = 128
    @Published public var selectedBrush: Rgbw = Rgbw(r: 255, g: 24, b: 16, w: 0)

    // Debounce & animation clock
    private let clockStart = Date()
    private var debounceTasks: [String: Task<Void, Never>] = [:]
    private let debounceNanoseconds: UInt64 = 55_000_000 // ~55ms throttle for smooth slider dragging
    private var localIdentifyUntil: Date?
    private var localFadeStart: Date?
    private var localFadeDuration: TimeInterval = 0

    public init(startBackgroundTick: Bool = true) {
        let sim = SimBulbTransport(startTicker: startBackgroundTick)
        let ble = CoreBluetoothTransport()
        let ws = WsSimTransport()

        self.simTransport = sim
        self.bleTransport = ble
        self.wsTransport = ws

        let initialBulb = sim.bulb(for: "sim-1")
        self.state = (try? initialBulb?.state()) ?? BulbState()
        self.telemetry = (try? initialBulb?.telemetry()) ?? DeviceTelemetry()
        self.presets = (try? initialBulb?.presets()) ?? Self.fallbackPresets()
        self.paletteSwatches = BulbCoreBridge.paletteSwatches()
        self.simDevices = sim.devices

        wireTransportCallbacks()
    }

    deinit {
        for task in debounceTasks.values {
            task.cancel()
        }
    }

    private func wireTransportCallbacks() {
        simTransport.onStateUpdate = { [weak self] next in
            guard let self, self.activeTransportKind == .simulator else { return }
            self.applyIncomingState(next)
        }
        simTransport.onTelemetryUpdate = { [weak self] next in
            guard let self, self.activeTransportKind == .simulator else { return }
            self.applyIncomingTelemetry(next)
        }
        simTransport.onDevicesChanged = { [weak self] list in
            self?.simDevices = list
        }

        bleTransport.onStatusChanged = { [weak self] status in
            self?.bleStatus = status
        }
        bleTransport.onDevicesChanged = { [weak self] list in
            self?.bleDevices = list
        }
        bleTransport.onStateUpdate = { [weak self] next in
            guard let self, self.activeTransportKind == .ble else { return }
            self.applyIncomingState(next)
        }
        bleTransport.onTelemetryUpdate = { [weak self] next in
            guard let self, self.activeTransportKind == .ble else { return }
            self.applyIncomingTelemetry(next)
        }

        wsTransport.onStatusChanged = { [weak self] status in
            self?.wsStatus = status
        }
        wsTransport.onDevicesChanged = { [weak self] list in
            self?.wsDevices = list
        }
        wsTransport.onStateUpdate = { [weak self] next in
            guard let self, self.activeTransportKind == .wsHub else { return }
            self.applyIncomingState(next)
        }
        wsTransport.onTelemetryUpdate = { [weak self] next in
            guard let self, self.activeTransportKind == .wsHub else { return }
            self.applyIncomingTelemetry(next)
        }
    }

    private func clearLocalFade() {
        localFadeStart = nil
        localFadeDuration = 0
    }

    private func shouldClearLocalFadeFromRemote() -> Bool {
        guard let start = localFadeStart else { return false }
        return Date().timeIntervalSince(start) > 0.4
    }

    private func applyIncomingTelemetry(_ next: DeviceTelemetry) {
        self.telemetry = next
        if next.isSleeping || (state.power && next.sleepRemainingSecs == 0 && shouldClearLocalFadeFromRemote()) {
            clearLocalFade()
        }
    }

    private func applyIncomingState(_ next: BulbState) {
        var merged = next
        // Preserve in-flight optimistic slider edits while debounced writes are pending
        if debounceTasks["brightness"] != nil {
            merged.brightness = state.brightness
        }
        if debounceTasks["color"] != nil || debounceTasks["pattern_params"] != nil {
            merged.mode = state.mode
        }
        self.state = merged
        if !merged.power || (merged.power && !telemetry.isSleeping && telemetry.sleepRemainingSecs == 0 && shouldClearLocalFadeFromRemote()) {
            clearLocalFade()
        }
        if debounceTasks["color"] == nil {
            syncColorDraftFromState(merged)
        }
        syncBuilderDraftFromState(merged)
    }

    private func syncColorDraftFromState(_ st: BulbState) {
        guard case let .solid(color) = st.mode else { return }
        let rgbMax = max(color.r, max(color.g, color.b))
        if rgbMax > 0 {
            let hsv = color.toHSV()
            if hsv.saturation > 0.02 {
                selectedHue = hsv.hue
            }
            selectedSat = hsv.saturation
            if color.w >= 170 && rgbMax <= 170 {
                whiteModeWhiteCh = color.w
            } else {
                colorWhiteMix = color.w
            }
        } else if color.w > 0 {
            whiteModeWhiteCh = color.w
            colorSubmode = .white
        }
    }

    private func syncBuilderDraftFromState(_ st: BulbState) {
        guard case let .custom(custom) = st.mode else { return }
        switch custom {
        case let .sequence(stops, len, transition, speed):
            let activeCount = max(1, min(Int(len), BulbHardware.maxCustomStops))
            sequenceStops = Array(stops.prefix(activeCount))
            selectedStopIndex = min(selectedStopIndex, max(0, sequenceStops.count - 1))
            sequenceTransition = transition
            sequenceSpeed = speed
        case let .paint3x3(leds, motion, speed):
            paintLeds = CustomPattern.normalizedLeds(leds)
            paintMotion = motion
            paintSpeed = speed
        }
    }

    // MARK: 60fps Rendering & Ambient Color

    /// Compute the live 9-LED frame at `date` directly from Rust `PatternEngine` using live optimistic
    /// state and smooth 60fps fade-out interpolation (no 55ms drag lag or 4Hz fade stutter).
    public func renderFrame(at date: Date = Date()) -> [Rgbw] {
        let elapsedMs = UInt64(max(0, date.timeIntervalSince(clockStart) * 1000.0))
        let identifying = (localIdentifyUntil.map { date < $0 }) ?? false
        let fadeScale: UInt8
        if telemetry.isSleeping {
            fadeScale = 0
        } else if let start = localFadeStart, localFadeDuration > 0 {
            let elapsed = date.timeIntervalSince(start)
            if elapsed >= localFadeDuration {
                fadeScale = 0
            } else {
                let remaining = max(0.0, 1.0 - elapsed / localFadeDuration)
                fadeScale = UInt8(min(max((remaining * 255.0).rounded(), 0.0), 255.0))
            }
        } else if activeTransportKind == .simulator, let bulb = simTransport.bulb() {
            // Timer and schedule fades start inside Rust. Keep rendering optimistic edits.
            fadeScale = bulb.fadeScale
        } else {
            fadeScale = 255
        }
        return (try? BulbCoreBridge.renderFrame(
            state: state,
            timeMs: elapsedMs,
            identify: identifying,
            fadeScale: fadeScale
        )) ?? Array(repeating: .black, count: BulbHardware.ledCount)
    }

    /// Average ambient preview color across the current frame for subtly tinting the background.
    public func ambientGlowColor(for frame: [Rgbw]) -> Color {
        guard state.power, !telemetry.isSleeping, !frame.isEmpty else {
            return Color(red: 0.08, green: 0.11, blue: 0.18)
        }
        var rSum = 0.0
        var gSum = 0.0
        var bSum = 0.0
        for px in frame {
            let c = BulbCoreBridge.rgbwToPreviewColor(px)
            rSum += c.r
            gSum += c.g
            bSum += c.b
        }
        let n = Double(frame.count)
        return Color(red: rSum / n, green: gSum / n, blue: bSum / n)
    }

    /// Current solid color (or primary color of active pattern) for the Color tab controls.
    public var currentPrimaryColor: Rgbw {
        switch state.mode {
        case let .solid(color):
            return color
        case let .builtin(_, params):
            return params.primary
        case let .custom(custom):
            switch custom {
            case let .sequence(stops, _, _, _):
                return stops.first?.color ?? .warmWhite
            case let .paint3x3(leds, _, _):
                return leds[safe: BulbHardware.centerLedIndex] ?? .warmWhite
            }
        }
    }

    /// Active builtin pattern if in builtin mode, else nil.
    public var activeBuiltinPattern: BuiltinPattern? {
        if case let .builtin(pattern, _) = state.mode {
            return pattern
        }
        return nil
    }

    /// Active builtin pattern params (falls back to Fire defaults when not in builtin mode).
    public var activePatternParams: PatternParams {
        if case let .builtin(_, params) = state.mode {
            return params
        }
        return BulbCoreBridge.defaultPatternParams(for: .fire)
    }

    public var isScanningBLE: Bool {
        bleStatus == .scanning
    }

    public var activeDeviceLabel: String {
        state.name.isEmpty ? "Christmas Bulb" : state.name
    }

    // MARK: Core GATT Dispatch (Immediate or Debounced)

    private func cancelSupersededWrites(for command: BulbCommand) {
        let keys: [String]
        switch command {
        case .setSleepConfig: keys = ["sleep_cfg"]
        case .setBrightness: keys = ["brightness"]
        case .setPowerLimit: keys = ["power_limit"]
        case .setSolidColor, .setBuiltinPattern, .setCustomPattern:
            keys = ["color", "pattern_params", "custom_seq", "custom_paint"]
        default: return
        }
        for key in keys {
            debounceTasks.removeValue(forKey: key)?.cancel()
        }
    }

    public func sendCommand(_ command: BulbCommand, debounceKey: String? = nil) {
        cancelSupersededWrites(for: command)
        let kind = activeTransportKind
        let id = activeDeviceId
        if let key = debounceKey {
            debounceTasks.removeValue(forKey: key)?.cancel()
        }
        let task = Task { [weak self] in
            if let key = debounceKey {
                try? await Task.sleep(nanoseconds: self?.debounceNanoseconds ?? 55_000_000)
                guard !Task.isCancelled else { return }
                self?.debounceTasks[key] = nil
            }
            guard let self, self.activeTransportKind == kind, self.activeDeviceId == id,
                  self.activeTransport.activeDeviceId == id else { return }
            await self.dispatchGatt(command)
        }
        if let key = debounceKey {
            debounceTasks[key] = task
        }
    }

    /// Async direct send (awaits GATT write completion — ideal for deterministic tests and sequential ops).
    public func sendCommandNow(_ command: BulbCommand) async {
        cancelSupersededWrites(for: command)
        await dispatchGatt(command)
    }

    private func dispatchGatt(_ command: BulbCommand) async {
        do {
            let gattBytes = try BulbCoreBridge.encodeCommand(command)
            try await activeTransport.writeGattCommand(gattBytes)
            lastError = nil
            if activeTransportKind == .simulator,
               let refreshedPresets = await simTransport.readPresets() {
                presets = refreshedPresets
            }
        } catch {
            lastError = error.localizedDescription
        }
    }

    // MARK: Power & Brightness

    public func togglePower() {
        if telemetry.isSleeping {
            wake()
            return
        }
        setPower(!state.power)
    }

    public func setPower(_ on: Bool) {
        clearLocalFade()
        state.power = on
        if on { telemetry.isSleeping = false }
        sendCommand(.setPower(on: on))
    }

    public func setBrightness(_ brightness: UInt8, debounced: Bool = true) {
        state.brightness = brightness
        if brightness > 0 && telemetry.isSleeping {
            clearLocalFade()
            telemetry.isSleeping = false
            state.power = true
        }
        sendCommand(.setBrightness(brightness: brightness), debounceKey: debounced ? "brightness" : nil)
    }

    // MARK: Solid Color, Color Mode vs White Mode

    public func setSolidColor(_ color: Rgbw, debounced: Bool = false) {
        clearLocalFade()
        state.mode = .solid(color: color)
        state.activePreset = nil
        state.power = true
        telemetry.isSleeping = false
        sendCommand(.setSolidColor(color: color), debounceKey: debounced ? "color" : nil)
    }

    /// Update Color sub-mode Hue & Saturation directly without touching `colorWhiteMix`.
    public func setColorHS(hue: Double, saturation: Double, debounced: Bool = true) {
        colorSubmode = .color
        selectedHue = ((hue.truncatingRemainder(dividingBy: 1.0)) + 1.0).truncatingRemainder(dividingBy: 1.0)
        selectedSat = min(max(saturation, 0.0), 1.0)
        let color = Rgbw.fromHSV(hue: selectedHue, saturation: selectedSat, value: 1.0, white: colorWhiteMix)
        setSolidColor(color, debounced: debounced)
    }

    /// Update independent White (`W`) mix in Color sub-mode without moving Hue/Saturation.
    public func setColorWhiteMix(_ white: UInt8, debounced: Bool = true) {
        colorSubmode = .color
        colorWhiteMix = white
        let color = Rgbw.fromHSV(hue: selectedHue, saturation: selectedSat, value: 1.0, white: colorWhiteMix)
        setSolidColor(color, debounced: debounced)
    }

    /// Activate Color sub-mode with its saved Hue, Saturation, and White mix.
    public func activateColorSubmode() {
        colorSubmode = .color
        let color = Rgbw.fromHSV(hue: selectedHue, saturation: selectedSat, value: 1.0, white: colorWhiteMix)
        setSolidColor(color, debounced: false)
    }

    /// Activate White sub-mode with its saved Kelvin temperature and White channel level.
    public func activateWhiteSubmode() {
        colorSubmode = .white
        var color = BulbCoreBridge.kelvinToRgbw(UInt16(selectedKelvin.rounded()))
        color.w = whiteModeWhiteCh
        setSolidColor(color, debounced: false)
    }

    public func setKelvin(_ kelvin: UInt16, debounced: Bool = true) {
        colorSubmode = .white
        selectedKelvin = Double(min(max(kelvin, 1800), 6500))
        let color = BulbCoreBridge.kelvinToRgbw(UInt16(selectedKelvin.rounded()))
        whiteModeWhiteCh = color.w
        setSolidColor(color, debounced: debounced)
    }

    public func setWhiteChannel(_ white: UInt8, debounced: Bool = true) {
        if colorSubmode == .white {
            whiteModeWhiteCh = white
            var color = BulbCoreBridge.kelvinToRgbw(UInt16(selectedKelvin.rounded()))
            color.w = white
            setSolidColor(color, debounced: debounced)
        } else {
            setColorWhiteMix(white, debounced: debounced)
        }
    }

    /// Select one of the 12 curated swatches cleanly.
    public func selectSwatch(_ swatch: Rgbw, index: Int) {
        if index < 3 {
            colorSubmode = .white
            selectedKelvin = index == 0 ? 2400 : (index == 1 ? 3000 : 6000)
            whiteModeWhiteCh = swatch.w
        } else {
            colorSubmode = .color
            let hsv = swatch.toHSV()
            if hsv.saturation > 0.02 {
                selectedHue = hsv.hue
            }
            selectedSat = hsv.saturation
            colorWhiteMix = swatch.w
        }
        setSolidColor(swatch, debounced: false)
    }

    // MARK: Built-in Patterns

    public func selectBuiltinPattern(_ pattern: BuiltinPattern) {
        clearLocalFade()
        let params: PatternParams
        if case let .builtin(currentPat, currentParams) = state.mode, currentPat == pattern {
            params = currentParams
        } else {
            params = BulbCoreBridge.defaultPatternParams(for: pattern)
        }
        state.mode = .builtin(pattern: pattern, params: params)
        state.activePreset = nil
        state.power = true
        telemetry.isSleeping = false
        sendCommand(.setBuiltinPattern(pattern: pattern, params: params))
    }

    public func updatePatternParams(_ params: PatternParams, debounced: Bool = true) {
        clearLocalFade()
        let pattern = activeBuiltinPattern ?? .fire
        state.mode = .builtin(pattern: pattern, params: params)
        state.activePreset = nil
        state.power = true
        sendCommand(
            .setBuiltinPattern(pattern: pattern, params: params),
            debounceKey: debounced ? "pattern_params" : nil
        )
    }

    // MARK: Custom Pattern Builder (Sequence & 3x3 Paint)

    public func applyCustomSequence(debounced: Bool = false) {
        clearLocalFade()
        let safeStops = sequenceStops.isEmpty ? [CustomStop()] : sequenceStops
        let normalized = CustomPattern.normalizedStops(safeStops)
        let len = UInt8(min(max(safeStops.count, 1), BulbHardware.maxCustomStops))
        let custom = CustomPattern.sequence(
            stops: normalized,
            len: len,
            transition: sequenceTransition,
            speed: sequenceSpeed
        )
        state.mode = .custom(custom: custom)
        state.activePreset = nil
        state.power = true
        telemetry.isSleeping = false
        sendCommand(.setCustomPattern(custom: custom), debounceKey: debounced ? "custom_seq" : nil)
    }

    public func addSequenceStop(color: Rgbw? = nil) {
        guard sequenceStops.count < BulbHardware.maxCustomStops else { return }
        let nextColor = color ?? paletteSwatches[sequenceStops.count % paletteSwatches.count]
        let dur = sequenceStops.last?.durationDs ?? 16
        sequenceStops.append(CustomStop(color: nextColor, durationDs: dur))
        selectedStopIndex = sequenceStops.count - 1
        applyCustomSequence()
    }

    public func removeSequenceStop(at index: Int) {
        guard sequenceStops.count > 1, sequenceStops.indices.contains(index) else { return }
        sequenceStops.remove(at: index)
        selectedStopIndex = min(selectedStopIndex, sequenceStops.count - 1)
        applyCustomSequence()
    }

    public func updateSelectedStopColor(_ color: Rgbw) {
        guard sequenceStops.indices.contains(selectedStopIndex) else { return }
        sequenceStops[selectedStopIndex].color = color
        applyCustomSequence()
    }

    public func updateSelectedStopDuration(ds: UInt16, debounced: Bool = true) {
        guard sequenceStops.indices.contains(selectedStopIndex) else { return }
        let clamped = min(max(ds, 1), 6000)
        sequenceStops[selectedStopIndex].durationDs = clamped
        applyCustomSequence(debounced: debounced)
    }

    public func applyCustomPaint(debounced: Bool = false) {
        clearLocalFade()
        let normalized = CustomPattern.normalizedLeds(paintLeds)
        let custom = CustomPattern.paint3x3(leds: normalized, motion: paintMotion, speed: paintSpeed)
        state.mode = .custom(custom: custom)
        state.activePreset = nil
        state.power = true
        telemetry.isSleeping = false
        sendCommand(.setCustomPattern(custom: custom), debounceKey: debounced ? "custom_paint" : nil)
    }

    public func paintLed(wireIndex: Int, color: Rgbw? = nil) {
        guard wireIndex >= 0 && wireIndex < BulbHardware.ledCount else { return }
        paintLeds[wireIndex] = color ?? selectedBrush
        applyCustomPaint()
    }

    public func fillAllPaint(_ color: Rgbw? = nil) {
        paintLeds = Array(repeating: color ?? selectedBrush, count: BulbHardware.ledCount)
        applyCustomPaint()
    }

    public func clearPaint() {
        paintLeds = Array(repeating: .black, count: BulbHardware.ledCount)
        applyCustomPaint()
    }

    // MARK: Sleep, Schedule, Presets & Device Settings

    public func setSleepTimer(minutes: UInt16) {
        var cfg = state.sleep
        cfg.timerMins = min(minutes, 1440)
        state.sleep = cfg
        sendCommand(.setSleepConfig(sleep: cfg))
    }

    public func setFadeOutSecs(_ secs: UInt16, debounced: Bool = true) {
        var cfg = state.sleep
        cfg.fadeOutSecs = min(secs, 600)
        state.sleep = cfg
        sendCommand(.setSleepConfig(sleep: cfg), debounceKey: debounced ? "sleep_cfg" : nil)
    }

    public func setSchedule(enabled: Bool, onMinute: UInt16, offMinute: UInt16) {
        var cfg = state.sleep
        cfg.schedule = DailySchedule(
            enabled: enabled,
            onMinute: onMinute % 1440,
            offMinute: offMinute % 1440
        )
        state.sleep = cfg
        sendCommand(.setSleepConfig(sleep: cfg))
    }

    public func setLowBatteryMv(_ mv: UInt16) {
        var cfg = state.sleep
        cfg.lowBatteryMv = mv
        state.sleep = cfg
        sendCommand(.setSleepConfig(sleep: cfg))
    }

    public func sleepNow() {
        let fadeSecs = state.sleep.fadeOutSecs
        if fadeSecs == 0 {
            clearLocalFade()
            telemetry.isSleeping = true
            state.power = false
        } else {
            localFadeStart = Date()
            localFadeDuration = TimeInterval(fadeSecs)
            telemetry.sleepRemainingSecs = UInt32(fadeSecs)
        }
        sendCommand(.sleepNow(fadeOutSecs: fadeSecs))
    }

    public func wake() {
        clearLocalFade()
        telemetry.isSleeping = false
        state.power = true
        sendCommand(.wake)
    }

    public func recallPreset(_ slot: UInt8) {
        guard Int(slot) < BulbHardware.presetCount else { return }
        clearLocalFade()
        if presets.indices.contains(Int(slot)), presets[Int(slot)].occupied {
            let p = presets[Int(slot)]
            state.mode = p.mode
            state.brightness = p.brightness
            state.activePreset = slot
            state.power = true
            telemetry.isSleeping = false
        }
        sendCommand(.recallPreset(slot: slot))
    }

    public func savePreset(_ slot: UInt8) {
        guard Int(slot) < BulbHardware.presetCount else { return }
        if presets.indices.contains(Int(slot)) {
            presets[Int(slot)] = PresetSlot(occupied: true, mode: state.mode, brightness: state.brightness)
        }
        state.activePreset = slot
        sendCommand(.savePreset(slot: slot))
    }

    public func identify() {
        localIdentifyUntil = Date().addingTimeInterval(1.68)
        sendCommand(.identify)
    }

    public func setPowerLimit(_ ma: UInt16, debounced: Bool = true) {
        let clamped = min(max(ma, BulbHardware.minPowerLimitMa), BulbHardware.maxPowerLimitMa)
        state.powerLimitMa = clamped
        sendCommand(.setPowerLimit(limitMa: clamped), debounceKey: debounced ? "power_limit" : nil)
    }

    public func setName(_ name: String) {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        state.name = trimmed
        sendCommand(.setName(name: trimmed))
    }

    public func syncClockNow() {
        let now = Date()
        let comps = Calendar.current.dateComponents([.hour, .minute], from: now)
        let minuteOfDay = UInt16((comps.hour ?? 0) * 60 + (comps.minute ?? 0))
        let unixSecs = UInt64(max(0, now.timeIntervalSince1970))
        sendCommand(.syncClock(localMinuteOfDay: minuteOfDay, unixSecs: unixSecs))
    }

    // MARK: Device & Transport Switching

    private func cancelPendingWrites() {
        for task in debounceTasks.values { task.cancel() }
        debounceTasks.removeAll()
    }

    public func selectSimDevice(_ id: String) {
        cancelPendingWrites()
        Task { [weak self] in
            guard let self else { return }
            self.clearLocalFade()
            self.activeTransportKind = .simulator
            self.activeDeviceId = id
            do {
                try await self.simTransport.connect(deviceId: id)
                if let p = await self.simTransport.readPresets() {
                    self.presets = p
                }
                self.lastError = nil
            } catch {
                self.lastError = error.localizedDescription
            }
        }
    }

    public func startBLEScan() {
        bleTransport.startScanning()
    }

    public func stopBLEScan() {
        bleTransport.stopScanning()
    }

    public func connectBLEDevice(_ id: String) {
        cancelPendingWrites()
        Task { [weak self] in
            guard let self else { return }
            do {
                try await self.bleTransport.connect(deviceId: id)
                self.clearLocalFade()
                self.activeTransportKind = .ble
                self.activeDeviceId = id
                if let tel = self.bleTransport.cachedTelemetry() {
                    self.telemetry = tel
                } else {
                    _ = try? await self.bleTransport.readTelemetry()
                }
                if let st = self.bleTransport.cachedState() {
                    self.applyIncomingState(st)
                } else {
                    _ = try? await self.bleTransport.readState()
                }
                self.lastError = nil
            } catch {
                self.lastError = error.localizedDescription
            }
        }
    }

    public func connectWSHub(url: String? = nil) {
        cancelPendingWrites()
        let target = url ?? wsURLString
        wsURLString = target
        Task { [weak self] in
            guard let self else { return }
            do {
                try await self.wsTransport.connectHub(urlString: target)
                self.clearLocalFade()
                self.activeTransportKind = .wsHub
                self.activeDeviceId = self.wsTransport.activeDeviceId ?? "sim-1"
                if let tel = self.wsTransport.cachedTelemetry(for: self.activeDeviceId) {
                    self.telemetry = tel
                } else {
                    _ = try? await self.wsTransport.readTelemetry()
                }
                if let st = self.wsTransport.cachedState(for: self.activeDeviceId) {
                    self.applyIncomingState(st)
                } else {
                    _ = try? await self.wsTransport.readState()
                }
                self.lastError = nil
            } catch {
                self.lastError = error.localizedDescription
            }
        }
    }

    public func selectWSDevice(_ id: String) {
        cancelPendingWrites()
        Task { [weak self] in
            guard let self else { return }
            do {
                try await self.wsTransport.connect(deviceId: id)
                self.clearLocalFade()
                self.activeTransportKind = .wsHub
                self.activeDeviceId = id
                if let tel = self.wsTransport.cachedTelemetry(for: id) {
                    self.telemetry = tel
                } else {
                    _ = try? await self.wsTransport.readTelemetry()
                }
                if let st = self.wsTransport.cachedState(for: id) {
                    self.applyIncomingState(st)
                } else {
                    _ = try? await self.wsTransport.readState()
                }
                self.lastError = nil
            } catch {
                self.lastError = error.localizedDescription
            }
        }
    }

    public func disconnectWSHub() {
        cancelPendingWrites()
        Task { [weak self] in
            guard let self else { return }
            await self.wsTransport.disconnect()
            if self.activeTransportKind == .wsHub {
                self.selectSimDevice("sim-1")
            }
        }
    }

    // MARK: Shared Text Command Interface (`bulb_core::text_cmd`)

    @discardableResult
    public func runTextCommand(_ line: String) async -> TextResult {
        let trimmed = line.trimmingCharacters(in: .whitespacesAndNewlines)
        let result = await activeTransport.execTextCommand(trimmed, currentState: state)

        telemetry = result.telemetry
        if !result.telemetry.isSleeping && result.state.power && result.telemetry.sleepRemainingSecs == 0 {
            clearLocalFade()
        }
        applyIncomingState(result.state)
        if activeTransportKind == .simulator,
           let refreshedPresets = await simTransport.readPresets() {
            presets = refreshedPresets
        }

        consoleHistory.append(
            ConsoleEntry(
                command: trimmed,
                ok: result.ok,
                message: result.message,
                gattHex: result.gattHex
            )
        )
        if consoleHistory.count > 60 {
            consoleHistory.removeFirst(consoleHistory.count - 60)
        }
        return result
    }

    private static func fallbackPresets() -> [PresetSlot] {
        [
            PresetSlot(occupied: true, mode: .solid(color: .warmWhite), brightness: 215),
            PresetSlot(occupied: true, mode: .builtin(pattern: .fire, params: BulbCoreBridge.defaultPatternParams(for: .fire)), brightness: 230),
            PresetSlot(occupied: true, mode: .builtin(pattern: .candle, params: BulbCoreBridge.defaultPatternParams(for: .candle)), brightness: 205),
            PresetSlot(occupied: true, mode: .builtin(pattern: .christmas, params: BulbCoreBridge.defaultPatternParams(for: .christmas)), brightness: 225),
            PresetSlot(occupied: true, mode: .builtin(pattern: .aurora, params: BulbCoreBridge.defaultPatternParams(for: .aurora)), brightness: 210),
            PresetSlot(occupied: true, mode: .builtin(pattern: .snowfall, params: BulbCoreBridge.defaultPatternParams(for: .snowfall)), brightness: 210),
            PresetSlot(occupied: false),
            PresetSlot(occupied: false),
        ]
    }
}

// MARK: - Formatting & Safe Array Utilities

public extension BulbViewModel {
    static func formatCountdown(_ secs: UInt32) -> String {
        let h = secs / 3600
        let m = (secs % 3600) / 60
        let s = secs % 60
        if h > 0 {
            return String(format: "%d:%02d:%02d", h, m, s)
        }
        return String(format: "%d:%02d", m, s)
    }

    static func date(fromMinuteOfDay minute: UInt16) -> Date {
        let h = Int(minute / 60) % 24
        let m = Int(minute % 60) % 60
        var comps = Calendar.current.dateComponents([.year, .month, .day], from: Date())
        comps.hour = h
        comps.minute = m
        return Calendar.current.date(from: comps) ?? Date()
    }

    static func minuteOfDay(from date: Date) -> UInt16 {
        let comps = Calendar.current.dateComponents([.hour, .minute], from: date)
        return UInt16(((comps.hour ?? 0) * 60 + (comps.minute ?? 0)) % 1440)
    }
}

private extension Array {
    subscript(safe index: Int) -> Element? {
        indices.contains(index) ? self[index] : nil
    }
}
