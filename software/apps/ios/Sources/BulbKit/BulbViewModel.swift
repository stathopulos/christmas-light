import Combine
import Foundation

// MARK: - Navigation & Console Models

public enum BulbTab: String, CaseIterable, Identifiable, Sendable {
    case white, color, patterns, custom

    public var id: Self { self }
    public var title: String { rawValue.capitalized }
}

public enum BuilderSubmode: String, CaseIterable, Identifiable, Sendable {
    case sequence, paint3x3

    public var id: Self { self }
    public var title: String { self == .sequence ? "Sequence" : "Paint LEDs" }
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

    @Published public var selectedTab: BulbTab = .white
    @Published public var activeTransportKind: BulbDeviceKind = .simulator
    @Published public var activeDeviceId: String = "sim-1"

    @Published public var simDevices: [BulbDeviceDescriptor] = []
    @Published public var bleDevices: [BulbDeviceDescriptor] = []
    @Published public var wsDevices: [BulbDeviceDescriptor] = []

    @Published public var bleStatus: BulbConnectionStatus = .disconnected
    @Published public var wsStatus: BulbConnectionStatus = .disconnected
    @Published public var wsURLString: String = WsSimTransport.defaultURLString

    @Published public var showLedInspector: Bool = false
    @Published public var consoleHistory: [ConsoleEntry] = []
    @Published public var lastError: String?

    // Independent drafts for color and white light.
    @Published public var solidDraft = Rgbw(r: 255, g: 30, b: 0)
    @Published public var whiteDraft = Rgbw.warmWhite
    public var selectedKelvin: Double { Double(whiteDraft.whiteTemperature ?? 3000) }
    public var whiteModeWhiteCh: UInt8 { whiteDraft.w }
    @Published public var paletteSwatches: [Rgbw]

    // Custom Pattern Builder draft state
    @Published public var builderSubmode: BuilderSubmode = .sequence
    @Published public var sequenceStops: [CustomStop] = []
    @Published public var selectedStopIndex: Int = 0
    @Published public var sequenceTransition: TransitionMode = .fade
    @Published public var sequenceSpeed: UInt8 = 116

    @Published public var paintLeds: [Rgbw] = []
    @Published public var paintMotion: PaintMotion = .shimmer
    @Published public var paintSpeed: UInt8 = 128
    @Published public var selectedBrush: Rgbw = Rgbw(r: 255, g: 0, b: 0)

    // Debounce & animation clock
    private let clockStart = Date()
    private var connectionTask: Task<Void, Never>?
    private var pendingWrites: [String: (command: BulbCommand, task: Task<Void, Never>)] = [:]
    /// Last confirmed mode, then edits awaiting an echo.
    private var unconfirmed: [LightMode] = []
    private var lastEdit = Date.distantPast
    private var lastStateRequest = Date.distantPast
    private let debounceNanoseconds: UInt64 = 55_000_000 // ~55ms throttle for smooth slider dragging
    @Published private var localIdentifyUntil: Date?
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
        if case let .sequence(stops, len, _, _) = CustomPattern.defaultSequence() {
            self.sequenceStops = Array(stops.prefix(Int(len)))
        }
        if case let .paint3x3(leds, _, _) = CustomPattern.defaultPaint3x3() {
            self.paintLeds = leds
        }
        self.simDevices = sim.devices
        self.unconfirmed = [state.mode]

