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

    /// What the app shows: `sent` plus the edits that are still waiting to go out.
    @Published private(set) var shown: BulbSnapshot
    /// The bulb once it has handled every command sent so far. Its reports land here.
    private var sent: BulbSnapshot
    public var state: BulbState { shown.state }
    public var telemetry: DeviceTelemetry { shown.telemetry }
    public var presets: [PresetSlot] { shown.presets }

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
    let clockStart = Date()
    var now: () -> Date = { Date() }
    private var connectionTask: Task<Void, Never>?
    private var connectingKind: BulbDeviceKind?
    private var connectionGeneration: UInt64 = 0
    public var isConnectingRemote: Bool { connectingKind != nil }
    private(set) var pendingWrites: [String: (command: BulbCommand, task: Task<Void, Never>)] = [:]
    /// The last confirmed state, then what each command since should make of it. Bluetooth doesn't
    /// need those. The bulb answers each command, and the transport drops reports from before it.
    private var unconfirmed: [BulbState] = []
    private var lastEdit = Date.distantPast
    /// When a command last changed what the app expects of the bulb.
    private var lastPrediction = Date.distantPast
    /// Commands that haven't reached the transport yet.
    private var sending = 0
    /// Incremented whenever the active transport or device changes so stale sends don't skew `sending`.
    private var transportSession: UInt64 = 0
    /// The bulb was told to recall a preset that this app hasn't seen.
    private var awaitsUnknownPreset = false
    /// Active BLE connection's confirmed state/timing/presets and still-in-flight writes, kept
    /// across transport switching so re-selecting a connected bulb preserves pending edits and
    /// unrelated write failures never erase an already-confirmed fade or identify.
    private var bleSessionDeviceId: String?
    private var confirmedBle = BulbSnapshot()
    private var bleAwaitsUnknownPreset = false
    private var nextBleWriteTag: UInt64 = 0
    private var bleWriteCommands: [UInt64: (command: BulbCommand, atMs: UInt64, unknownAtIssue: Bool)] = [:]
    private var lastStateRequest = Date.distantPast
    var debounceNanoseconds: UInt64 = 55_000_000 // ~55ms throttle for smooth slider dragging

    private let defaults: UserDefaults
    @Published private var bleDiagnostics: BulbDiagnostics?

    var diagnostics: BulbDiagnostics? {
        guard activeTransportKind == .ble, readyForCommands else { return nil }
        return bleDiagnostics
    }

    private func crashKey(_ id: String) -> String { "lastViewedCrash." + id }

    var hasNewCrash: Bool {
        guard let token = diagnostics?.token else { return false }
        return defaults.string(forKey: crashKey(activeDeviceId)) != token
    }

    func reportShown(deviceId: String, token: String) {
        guard deviceId == activeDeviceId, diagnostics?.token == token, hasNewCrash else { return }
        objectWillChange.send()
        defaults.set(token, forKey: crashKey(deviceId))
    }

    public init(startBackgroundTick: Bool = true, defaults: UserDefaults = .standard) {
        self.defaults = defaults
        let sim = SimBulbTransport(startTicker: startBackgroundTick)
        let ble = CoreBluetoothTransport()
        let ws = WsSimTransport()

        self.simTransport = sim
        self.bleTransport = ble
        self.wsTransport = ws

        let initial = (try? sim.bulb(for: "sim-1")?.snapshot(nowMs: 0)) ?? BulbSnapshot()
        self.shown = initial
        self.sent = initial
        self.paletteSwatches = BulbCoreBridge.paletteSwatches()
        if case let .sequence(stops, len, _, _) = CustomPattern.defaultSequence() {
            self.sequenceStops = Array(stops.prefix(Int(len)))
        }
        if case let .paint3x3(leds, _, _) = CustomPattern.defaultPaint3x3() {
            self.paintLeds = leds
        }
        self.simDevices = sim.devices
        self.unconfirmed = [initial.state]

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

        bleTransport.onDiagnostics = { [weak self] value in
            guard let self else { return }
            if let value, value.record == nil, let id = self.bleTransport.activeDeviceId {
                self.defaults.removeObject(forKey: self.crashKey(id))
            }
            self.bleDiagnostics = value
        }
        bleTransport.onServicesInvalidated = { [weak self] in
            self?.resetBleSession()
        }
        bleTransport.onServicesRestored = { [weak self] id in
            guard let self, self.activeTransportKind == .ble, self.activeDeviceId == id else { return }
            self.activateRemote(.ble, id: id)
        }
        // The status stays .connecting through discovery and the initial reads.
        bleTransport.onLinkEstablished = { [weak self] in self?.objectWillChange.send() }
        bleTransport.onStatusChanged = { [weak self] status in
            guard let self else { return }
            self.bleStatus = status
            switch status {
            case .disconnected, .unavailable, .connecting:
                self.resetBleSession()
            default:
                break
            }
        }
        bleTransport.onDevicesChanged = { [weak self] list in
            self?.bleDevices = list
        }
        bleTransport.onStateUpdate = { [weak self] next in
            guard let self, self.bleTransport.isConnected,
                  let currentId = self.bleTransport.activeDeviceId,
                  self.bleSessionDeviceId == currentId else { return }
            self.confirmedBle.state = next
            if !self.bleTransport.hasPendingWrites
                && (self.activeTransportKind != .ble || self.sending == 0) {
                self.bleAwaitsUnknownPreset = false
            }
            guard self.activeTransportKind == .ble, self.activeDeviceId == currentId else { return }
            self.applyIncomingState(next)
        }
        bleTransport.onTelemetryUpdate = { [weak self] next in
            guard let self, self.bleTransport.isConnected,
                  let currentId = self.bleTransport.activeDeviceId,
                  self.bleSessionDeviceId == currentId else { return }
            if !self.fadeContinues(next, in: self.confirmedBle) {
                self.confirmedBle.clearFade()
            }
            if next.isSleeping {
                self.confirmedBle.identifyUntilMs = 0
            }
            self.confirmedBle.telemetry = next
            guard self.activeTransportKind == .ble, self.activeDeviceId == currentId else { return }
            self.applyIncomingTelemetry(next)
        }
        bleTransport.onWriteDropped = { [weak self] tag in
            self?.bleWriteCommands.removeValue(forKey: tag)
        }
        bleTransport.onWriteSucceeded = { [weak self] tag in
            guard let self, let tag, let entry = self.bleWriteCommands.removeValue(forKey: tag) else { return }
            self.confirmedBle = self.apply(entry.command, to: self.confirmedBle, atMs: entry.atMs)
            switch entry.command {
            case let .recallPreset(slot) where self.confirmedBle.presets.indices.contains(Int(slot)):
                self.bleAwaitsUnknownPreset = !self.confirmedBle.presets[Int(slot)].occupied
            case let .savePreset(slot)
                where (entry.unknownAtIssue || self.bleAwaitsUnknownPreset)
                    && self.confirmedBle.presets.indices.contains(Int(slot)):
                self.confirmedBle.presets[Int(slot)] = PresetSlot()
            default:
                break
            }
        }
        bleTransport.onWriteFailed = { [weak self] error in
            guard let self, error as? BulbTransportError == .commandTimedOut,
                  let id = self.bleTransport.activeDeviceId else { return }
            let displayed = self.activeTransportKind == .ble && self.activeDeviceId == id
            guard displayed || self.connectingKind == .ble else { return }
            // Clock sync can time out between setup and activation. Only roll back a
            // session whose confirmed snapshot we actually have.
            if displayed && self.bleSessionDeviceId == id {
                self.sent = self.confirmedBle
            }
            self.resetBleSession()
            self.lastError = error.localizedDescription
        }
        bleTransport.onWriteRejected = { [weak self] tag, error, reportError in
            guard let self else { return }
            if let tag {
                self.bleWriteCommands.removeValue(forKey: tag)
            }
            guard self.bleTransport.isConnected,
                  let currentId = self.bleTransport.activeDeviceId,
                  self.bleSessionDeviceId == currentId else { return }
            self.bleAwaitsUnknownPreset = true
            guard self.activeTransportKind == .ble, self.activeDeviceId == currentId else { return }
            // Roll back only unconfirmed effects while preserving previously confirmed fades,
            // identify timing, and presets.
            self.sent = self.rebuiltBleSnapshot().snapshot
            self.awaitsUnknownPreset = true
            self.showPendingEdits()
            if reportError {
                self.lastError = error.localizedDescription
            }
        }

        wsTransport.onStatusChanged = { [weak self] status in
            guard let self else { return }
            self.wsStatus = status
            if status == .disconnected && self.activeTransportKind == .wsHub {
                self.resetPendingCommands()
            }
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

    private func applyIncomingTelemetry(_ next: DeviceTelemetry) {
        // The bulb reports its telemetry every second, so nothing is lost by skipping an old one.
        if awaitsAnswer { return }
        // The bulb only reports changes. Ask again when an edit's echo never came.
        // Each request also returns telemetry, so space them out.
        let now = now()
        if !isConfirmed, now.timeIntervalSince(lastStateRequest) >= 0.5 {
            lastStateRequest = now
            sendCommand(.requestState)
        }
        if activeTransportKind == .simulator, let live = try? simTransport.bulb()?.snapshot(nowMs: nowMs) {
            sent.presets = live.presets
            sent.fadeUntilMs = live.fadeTotalMs == sent.fadeTotalMs ? steady(sent.fadeUntilMs, live.fadeUntilMs) : live.fadeUntilMs
            sent.fadeTotalMs = live.fadeTotalMs
            sent.identifyUntilMs = steady(sent.identifyUntilMs, live.identifyUntilMs)
        } else if !fadeContinues(next) {
            sent.clearFade()
        }
        if next.isSleeping { sent.identifyUntilMs = 0 }
        sent.telemetry = next
        showPendingEdits()
    }

    /// The simulator moves in steps of 250 ms. A fade or flash that followed them would stutter.
    private func steady(_ shown: UInt64, _ live: UInt64) -> UInt64 {
        let (shownEnd, liveEnd) = (max(shown, nowMs), max(live, nowMs))
        return max(shownEnd, liveEnd) - min(shownEnd, liveEnd) < 400 ? shown : live
    }

    /// Whether the bulb is in the last state this app expects. Quick edits can end where they
    /// started, and their reports can be joined into one. An old report can also look like that,
    /// so the steps in between stay in the list to recognize theirs.
    private var isConfirmed: Bool { unconfirmed.first == unconfirmed.last }

    /// Whether a report can still be from before the last command. State reports can be matched to
    /// the command they answer, but telemetry can't.
    private var awaitsAnswer: Bool {
        let now = now()
        return sending > 0
            || (!isConfirmed && now.timeIntervalSince(lastEdit) < 2)
            || (activeTransportKind == .wsHub && now.timeIntervalSince(lastPrediction) < 0.4)
    }

    /// Whether the bulb can still be in the fade this app started. It doesn't report fades, but its
    /// countdown has to end with this one. A sleep timer set since then counts on top of it.
    private func fadeContinues(_ next: DeviceTelemetry, in snapshot: BulbSnapshot? = nil) -> Bool {
        let base = snapshot ?? sent
        let left = Int(base.fadeUntilMs) - Int(nowMs)
        let countdown = Int(next.sleepRemainingSecs) * 1000
        let timer = Int(base.state.sleep.timerMins) * 60_000
        // A report queued before the preview clock advanced can repeat the
        // last sample. It says nothing new about an unfinished fade.
        if left > 0, countdown > 0, !next.isSleeping,
           next.uptimeSecs == base.telemetry.uptimeSecs,
           next.sleepRemainingSecs == base.telemetry.sleepRemainingSecs {
            return true
        }
        // Allow for the time the command took, and for whole seconds.
        let ends = { (expected: Int) in abs(countdown - expected) <= 2000 }
        return countdown > 0 && (ends(left) || (countdown > timer && ends(left + timer)))
    }

    private func applyIncomingState(_ next: BulbState) {
        // The bulb reports again after a command that is only now on its way to the transport.
        if activeTransportKind == .ble, sending > 0 { return }
        // Echoes arrive in order and can lag behind quick edits. Keep the newest
        // until the bulb confirms it. Follow a state this app didn't expect, or any
        // state once an echo is long overdue because its write was lost.
        if now().timeIntervalSince(lastEdit) < 2, let index = unconfirmed.firstIndex(of: next) {
            unconfirmed.removeFirst(index)
            if !isConfirmed { return }
        } else {
            unconfirmed = [next]
        }
        if sending == 0
            && !(activeTransportKind == .wsHub && wsTransport.hasPendingWrite)
            && !(activeTransportKind == .ble && bleTransport.hasPendingWrites) {
            awaitsUnknownPreset = false
        }
        let previous = state.mode
        sent.state = next
        showPendingEdits()
        if state.mode != previous { openActiveMode() }
    }

    /// Bulb reports don't include edits that haven't been sent yet, so apply those on top.
    private func showPendingEdits() {
        shown = pendingWrites.values.reduce(sent) { apply($1.command, to: $0) }
    }

    /// Rust decides what a command does. One that can't be encoded never reaches the bulb.
    private func apply(_ command: BulbCommand, to bulb: BulbSnapshot, atMs: UInt64? = nil) -> BulbSnapshot {
        (try? BulbCoreBridge.apply(command, to: bulb, nowMs: atMs ?? nowMs)) ?? bulb
    }

    // A reconnect can select the same device before a queued send gets to run.
    private func resetPendingCommands() {
        cancelPendingWrites()
        showPendingEdits()
        transportSession &+= 1
        sending = 0
    }

    private func resetBleSession() {
        if activeTransportKind == .ble { resetPendingCommands() }
        bleSessionDeviceId = nil
        confirmedBle = BulbSnapshot()
        bleAwaitsUnknownPreset = false
        bleWriteCommands.removeAll()
    }

    private func rebuiltBleSnapshot() -> (snapshot: BulbSnapshot, awaitsUnknownPreset: Bool) {
        var snapshot = confirmedBle
        var unknown = bleAwaitsUnknownPreset
        for tag in bleWriteCommands.keys.sorted() {
            guard let entry = bleWriteCommands[tag] else { continue }
            snapshot = apply(entry.command, to: snapshot, atMs: entry.atMs)
            switch entry.command {
            case let .recallPreset(slot) where snapshot.presets.indices.contains(Int(slot)):
                unknown = !snapshot.presets[Int(slot)].occupied
            case let .savePreset(slot)
                where (unknown || entry.unknownAtIssue) && snapshot.presets.indices.contains(Int(slot)):
                snapshot.presets[Int(slot)] = PresetSlot()
            default:
                break
            }
        }
        return (snapshot, unknown)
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
        case .builtin, .unknown:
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

    private var nowMs: UInt64 { previewMs(at: now()) }

    private func previewMs(at date: Date) -> UInt64 {
        UInt64(max(0, date.timeIntervalSince(clockStart) * 1000))
    }

    var animatesPreview: Bool {
        if nowMs < shown.identifyUntilMs { return true }
        guard state.power, !telemetry.isSleeping else { return false }
        if shown.fadeTotalMs > 0 { return true }
        switch state.mode {
        case .solid, .builtin(.solid, _), .custom(.paint3x3(_, .static, _)), .unknown: return false
        default: return true
        }
    }

    /// Use optimistic state for the preview before debounced writes reach the transport.
    public func renderFrame(at date: Date = Date()) -> [Rgbw] {
        let ms = previewMs(at: date)
        return (try? BulbCoreBridge.renderFrame(
            state: state,
            timeMs: ms,
            identify: ms < shown.identifyUntilMs,
            fadeScale: shown.fadeScale(atMs: ms)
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

    private struct TaggedWrite {
        let command: BulbCommand
        let tag: UInt64?
        let expectsState: Bool
    }

    public func sendCommand(_ command: BulbCommand, debounceKey: String? = nil) {
        guard readyForCommands else { return }
        let writes = orderedWrites(for: command)
        let kind = activeTransportKind
        let id = activeDeviceId
        let session = transportSession
        if let key = debounceKey {
            pendingWrites.removeValue(forKey: key)?.task.cancel()
        }
        let immediateItems = debounceKey == nil ? markSent(writes) : nil
        let task = Task { [weak self] in
            let items: [TaggedWrite]
            if let key = debounceKey {
                try? await Task.sleep(nanoseconds: self?.debounceNanoseconds ?? 55_000_000)
                guard !Task.isCancelled, let self, self.transportSession == session else { return }
                self.pendingWrites[key] = nil
                items = self.markSent(writes)
            } else {
                items = immediateItems ?? []
            }
            await self?.dispatchGatt(items, kind: kind, id: id, session: session)
        }
        if let key = debounceKey {
            pendingWrites[key] = (command, task)
        }
        showPendingEdits()
    }

    /// Async direct send (awaits GATT write completion — ideal for deterministic tests and sequential ops).
    /// The screen follows the bulb's answer.
    public func sendCommandNow(_ command: BulbCommand) async {
        guard readyForCommands else { return }
        let writes = orderedWrites(for: command)
        let session = transportSession
        let items = markSent(writes)
        await dispatchGatt(items, kind: activeTransportKind, id: activeDeviceId, session: session)
    }

    /// Expect these commands to take effect, and the bulb to echo each new state. `dispatchGatt`
    /// has to follow.
    private func markSent(_ writes: [BulbCommand]) -> [TaggedWrite] {
        sending += 1
        var items: [TaggedWrite] = []
        items.reserveCapacity(writes.count)
        let atMs = nowMs
        for command in writes {
            let previous = sent
            let wasUnknown = awaitsUnknownPreset
            sent = apply(command, to: sent, atMs: atMs)
            if sent != previous { lastPrediction = now() }
            switch command {
            case let .recallPreset(slot) where sent.presets.indices.contains(Int(slot)):
                awaitsUnknownPreset = !sent.presets[Int(slot)].occupied
            case let .savePreset(slot) where wasUnknown && sent.presets.indices.contains(Int(slot)):
                sent.presets[Int(slot)] = PresetSlot() // It saves what the app hasn't seen yet.
            default: break
            }
            let expectsState: Bool
            switch command {
            case .recallPreset, .requestState:
                expectsState = true
            default:
                expectsState = sent.state != previous.state
            }
            let tag: UInt64?
            if activeTransportKind == .ble {
                tag = trackBleWrite(command, atMs: atMs, wasUnknown: wasUnknown)
            } else {
                tag = nil
            }
            items.append(TaggedWrite(command: command, tag: tag, expectsState: expectsState))
            if sent.state != previous.state, activeTransportKind != .ble {
                unconfirmed.append(sent.state)
                lastEdit = now()
            }
        }
        return items
    }

    private func trackBleWrite(_ command: BulbCommand, atMs: UInt64, wasUnknown: Bool) -> UInt64 {
        nextBleWriteTag &+= 1
        bleWriteCommands[nextBleWriteTag] = (command, atMs, wasUnknown)
        return nextBleWriteTag
    }

    private func dispatchGatt(_ items: [TaggedWrite], kind: BulbDeviceKind, id: String, session: UInt64) async {
        var decremented = false
        var enqueuedCount = 0
        func finishSending() {
            guard !decremented else { return }
            decremented = true
            if transportSession == session {
                sending = max(0, sending - 1)
            }
        }
        defer {
            finishSending()
            for item in items.dropFirst(enqueuedCount) {
                if let tag = item.tag {
                    bleWriteCommands.removeValue(forKey: tag)
                }
            }
            if enqueuedCount < items.count, kind == .ble, transportSession == session,
               activeTransportKind == kind, activeDeviceId == id, readyForCommands {
                // A locally rejected command never gets a peripheral acknowledgement.
                (sent, awaitsUnknownPreset) = rebuiltBleSnapshot()
                showPendingEdits()
            }
        }
        do {
            for (index, item) in items.enumerated() {
                guard transportSession == session, activeTransportKind == kind, activeDeviceId == id,
                      activeTransport.activeDeviceId == id else { return }
                let bytes = try BulbCoreBridge.encodeCommand(item.command)
                if kind == .simulator, index == items.count - 1 {
                    // SimBulbTransport emits state and telemetry synchronously inside writeGattCommand.
                    // Release this batch's sending count right before its final write so telemetry
                    // lands immediately unless another send batch is still queued behind it.
                    finishSending()
                }
                if kind == .ble {
                    try bleTransport.enqueueCommand(bytes, tag: item.tag, expectsState: item.expectsState)
                } else {
                    try await activeTransport.writeGattCommand(bytes)
                }
                enqueuedCount = index + 1
            }
            if transportSession == session { lastError = nil }
        } catch {
            if transportSession == session { lastError = error.localizedDescription }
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
        sendCommand(.setPower(on: on))
    }

    public func setBrightness(_ brightness: UInt8, debounced: Bool = true) {
        sendCommand(.setBrightness(brightness: brightness), debounceKey: debounced ? "brightness" : nil)
    }

    // MARK: Solid Color, Color Mode vs White Mode

    public func setSolidColor(_ color: Rgbw, debounced: Bool = false) {
        if selectedTab != .white { solidDraft = color }
        if selectedTab == .white || color.whiteTemperature != nil { whiteDraft = color }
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
        let params: PatternParams
        if case let .builtin(currentPat, currentParams) = state.mode, currentPat == pattern {
            params = currentParams
        } else {
            params = BulbCoreBridge.defaultPatternParams(for: pattern)
        }
        sendCommand(.setBuiltinPattern(pattern: pattern, params: params))
    }

    public func updatePatternParams(_ params: PatternParams, debounced: Bool = true) {
        // Without a pattern that this app knows, there is nothing to adjust.
        guard let pattern = activeBuiltinPattern else { return }
        sendCommand(
            .setBuiltinPattern(pattern: pattern, params: params),
            debounceKey: debounced ? "pattern_params" : nil
        )
    }

    // MARK: Custom Pattern Builder (Sequence & 3x3 Paint)

    public func applyCustomSequence(debounced: Bool = false) {
        let safeStops = sequenceStops.isEmpty ? [CustomStop()] : sequenceStops
        let normalized = CustomPattern.normalizedStops(safeStops)
        let len = UInt8(min(max(safeStops.count, 1), BulbHardware.maxCustomStops))
        let custom = CustomPattern.sequence(
            stops: normalized,
            len: len,
            transition: sequenceTransition,
            speed: sequenceSpeed
        )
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
            timeMs: previewMs(at: date),
            identify: previewMs(at: date) < shown.identifyUntilMs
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
        let normalized = CustomPattern.normalizedLeds(paintLeds)
        let custom = CustomPattern.paint3x3(leds: normalized, motion: paintMotion, speed: paintSpeed)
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

    enum WakeEdit {
        case button(Bool)
        case bluetooth(UInt16)

        func applying(to sleep: SleepConfig) -> SleepConfig {
            var next = sleep
            switch self {
            case .button(let enabled): next.wakeOnButton = enabled
            case .bluetooth(let seconds): next.bleWakeIntervalSecs = seconds
            }
            return next
        }
    }

    struct WakeConfirmation: Identifiable {
        let id = UUID()
        fileprivate let session: UInt64
        fileprivate let connection: UInt64
        fileprivate let edit: WakeEdit
    }

    func requestWakeEdit(_ edit: WakeEdit) -> WakeConfirmation? {
        guard readyForCommands else { return nil }
        let next = edit.applying(to: state.sleep)
        guard next != state.sleep else { return nil }
        if !next.wakeOnButton && next.bleWakeIntervalSecs == 0 {
            return WakeConfirmation(session: transportSession, connection: connectionGeneration, edit: edit)
        }
        sendCommand(.setSleepConfig(sleep: next))
        return nil
    }

    func confirmWakeEdit(_ confirmation: WakeConfirmation) {
        // Reconnecting to a hub can reuse the same device ID and transport.
        guard readyForCommands, confirmation.session == transportSession,
              confirmation.connection == connectionGeneration else { return }
        let next = confirmation.edit.applying(to: state.sleep)
        guard next != state.sleep else { return }
        sendCommand(.setSleepConfig(sleep: next))
    }

    public func setSleepTimer(minutes: UInt16) {
        var cfg = state.sleep
        cfg.timerMins = minutes
        sendCommand(.setSleepConfig(sleep: cfg))
    }

    public func setFadeOutSecs(_ secs: UInt16, debounced: Bool = true) {
        var cfg = state.sleep
        cfg.fadeOutSecs = secs
        sendCommand(.setSleepConfig(sleep: cfg), debounceKey: debounced ? "sleep_cfg" : nil)
    }

    public func setSchedule(enabled: Bool, onMinute: UInt16, offMinute: UInt16) {
        var cfg = state.sleep
        cfg.schedule = DailySchedule(
            enabled: enabled,
            onMinute: onMinute % 1440,
            offMinute: offMinute % 1440
        )
        sendCommand(.setSleepConfig(sleep: cfg))
    }

    public func setLowBatteryMv(_ mv: UInt16) {
        var cfg = state.sleep
        cfg.lowBatteryMv = mv
        sendCommand(.setSleepConfig(sleep: cfg))
    }

    public func sleepNow() {
        sendCommand(.sleepNow(fadeOutSecs: state.sleep.fadeOutSecs))
    }

    public func wake() {
        sendCommand(.wake)
    }

    public func recallPreset(_ slot: UInt8) {
        guard Int(slot) < BulbHardware.presetCount else { return }
        sendCommand(.recallPreset(slot: slot))
        if presets[Int(slot)].occupied { openActiveMode() }
    }

    public func savePreset(_ slot: UInt8) {
        guard Int(slot) < BulbHardware.presetCount else { return }
        sendCommand(.savePreset(slot: slot))
    }

    public func identify() {
        sendCommand(.identify)
    }

    public func setPowerLimit(_ ma: UInt16, debounced: Bool = true) {
        sendCommand(.setPowerLimit(limitMa: ma), debounceKey: debounced ? "power_limit" : nil)
    }

    public func setName(_ name: String) {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, trimmed.utf8.count <= 24 else { return }
        sendCommand(.setName(name: trimmed))
    }

    var scheduleNeedsClock: Bool {
        state.sleep.schedule.enabled && !telemetry.clockSynced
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

    func prepareForFirmwareUpdate() {
        cancelPendingWrites()
        showPendingEdits()
    }

    public func selectSimDevice(_ id: String) {
        switchToSimDevice(id, cancelPendingConnection: true)
    }

    private func switchToSimDevice(_ id: String, cancelPendingConnection: Bool) {
        guard let bulb = simTransport.bulb(for: id) else { return }
        if cancelPendingConnection { cancelConnection() }
        cancelPendingWrites()
        if activeTransportKind != .simulator || activeDeviceId != id {
            transportSession &+= 1
            sending = 0
        }
        consoleHistory.removeAll()
        activeTransportKind = .simulator
        activeDeviceId = id
        unconfirmed = []
        sent = (try? bulb.snapshot(nowMs: nowMs)) ?? BulbSnapshot()
        do {
            try simTransport.connect(deviceId: id)
            openActiveMode()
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
        case .ble:
            return bleTransport.isConnected
                && bleTransport.activeDeviceId == activeDeviceId
                && bleSessionDeviceId == activeDeviceId
                && bleTransport.cachedState() != nil
                && bleTransport.cachedTelemetry() != nil
        case .wsHub: return wsTransport.isConnected && wsTransport.activeDeviceId == activeDeviceId && wsTransport.cachedState(for: activeDeviceId) != nil
        }
    }

    private func activateRemote(_ kind: BulbDeviceKind, id: String) {
        // A link can end between setup resuming its continuation and this task running.
        // Keep the selected bulb's last snapshot and the error when a reconnect falls through.
        let lostLink = kind == .ble && (!bleTransport.isConnected || bleTransport.activeDeviceId != id)
        if lostLink && activeTransportKind == .ble && activeDeviceId == id { return }
        cancelPendingWrites()
        if activeTransportKind != kind || activeDeviceId != id {
            transportSession &+= 1
            sending = 0
        }
        consoleHistory.removeAll()
        activeTransportKind = kind
        activeDeviceId = id
        // The protocol doesn't expose a remote slot directory. Never show another
        // bulb's preset previews, name or telemetry while waiting for its first read.
        if kind == .ble {
            if lostLink {
                // A newly selected bulb did finish setup. Leave it selected for Reconnect
                // without claiming a live session or displaying the previous device's data.
                resetBleSession()
                sent = BulbSnapshot()
                sent.state.name = bleDevices.first { $0.id == id }?.name ?? "Bluetooth bulb"
                awaitsUnknownPreset = false
            } else if bleSessionDeviceId == id {
                (sent, awaitsUnknownPreset) = rebuiltBleSnapshot()
                if bleTransport.hasPendingWrites { awaitsUnknownPreset = true }
            } else {
                resetBleSession()
                bleSessionDeviceId = id
                confirmedBle = BulbSnapshot()
                confirmedBle.state = bleTransport.cachedState() ?? BulbState(name: bleDevices.first { $0.id == id }?.name ?? "Bluetooth bulb")
                confirmedBle.telemetry = bleTransport.cachedTelemetry() ?? DeviceTelemetry()
                sent = confirmedBle
                awaitsUnknownPreset = bleTransport.hasPendingWrites
            }
        } else {
            sent = BulbSnapshot()
            sent.state = wsTransport.cachedState(for: id) ?? BulbState(name: "Simulator hub")
            sent.telemetry = wsTransport.cachedTelemetry(for: id) ?? DeviceTelemetry()
            awaitsUnknownPreset = wsTransport.hasPendingWrite
        }
        showPendingEdits()
        unconfirmed = [state]
        lastPrediction = .distantPast
        openActiveMode()
        if !lostLink { lastError = nil }
    }

    // The last choice wins, even when an earlier radio or socket request finishes late.
    func cancelConnection(for kind: BulbDeviceKind? = nil) {
        if kind == nil || connectingKind == kind {
            connectionGeneration &+= 1
            connectionTask?.cancel()
            connectionTask = nil
            connectingKind = nil
        }
        if (kind == nil || kind == .ble), bleStatus == .connecting { bleTransport.disconnect() }
        if (kind == nil || kind == .wsHub), wsStatus == .connecting { wsTransport.disconnect() }
    }

    private func connectRemote(_ kind: BulbDeviceKind, using connect: @escaping @MainActor () async throws -> String) {
        cancelConnection()
        connectionGeneration &+= 1
        let generation = connectionGeneration
        connectingKind = kind
        connectionTask = Task { [weak self] in
            defer {
                if self?.connectionGeneration == generation {
                    self?.connectionTask = nil
                    self?.connectingKind = nil
                }
            }
            do {
                try Task.checkCancellation()
                let id = try await connect()
                if !Task.isCancelled, self?.connectionGeneration == generation {
                    self?.activateRemote(kind, id: id)
                }
            } catch {
                if !Task.isCancelled, self?.connectionGeneration == generation {
                    self?.lastError = error.localizedDescription
                }
            }
        }
    }

    // Disconnecting explicitly switches to a simulator. An unexpected drop keeps the
    // selected bulb so the user can reopen exactly that session without another scan.
    var canReconnectBluetooth: Bool {
        activeTransportKind == .ble && bleStatus == .disconnected && !isConnectingRemote
            && (bleDevices.contains { $0.id == activeDeviceId } || UUID(uuidString: activeDeviceId) != nil)
    }

    func reconnectBluetooth() {
        guard canReconnectBluetooth else { return }
        connectBLEDevice(activeDeviceId)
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
        cancelConnection(for: .ble)
        bleTransport.disconnect()
        if activeTransportKind == .ble { switchToSimDevice("sim-1", cancelPendingConnection: false) }
    }

    public func disconnectWSHub() {
        cancelConnection(for: .wsHub)
        wsTransport.disconnect()
        if activeTransportKind == .wsHub { switchToSimDevice("sim-1", cancelPendingConnection: false) }
    }

    // MARK: Shared Text Command Interface (`bulb_core::text_cmd`)

    @discardableResult
    public func runTextCommand(_ line: String) async -> TextResult {
        let trimmed = line.trimmingCharacters(in: .whitespacesAndNewlines)
        let kind = activeTransportKind
        let id = activeDeviceId
        let generation = connectionGeneration
        let gattBefore = kind != .simulator || pendingWrites["sleep_cfg"] != nil
            ? BulbCoreBridge.parseTextCommandToGatt(trimmed, state: state)
            : nil
        var result: TextResult
        let editsSleep = gattBefore?.starts(with: [0x01, 0x06]) == true
        // SetSleepConfig replaces every field. Merge the slider draft before another
        // edit can overtake it, even if Bluetooth hasn't echoed the last write yet.
        if kind == .ble, readyForCommands, editsSleep, let packet = gattBefore,
           let next = try? BulbCoreBridge.apply(packet: packet, to: sent, nowMs: nowMs) {
            pendingWrites.removeValue(forKey: "sleep_cfg")?.task.cancel()
            let changed = next.state != sent.state
            let tag = trackBleWrite(.setSleepConfig(sleep: next.state.sleep), atMs: nowMs, wasUnknown: awaitsUnknownPreset)
            sent = next
            showPendingEdits()
            result = await bleTransport.sendConsolePacket(packet, tag: tag, expectsState: changed)
            if result.ok { result.state.sleep = next.state.sleep }
        } else {
            // Simulators parse the line against their own state.
            if kind != .ble, editsSleep, let draft = pendingWrites["sleep_cfg"] {
                let session = transportSession
                await sendCommandNow(draft.command)
                guard session == transportSession else {
                    return TextResult(ok: false, message: "Device changed", gattHex: nil,
                                      state: state, telemetry: telemetry, frame: [])
                }
            }
            result = await activeTransport.execTextCommand(trimmed, currentState: state)
        }
        // Show a disconnect error on the original console, never on a reconnected hub
        // that happens to use the same bulb ID.
        if kind == .wsHub, generation != connectionGeneration { return result }
        let savedSlot: Int? = if result.ok, kind != .simulator, let bytes = gattBefore,
                                 bytes.count == 3, bytes[0] == 0x01, bytes[1] == 0x0B {
            Int(bytes[2])
        } else {
            nil
        }
        if let slot = savedSlot, kind == .ble, bleSessionDeviceId == id,
           confirmedBle.presets.indices.contains(slot) {
            confirmedBle.presets[slot] = PresetSlot()
        }
        guard activeTransportKind == kind, activeDeviceId == id else { return result }

        if let slot = savedSlot, sent.presets.indices.contains(slot) {
            // Protocol v1 opcode 0x0B = SavePreset { slot }; only invalidate when the command
            // actually executed (not inspect-only `ble preset save ...` where `gattBefore == nil`).
            sent.presets[slot] = PresetSlot()
            showPendingEdits()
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