        wireTransportCallbacks()
    }

    deinit {
        for write in pendingWrites.values { write.task.cancel() }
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
        bleTransport.onWriteFailed = { [weak self] error in
            guard let self, self.activeTransportKind == .ble else { return }
            // Forget the lost edit. The bulb's real state would look like a late echo from before it.
            self.unconfirmed = Array(self.unconfirmed.prefix(1))
            self.lastError = error.localizedDescription
        }

        wsTransport.onStatusChanged = { [weak self] status in
            self?.wsStatus = status
        }
        wsTransport.onDevicesChanged = { [weak self] list in
            guard let self else { return }
            self.wsDevices = list
            if self.activeTransportKind == .wsHub, let id = self.wsTransport.activeDeviceId, self.activeDeviceId != id {
                self.activateRemote(.wsHub, id: id)
            }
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
        // The bulb only reports changes. Ask again when an edit's echo never came.
        // Each request also returns telemetry, so space them out.
        let now = Date()
        if unconfirmed.count > 1, now.timeIntervalSince(lastEdit) >= 2, now.timeIntervalSince(lastStateRequest) >= 0.5 {
            lastStateRequest = now
            sendCommand(.requestState)
        }
        if next.isSleeping || (state.power && next.sleepRemainingSecs == 0 && shouldClearLocalFadeFromRemote()) {
            clearLocalFade()
        }
    }

    private func applyIncomingState(_ next: BulbState) {
        var merged = next
        // Preserve in-flight optimistic slider edits while debounced writes are pending
        if pendingWrites["brightness"] != nil {
            merged.brightness = state.brightness
        }
        if ["color", "pattern_params", "custom_seq", "custom_paint"].contains(where: { pendingWrites[$0] != nil }) {
            merged.mode = state.mode
            merged.activePreset = state.activePreset
        }
        // Echoes arrive in order and can lag behind quick edits. Keep the newest
        // until the bulb confirms it. Follow a mode this app didn't send, or any
        // mode once an echo is long overdue because its write was lost.
        if Date().timeIntervalSince(lastEdit) < 2, let index = unconfirmed.firstIndex(of: next.mode) {
            unconfirmed.removeFirst(index)
            if unconfirmed.count > 1 { merged = state }
        } else {
            unconfirmed = [next.mode]
        }
        let modeChanged = merged.mode != state.mode
        self.state = merged
        if !merged.power || (merged.power && !telemetry.isSleeping && telemetry.sleepRemainingSecs == 0 && shouldClearLocalFadeFromRemote()) {
            clearLocalFade()
        }
        if modeChanged { openActiveMode() }
    }

    /// Device changes and preset recalls select the relevant editor. Repeated state
    /// notifications must leave browsing and the independent color drafts alone.
    private func openActiveMode() {
        switch state.mode {
        case let .solid(color):
            if color.whiteTemperature != nil {
                selectedTab = .white
                whiteDraft = color
            } else {
                selectedTab = .color
                solidDraft = color
            }
        case .builtin:
            selectedTab = .patterns
        case let .custom(.sequence(stops, len, transition, speed)):
            selectedTab = .custom
            builderSubmode = .sequence
            let count = max(1, min(Int(len), BulbHardware.maxCustomStops))
            sequenceStops = Array(CustomPattern.normalizedStops(stops).prefix(count))
            selectedStopIndex = min(selectedStopIndex, count - 1)
            sequenceTransition = transition
            sequenceSpeed = speed
        case let .custom(.paint3x3(leds, motion, speed)):
            selectedTab = .custom
            builderSubmode = .paint3x3
            paintLeds = CustomPattern.normalizedLeds(leds)
            paintMotion = motion
            paintSpeed = speed
        }
    }

    // MARK: - Live preview

    var animatesPreview: Bool {
        if let end = localIdentifyUntil, Date() < end { return true }
        guard state.power, !telemetry.isSleeping else { return false }
        if localFadeStart != nil || (activeTransportKind == .simulator && simTransport.bulb()?.fadeScale != 255) {
            return true
        }
        switch state.mode {
        case .solid, .builtin(.solid, _), .custom(.paint3x3(_, .static, _)): return false
        default: return true
        }
    }

    /// Use optimistic state for the preview before debounced writes reach the transport.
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

    private func orderedWrites(for command: BulbCommand) -> [BulbCommand] {
        let keys: [String]
        switch command {
        case .setPower, .sleepNow, .savePreset:
            // A color write wakes the bulb. Finish edits before switching off or saving.
            let edits = pendingWrites.values.map(\.command)
            cancelPendingWrites()
            return edits + [command]
        case .setSleepConfig: keys = ["sleep_cfg"]
        case .setBrightness: keys = ["brightness"]
        case .recallPreset: keys = ["brightness", "color", "pattern_params", "custom_seq", "custom_paint"]
        case .setPowerLimit: keys = ["power_limit"]
        case .setSolidColor, .setBuiltinPattern, .setCustomPattern:
            keys = ["color", "pattern_params", "custom_seq", "custom_paint"]
        default: return [command]
        }
        for key in keys {
            pendingWrites.removeValue(forKey: key)?.task.cancel()
        }
        return [command]
    }

    public func sendCommand(_ command: BulbCommand, debounceKey: String? = nil) {
        let writes = orderedWrites(for: command)
        let kind = activeTransportKind
        let id = activeDeviceId
        if let key = debounceKey {
            pendingWrites.removeValue(forKey: key)?.task.cancel()
        }
        if debounceKey == nil { trackEdits(writes) }
        let task = Task { [weak self] in
            if let key = debounceKey {
                try? await Task.sleep(nanoseconds: self?.debounceNanoseconds ?? 55_000_000)
                guard !Task.isCancelled else { return }
                self?.pendingWrites[key] = nil
                self?.trackEdits(writes)
            }
            await self?.dispatchGatt(writes, kind: kind, id: id)
        }
        if let key = debounceKey {
            pendingWrites[key] = (command, task)
        }
    }

    /// Async direct send (awaits GATT write completion — ideal for deterministic tests and sequential ops).
    public func sendCommandNow(_ command: BulbCommand) async {
        let writes = orderedWrites(for: command)
        trackEdits(writes)
        await dispatchGatt(writes, kind: activeTransportKind, id: activeDeviceId)
    }

    private func trackEdits(_ writes: [BulbCommand]) {
        for command in writes {
            let mode: LightMode
            var recall = false
            switch command {
            case let .setSolidColor(color): mode = .solid(color: color)
            case let .setBuiltinPattern(pattern, params): mode = .builtin(pattern: pattern, params: params)
            case let .setCustomPattern(custom): mode = .custom(custom: custom)
            case let .recallPreset(slot):
                guard presets.indices.contains(Int(slot)), presets[Int(slot)].occupied else {
                    // Only the bulb knows what this slot holds.
                    unconfirmed = Array(unconfirmed.prefix(1))
                    continue
                }
                mode = presets[Int(slot)].mode
                recall = true // It can change brightness while keeping the mode.
            default: continue
            }
            if recall || unconfirmed.last != mode {
                unconfirmed.append(mode)
                lastEdit = Date()
            }
        }
    }

    private func dispatchGatt(_ writes: [BulbCommand], kind: BulbDeviceKind, id: String) async {
        do {
            for command in writes {
                guard activeTransportKind == kind, activeDeviceId == id,
                      activeTransport.activeDeviceId == id else { return }
                try await activeTransport.writeGattCommand(BulbCoreBridge.encodeCommand(command))
            }
            lastError = nil
            if activeTransportKind == .simulator,
               let refreshedPresets = simTransport.readPresets() {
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
        if selectedTab != .white { solidDraft = color }
        if selectedTab == .white || color.whiteTemperature != nil { whiteDraft = color }
        state.mode = .solid(color: color)
        state.activePreset = nil
        state.power = true
        telemetry.isSleeping = false
        sendCommand(.setSolidColor(color: color), debounceKey: debounced ? "color" : nil)
    }

    public func setKelvin(_ kelvin: UInt16, debounced: Bool = true) {
        selectedTab = .white
        setSolidColor(BulbCoreBridge.kelvinToRgbw(kelvin), debounced: debounced)
    }

    public func setWhiteChannel(_ white: UInt8, debounced: Bool = true) {
        var color = selectedTab == .white ? whiteDraft : solidDraft
        color.w = white
        setSolidColor(color, debounced: debounced)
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
        telemetry.isSleeping = false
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
        guard sequenceStops.count < BulbHardware.maxCustomStops, sequenceStops.indices.contains(selectedStopIndex) else { return }
        let nextColor = color ?? paletteSwatches[12 + sequenceStops.count % 6]
        let dur = sequenceStops[selectedStopIndex].durationDs
        sequenceStops.append(CustomStop(color: nextColor, durationDs: dur))
        selectedStopIndex = sequenceStops.count - 1
        applyCustomSequence()
    }

    public func matchStepLengths() {
        guard sequenceStops.indices.contains(selectedStopIndex) else { return }
        let length = sequenceStops[selectedStopIndex].durationDs
        for index in sequenceStops.indices { sequenceStops[index].durationDs = length }
        applyCustomSequence()
    }

    public func duplicateSequenceStop() {
        guard sequenceStops.count < BulbHardware.maxCustomStops, sequenceStops.indices.contains(selectedStopIndex) else { return }
        sequenceStops.insert(sequenceStops[selectedStopIndex], at: selectedStopIndex + 1)
        selectedStopIndex += 1
        applyCustomSequence()
    }

    public func moveSequenceStop(by offset: Int) {
        let next = selectedStopIndex + offset
        guard sequenceStops.indices.contains(next), sequenceStops.indices.contains(selectedStopIndex) else { return }
        sequenceStops.swapAt(selectedStopIndex, next)
        selectedStopIndex = next
        applyCustomSequence()
    }

    var sequenceRate: Double { (24 + 2 * Double(sequenceSpeed)) / 256 }
    var loopSeconds: Double {
        sequenceStops.reduce(0.0) { $0 + Double(max(1, $1.durationDs)) } / 10 / sequenceRate
    }

    /// The colors in `renderFrame` before brightness, fades and the current limit.
    /// Those can leave too few PWM steps in a dim pixel to tell its color.
    func undimmedFrame(at date: Date) -> [Rgbw] {
        var full = state
        full.power = true
        full.brightness = 255
        full.powerLimitMa = .max
        return (try? BulbCoreBridge.renderFrame(
            state: full,
            timeMs: UInt64(max(0, date.timeIntervalSince(clockStart) * 1000.0)),
            identify: localIdentifyUntil.map { date < $0 } ?? false
        )) ?? Array(repeating: .black, count: BulbHardware.ledCount)
    }

    /// Base beat on the preview clock, before Ripple and Sparkle offset individual LEDs.
    func previewStep(at date: Date) -> Int? {
        guard !sequenceStops.isEmpty else { return nil }
        var position = max(0, date.timeIntervalSince(clockStart)).truncatingRemainder(dividingBy: loopSeconds) * sequenceRate * 10
        return sequenceStops.firstIndex { stop in
            position -= Double(max(1, stop.durationDs))
            return position < 0
        }
    }

    public func removeSequenceStop(at index: Int) {
        guard sequenceStops.count > 1, sequenceStops.indices.contains(index) else { return }
        sequenceStops.remove(at: index)
        selectedStopIndex = min(selectedStopIndex, sequenceStops.count - 1)
        applyCustomSequence()
    }

    public func updateSelectedStopColor(_ color: Rgbw, debounced: Bool = false) {
        guard sequenceStops.indices.contains(selectedStopIndex) else { return }
        sequenceStops[selectedStopIndex].color = color
        applyCustomSequence(debounced: debounced)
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
            openActiveMode()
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
        let end = Date().addingTimeInterval(1.68)
        localIdentifyUntil = end
        sendCommand(.identify)
        Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(1680))
            if self?.localIdentifyUntil == end { self?.localIdentifyUntil = nil }
        }
    }

    public func setPowerLimit(_ ma: UInt16, debounced: Bool = true) {
        let clamped = min(max(ma, BulbHardware.minPowerLimitMa), BulbHardware.maxPowerLimitMa)
        state.powerLimitMa = clamped
        sendCommand(.setPowerLimit(limitMa: clamped), debounceKey: debounced ? "power_limit" : nil)
    }

    public func setName(_ name: String) {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, trimmed.utf8.count <= 24 else { return }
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
        for write in pendingWrites.values { write.task.cancel() }
        pendingWrites.removeAll()
    }

    public func selectSimDevice(_ id: String) {
        guard simTransport.bulb(for: id) != nil else { return }
        cancelConnection()
        cancelPendingWrites()
        clearLocalFade()
        consoleHistory.removeAll()
        activeTransportKind = .simulator
        activeDeviceId = id
        unconfirmed = []
        do {
            try simTransport.connect(deviceId: id)
            localIdentifyUntil = nil
            openActiveMode()
            presets = simTransport.readPresets() ?? Self.fallbackPresets()
            lastError = nil
        } catch {
            lastError = error.localizedDescription
        }
    }

    public func startBLEScan() {
        bleTransport.startScanning()
    }

    public func stopBLEScan() {
        bleTransport.stopScanning()
    }

    var readyForCommands: Bool {
        switch activeTransportKind {
        case .simulator: return true
        case .ble: return bleTransport.isConnected && bleTransport.activeDeviceId == activeDeviceId && bleTransport.cachedState() != nil
        case .wsHub: return wsTransport.isConnected && wsTransport.activeDeviceId == activeDeviceId && wsTransport.cachedState(for: activeDeviceId) != nil
        }
    }

    private func activateRemote(_ kind: BulbDeviceKind, id: String) {
        clearLocalFade()
        localIdentifyUntil = nil
        cancelPendingWrites()
        consoleHistory.removeAll()
        activeTransportKind = kind
        activeDeviceId = id
        // The protocol doesn't expose a remote slot directory. Never show another
        // bulb's preset previews, name or telemetry while waiting for its first read.
        presets = Array(repeating: PresetSlot(), count: BulbHardware.presetCount)
        if kind == .ble {
            state = bleTransport.cachedState() ?? BulbState(name: bleDevices.first { $0.id == id }?.name ?? "Bluetooth bulb")
            telemetry = bleTransport.cachedTelemetry() ?? DeviceTelemetry()
        } else {
            state = wsTransport.cachedState(for: id) ?? BulbState(name: "Simulator hub")
            telemetry = wsTransport.cachedTelemetry(for: id) ?? DeviceTelemetry()
        }
        unconfirmed = [state.mode]
        openActiveMode()
        lastError = nil
    }

    // The last choice wins, even when an earlier radio or socket request finishes late.
    func cancelConnection() {
        connectionTask?.cancel()
        connectionTask = nil
        if bleStatus == .connecting { bleTransport.disconnect() }
        if wsStatus == .connecting { wsTransport.disconnect() }
    }

    private func connectRemote(_ kind: BulbDeviceKind, using connect: @escaping @MainActor () async throws -> String) {
        cancelConnection()
        connectionTask = Task { [weak self] in
            do {
                try Task.checkCancellation()
                let id = try await connect()
                if !Task.isCancelled { self?.activateRemote(kind, id: id) }
            } catch {
                if !Task.isCancelled { self?.lastError = error.localizedDescription }
            }
        }
    }

    public func connectBLEDevice(_ id: String) {
        connectRemote(.ble) { [bleTransport] in
            try await bleTransport.connect(deviceId: id)
            return id
        }
    }

    public func connectWSHub(url: String? = nil) {
        let target = url ?? wsURLString
        wsURLString = target
        connectRemote(.wsHub) { [wsTransport] in
            try await wsTransport.connectHub(urlString: target)
            return wsTransport.activeDeviceId ?? ""
        }
    }

    public func selectWSDevice(_ id: String) {
        connectRemote(.wsHub) { [wsTransport] in
            try await wsTransport.connect(deviceId: id)
            return id
        }
    }

    public func disconnectBLEDevice() {
        bleTransport.disconnect()
        if activeTransportKind == .ble { selectSimDevice("sim-1") }
    }

    public func disconnectWSHub() {
        wsTransport.disconnect()
        if activeTransportKind == .wsHub { selectSimDevice("sim-1") }
    }

    // MARK: Shared Text Command Interface (`bulb_core::text_cmd`)

    @discardableResult
    public func runTextCommand(_ line: String) async -> TextResult {
        let trimmed = line.trimmingCharacters(in: .whitespacesAndNewlines)
        let kind = activeTransportKind
        let id = activeDeviceId
        let result = await activeTransport.execTextCommand(trimmed, currentState: state)
        guard activeTransportKind == kind, activeDeviceId == id else { return result }

        telemetry = result.telemetry
        if !result.telemetry.isSleeping && result.state.power && result.telemetry.sleepRemainingSecs == 0 {
            clearLocalFade()
        }
        applyIncomingState(result.state)
        if activeTransportKind == .simulator,
           let refreshedPresets = simTransport.readPresets() {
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

// MARK: - Formatting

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
