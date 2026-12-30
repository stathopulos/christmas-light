import CoreBluetooth
import Foundation

// MARK: - Transport Shared Types

public enum BulbDeviceKind: String, Codable, Equatable, Hashable, Sendable {
    case simulator
    case ble
    case wsHub

    public var symbolName: String {
        switch self {
        case .simulator: return "cpu"
        case .ble: return "antenna.radiowaves.left.and.right"
        case .wsHub: return "network"
        }
    }
}

public struct BulbDeviceDescriptor: Identifiable, Equatable, Hashable, Sendable {
    public let id: String
    public var name: String
    public let kind: BulbDeviceKind
    public var rssi: Int?

    public init(id: String, name: String, kind: BulbDeviceKind, rssi: Int? = nil) {
        self.id = id
        self.name = name
        self.kind = kind
        self.rssi = rssi
    }
}

public enum BulbConnectionStatus: Equatable, Sendable {
    case disconnected
    case scanning
    case connecting
    case connected
    case unavailable(String)
}

public enum BulbTransportError: Error, LocalizedError, Equatable, Sendable {
    case commandTooLarge(size: Int, limit: Int)
    case setupTimedOut
    case commandTimedOut
    case commandDiscarded
    case notConnected
    case deviceNotFound(String)
    case bluetoothUnavailable(String)
    case characteristicMissing(String)
    case invalidURL(String)
    case webSocketError(String)

    public var errorDescription: String? {
        switch self {
        case let .commandTooLarge(size, limit):
            return "This command needs \(size) bytes. This Bluetooth connection allows only \(limit) bytes per command."
        case .setupTimedOut:
            return "Timed out reading the bulb. Reconnect to try again."
        case .commandTimedOut:
            return "Bluetooth timed out. The last command may have reached the bulb. Reconnect to check its state."
        case .commandDiscarded:
            return "Command not sent because an earlier command timed out. Reconnect to check the bulb."
        case .notConnected:
            return "No bulb connected"
        case let .deviceNotFound(id):
            return "Bulb '\(id)' not found"
        case let .bluetoothUnavailable(reason):
            return "Bluetooth unavailable: \(reason)"
        case let .characteristicMissing(name):
            return "GATT characteristic missing: \(name)"
        case let .invalidURL(url):
            return "Invalid WebSocket URL: \(url)"
        case let .webSocketError(msg):
            return "WebSocket error: \(msg)"
        }
    }
}

struct BluetoothOperationTimedOut: Error, Equatable {}

// MARK: - BulbTransport Protocol

/// Unified transport abstraction over local Rust Virtual Bulbs, real CoreBluetooth BLE, and `bulb sim-server` WebSocket.
@MainActor
public protocol BulbTransport: AnyObject {
    var kind: BulbDeviceKind { get }
    var activeDeviceId: String? { get }
    var isConnected: Bool { get }

    func connect(deviceId: String) async throws
    func disconnect() async
    func writeGattCommand(_ bytes: Data) async throws
    func readState() async throws -> BulbState
    func readTelemetry() async throws -> DeviceTelemetry
    func renderLiveFrame(state: BulbState, timeMs: UInt64) -> [Rgbw]
    func execTextCommand(_ line: String, currentState: BulbState) async -> TextResult
}

// MARK: - SimBulbTransport (RustVirtualBulb x2 + 250ms Tick)

/// Local simulator transport hosting two independent Rust `VirtualBulb` instances:
/// - `sim-1`: `"Porch Left"` (Warm White)
/// - `sim-2`: `"Tree Top"` (Fire)
@MainActor
public final class SimBulbTransport: BulbTransport {
    public let kind: BulbDeviceKind = .simulator

    private struct Entry {
        let id: String
        let bulb: RustVirtualBulb
    }

    private var entries: [Entry]
    public private(set) var activeDeviceId: String?
    public var isConnected: Bool { activeDeviceId != nil }

    private var tickTask: Task<Void, Never>?

    public var onStateUpdate: ((BulbState) -> Void)?
    public var onTelemetryUpdate: ((DeviceTelemetry) -> Void)?
    public var onDevicesChanged: (([BulbDeviceDescriptor]) -> Void)?

    public init(startTicker: Bool = true) {
        let porch = RustVirtualBulb(name: "Porch Left")
        let tree = RustVirtualBulb(name: "Tree Top")

        if let fireBytes = try? BulbCoreBridge.encodeCommand(
            .setBuiltinPattern(
                pattern: .fire,
                params: BulbCoreBridge.defaultPatternParams(for: .fire)
            )
        ) {
            try? tree.writeGatt(fireBytes)
        }

        self.entries = [
            Entry(id: "sim-1", bulb: porch),
            Entry(id: "sim-2", bulb: tree),
        ]
        self.activeDeviceId = "sim-1"

        if startTicker {
            startBackgroundTicker()
        }
    }

    deinit {
        tickTask?.cancel()
    }

    public var devices: [BulbDeviceDescriptor] {
        entries.map { entry in
            let name = (try? entry.bulb.state().name) ?? entry.id
            return BulbDeviceDescriptor(id: entry.id, name: name, kind: .simulator)
        }
    }

    public func bulb(for id: String? = nil) -> RustVirtualBulb? {
        let targetId = id ?? activeDeviceId
        guard let targetId else { return nil }
        return entries.first(where: { $0.id == targetId })?.bulb
    }

    public func startBackgroundTicker() {
        tickTask?.cancel()
        tickTask = Task { [weak self] in
            var tickCount: UInt64 = 0
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(250))
                guard !Task.isCancelled, let self else { break }
                tickCount &+= 1
                self.stepTick(deltaMs: 250, emitTelemetry: tickCount % 2 == 0)
            }
        }
    }

    public func stopBackgroundTicker() {
        tickTask?.cancel()
        tickTask = nil
    }

    /// Deterministically advance all simulated bulbs by `deltaMs` (useful for background loop & unit tests).
    public func stepTick(deltaMs: UInt64, emitTelemetry: Bool = true) {
        let activeBulb = bulb()
        let prevPower = try? activeBulb?.state().power
        let prevSleep = try? activeBulb?.telemetry().isSleeping

        for entry in entries {
            entry.bulb.tick(deltaMs: deltaMs)
        }

        guard let activeBulb else { return }
        if let stateBytes = try? activeBulb.readStateGatt(),
           let decodedState = try? BulbCoreBridge.decodeState(stateBytes) {
            let changedPower = prevPower != decodedState.power
            if changedPower || (prevSleep != (try? activeBulb.telemetry().isSleeping)) {
                onStateUpdate?(decodedState)
            }
        }
        if emitTelemetry,
           let telBytes = try? activeBulb.readTelemetryGatt(),
           let decodedTel = try? BulbCoreBridge.decodeTelemetry(telBytes) {
            onTelemetryUpdate?(decodedTel)
        }
    }

    public func connect(deviceId: String) throws {
        guard let target = bulb(for: deviceId) else {
            throw BulbTransportError.deviceNotFound(deviceId)
        }
        let state = try target.state()
        let telemetry = try target.telemetry()
        activeDeviceId = deviceId
        onStateUpdate?(state)
        onTelemetryUpdate?(telemetry)
    }

    public func disconnect() async {
        activeDeviceId = nil
    }

    public func writeGattCommand(_ bytes: Data) async throws {
        guard let target = bulb() else {
            throw BulbTransportError.notConnected
        }
        try target.writeGatt(bytes)

        // Round-trip through real binary GATT state & telemetry payloads
        let stateBytes = try target.readStateGatt()
        let decodedState = try BulbCoreBridge.decodeState(stateBytes)
        let telBytes = try target.readTelemetryGatt()
        let decodedTel = try BulbCoreBridge.decodeTelemetry(telBytes)

        onStateUpdate?(decodedState)
        onTelemetryUpdate?(decodedTel)
        onDevicesChanged?(devices)
    }

    public func readState() async throws -> BulbState {
        guard let target = bulb() else {
            throw BulbTransportError.notConnected
        }
        let raw = try target.readStateGatt()
        return try BulbCoreBridge.decodeState(raw)
    }

    public func readTelemetry() async throws -> DeviceTelemetry {
        guard let target = bulb() else {
            throw BulbTransportError.notConnected
        }
        let raw = try target.readTelemetryGatt()
        return try BulbCoreBridge.decodeTelemetry(raw)
    }

    public func renderLiveFrame(state: BulbState, timeMs: UInt64) -> [Rgbw] {
        if let target = bulb() {
            return target.renderFrame(timeMs: timeMs)
        }
        return (try? BulbCoreBridge.renderFrame(state: state, timeMs: timeMs))
            ?? Array(repeating: .black, count: BulbHardware.ledCount)
    }

    public func execTextCommand(_ line: String, currentState: BulbState) async -> TextResult {
        guard let target = bulb() else {
            return TextResult(
                ok: false,
                message: "No virtual bulb active",
                gattHex: nil,
                state: currentState,
                telemetry: DeviceTelemetry(),
                frame: Array(repeating: .black, count: BulbHardware.ledCount)
            )
        }
        do {
            let res = try target.execTextCommand(line)
            onStateUpdate?(res.state)
            onTelemetryUpdate?(res.telemetry)
            onDevicesChanged?(devices)
            return res
        } catch {
            let st = (try? target.state()) ?? currentState
            let tel = (try? target.telemetry()) ?? DeviceTelemetry()
            return TextResult(
                ok: false,
                message: error.localizedDescription,
                gattHex: nil,
                state: st,
                telemetry: tel,
                frame: target.renderFrame(timeMs: 0)
            )
        }
    }
}

// MARK: - CoreBluetoothTransport (Real Apple CoreBluetooth BLE)

/// Real Apple `CoreBluetooth` transport scanning for `BulbCoreBridge.serviceUUID`,
/// discovering the 3 GATT characteristics, subscribing to State & Telemetry notifications,
/// syncing the device clock on connect, and writing Rust-encoded binary GATT packets.
@MainActor
public final class CoreBluetoothTransport: BulbTransport {
    public let kind: BulbDeviceKind = .ble

    private let serviceCBUUID = CBUUID(string: BulbCoreBridge.serviceUUID)
    private let commandCBUUID = CBUUID(string: BulbCoreBridge.commandUUID)
    private let stateCBUUID = CBUUID(string: BulbCoreBridge.stateUUID)
    private let diagnosticsCBUUID = CBUUID(string: BulbCoreBridge.diagnosticsUUID)
    private let telemetryCBUUID = CBUUID(string: BulbCoreBridge.telemetryUUID)

    /// Tests put a fake bulb here. It must be set before scanning.
    var makeCentral: (any BluetoothCentralDelegate) -> any BluetoothCentral = SystemBluetoothCentral.init
    /// Bounded wait for discovery and initial snapshots, or a recovery read.
    var initialReadTimeout: Duration = .seconds(5)
    var commandTimeout: Duration = .seconds(5)
    var now: () -> ContinuousClock.Instant = { .now }
    private var lastActivity = ContinuousClock.now
    private var central: (any BluetoothCentral)?
    private var peripheralsById: [String: any BluetoothPeripheral] = [:]
    private var rssiById: [String: Int] = [:]
    /// The bulb that the user chose, from asking iOS to connect to it until letting go of it.
    private var peripheral: (any BluetoothPeripheral)?
    /// Bulbs that the app let go of, until iOS reports that the connection is over.
    private var hangingUp: Set<UUID> = []

    static let updateUUID = CBUUID(string: "c1050006-b01b-4c48-9a54-786d61730001")
    private var updateChar: CBCharacteristic?
    private var updateID: String?
    private var updateReservationToken: UInt64 = 0
    private var updateRequestGeneration: UInt64 = 0
    var onReviewDisconnect: (() -> Void)?

    var supportsFirmwareUpdate: Bool {
        isConnected && updateChar != nil
    }

    // With response can permit long writes. Also cap packets at a single ATT payload.
    private func packetLimit(_ peripheral: any BluetoothPeripheral) -> Int {
        min(peripheral.maximumWriteValueLength(for: .withResponse),
            peripheral.maximumWriteValueLength(for: .withoutResponse))
    }

    private var pendingUpdate: (token: UInt64, writing: Bool, answer: CheckedContinuation<Data, Error>)?

    func reserveUpdate(_ id: String) throws -> Int {
        try reserveUpdateSession(id).limit
    }

    func reserveUpdateSession(_ id: String) throws -> (limit: Int, token: UInt64) {
        guard updateID == nil, activeDeviceId == id, isConnected, let peripheral else {
            throw BulbTransportError.notConnected
        }
        guard updateChar != nil else { throw BulbTransportError.characteristicMissing("Update") }
        guard writes.isEmpty, !hasPendingWrites, !recoveringTelemetry else {
            throw FirmwareFailure("Wait for bulb controls to finish syncing and try again.")
        }
        stopScanning()
        updateID = id
        updateReservationToken &+= 1
        return (packetLimit(peripheral), updateReservationToken)
    }

    func releaseUpdate(token: UInt64, keepControls: Bool = false) {
        guard updateReservationToken == token else { return }
        releaseUpdate(keepControls: keepControls)
    }

    func releaseUpdate(keepControls: Bool = false) {
        guard updateID != nil else { return }
        onReviewDisconnect = nil
        if !keepControls || pendingUpdate != nil || !isConnected { disconnect() }
        updateID = nil
    }

    @discardableResult
    func reconnectUpdate(until deadline: ContinuousClock.Instant? = nil) async throws -> Int {
        guard let updateID else { throw CancellationError() }
        try await openConnection(deviceId: updateID, until: deadline)
        guard let peripheral, updateChar != nil, self.updateID == activeDeviceId,
              connectionPhase == .ready, peripheral.state == .connected else {
            throw BulbTransportError.notConnected
        }
        return packetLimit(peripheral)
    }

    func updateRequest(_ bytes: Data?, until deadline: ContinuousClock.Instant? = nil) async throws -> Data {
        guard let peripheral, let updateChar, updateID == activeDeviceId,
              updateID != nil, pendingUpdate == nil,
              connectionPhase == .ready, peripheral.state == .connected else {
            throw BulbTransportError.notConnected
        }
        if let bytes, bytes.count > packetLimit(peripheral) {
            throw FirmwareFailure("Bluetooth packet size too small.")
        }
        try Task.checkCancellation()
        updateRequestGeneration &+= 1
        let token = updateRequestGeneration

        let timeoutTask: Task<Void, Never>?
        if let deadline {
            timeoutTask = Task { @MainActor [weak self] in
                do {
                    try await Task.sleep(until: deadline, clock: .continuous)
                } catch {
                    return
                }
                guard !Task.isCancelled, let self, self.pendingUpdate?.token == token else { return }
                self.hangUp(BluetoothOperationTimedOut())
                self.showDisconnected()
            }
        } else {
            timeoutTask = nil
        }
        defer { timeoutTask?.cancel() }

        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { answer in
                if Task.isCancelled {
                    answer.resume(throwing: CancellationError())
                    return
                }
                pendingUpdate = (token, bytes != nil, answer)
                if let bytes {
                    peripheral.writeValue(bytes, for: updateChar, type: .withResponse)
                } else {
                    peripheral.readValue(for: updateChar)
                }
            }
        } onCancel: {
            Task { @MainActor [weak self] in
                guard let self, self.pendingUpdate?.token == token else { return }
                self.disconnect()
            }
        }
    }

    private enum ConnectionPhase {
        case idle
        case connecting
        case discoveringServices
        case discoveringCharacteristics
        case settingUp
        case ready
    }

    private var connectionPhase: ConnectionPhase = .idle
    var waitingForPeripheral: Bool { connectionPhase == .connecting }
    var onLinkEstablished: (() -> Void)?

    private var sentClockSync = false
    private var lampService: CBService?
    var onServicesInvalidated: (() -> Void)?
    var onServicesRestored: ((String) -> Void)?
    private var commandChar: CBCharacteristic?
    private var stateChar: CBCharacteristic?
    private var diagnosticsChar: CBCharacteristic?
    var onDiagnostics: ((BulbDiagnostics?) -> Void)?
    private var telemetryChar: CBCharacteristic?

    private var wantScanWhenPoweredOn = false
    private var connectContinuation: CheckedContinuation<Void, Error>?
    private var connectGeneration: UInt64 = 0
    private var initialReadGeneration: UInt64 = 0
    private var initialReadTask: Task<Void, Never>?

    private struct Write {
        let bytes: Data
        let tag: UInt64?
        let isUserWrite: Bool
        var expectsState: Bool
        /// Whoever waits for this one in particular. Otherwise `onWriteFailed` hears of a failure.
        var answer: CheckedContinuation<Void, Error>?

        var opcode: UInt8? { bytes.dropFirst().first }
    }

    /// Commands that the bulb hasn't answered, oldest first. iOS has the first one.
    private var writes: [Write] = []
    private var commandTask: Task<Void, Never>?
    /// Whether one was lost, so that the app has to read the bulb's state after the last one.
    private var readAgain = false
    /// Whether a state-changing write was acknowledged and its post-write state notification has
    /// not yet arrived.
    private var awaitingPostWriteState = false
    private var recoveryTimeouts: [CBUUID: Task<Void, Never>] = [:]
    private var clippedDuringRecovery: Set<CBUUID> = []
    private var recoveringState: Bool { recoveryTimeouts[stateCBUUID] != nil }
    private var recoveringTelemetry: Bool { recoveryTimeouts[telemetryCBUUID] != nil }
    private var recoveryRetriesRemaining = 0

    /// What the sliders send: SetBrightness, SetSolidColor, SetBuiltinPattern, SetCustomPattern,
    /// SetSleepConfig and SetPowerLimit. Each one replaces the last. The web app has the same list.
    private static let sliderOpcodes: Set<UInt8> = [0x02, 0x03, 0x04, 0x05, 0x06, 0x0E]

    private var latestState = BulbState()
    private var latestTelemetry = DeviceTelemetry()
    private var subscribedState = false
    private var subscribedTelemetry = false
    private var hasReceivedState = false
    private var hasReceivedTelemetry = false

    private var isSetupComplete: Bool {
        commandChar != nil
            && subscribedState
            && subscribedTelemetry
            && hasReceivedState
            && hasReceivedTelemetry
    }

    public var activeDeviceId: String? { peripheral?.identifier.uuidString }
    public private(set) var status: BulbConnectionStatus = .disconnected
    public var isConnected: Bool {
        peripheral?.state == .connected && isSetupComplete
    }
    public var hasPendingWrites: Bool {
        writes.contains(where: \.isUserWrite) || readAgain || recoveringState || awaitingPostWriteState
    }

    public var onStatusChanged: ((BulbConnectionStatus) -> Void)?
    public var onDevicesChanged: (([BulbDeviceDescriptor]) -> Void)?
    public var onStateUpdate: ((BulbState) -> Void)?
    public var onTelemetryUpdate: ((DeviceTelemetry) -> Void)?
    /// A command failed. A timeout ends the session because delivery is uncertain.
    public var onWriteFailed: ((Error) -> Void)?
    var onWriteDropped: ((UInt64) -> Void)?
    var onWriteSucceeded: ((UInt64?) -> Void)?
    var onWriteRejected: ((UInt64?, Error, Bool) -> Void)?

    public init() {}

    public var discoveredDevices: [BulbDeviceDescriptor] {
        peripheralsById.values
            .map { p in
                let id = p.identifier.uuidString
                return BulbDeviceDescriptor(
                    id: id,
                    name: p.name ?? "Christmas Bulb",
                    kind: .ble,
                    rssi: rssiById[id]
                )
            }
            .sorted { ($0.rssi ?? -999) > ($1.rssi ?? -999) }
    }

    private func ensureCentral() -> any BluetoothCentral {
        if let central { return central }
        let central = makeCentral(self)
        self.central = central
        return central
    }

    /// Begin scanning for nearby Christmas Bulbs advertising `BulbCoreBridge.serviceUUID`.
    public func startScanning() {
        let central = ensureCentral()
        switch central.state {
        case .poweredOn:
            wantScanWhenPoweredOn = false
            updateStatus(.scanning)
            central.scanForPeripherals(
                withServices: [serviceCBUUID],
                options: [CBCentralManagerScanOptionAllowDuplicatesKey: false]
            )
        case .unknown, .resetting:
            wantScanWhenPoweredOn = true
            updateStatus(.scanning)
        case .poweredOff:
            wantScanWhenPoweredOn = false
            updateStatus(.unavailable("Bluetooth is powered off"))
        case .unauthorized:
            wantScanWhenPoweredOn = false
            updateStatus(.unavailable("Bluetooth permission denied"))
        case .unsupported:
            wantScanWhenPoweredOn = false
            updateStatus(.unavailable("Bluetooth LE unsupported on this device"))
        @unknown default:
            wantScanWhenPoweredOn = false
            updateStatus(.unavailable("Bluetooth unavailable"))
        }
    }

    public func stopScanning() {
        wantScanWhenPoweredOn = false
        if let central, central.state == .poweredOn {
            central.stopScan()
        }
        if status == .scanning {
            updateStatus(isConnected ? .connected : .disconnected)
        }
    }

    public func connect(deviceId: String) async throws {
        guard updateID == nil else { throw FirmwareFailure("Update in progress") }
        try await openConnection(deviceId: deviceId)
    }

    private func openConnection(deviceId: String, until deadline: ContinuousClock.Instant? = nil) async throws {
        let central = ensureCentral()
        guard central.state == .poweredOn else {
            let reason = describeCentralState(central.state)
            updateStatus(.unavailable(reason))
            throw BulbTransportError.bluetoothUnavailable(reason)
        }
        let peripheral: any BluetoothPeripheral
        if let cached = peripheralsById[deviceId] {
            peripheral = cached
        } else if let uuid = UUID(uuidString: deviceId),
                  let retrieved = central.retrievePeripherals(withIdentifiers: [uuid])
                      .first(where: { $0.identifier == uuid }) {
            peripheralsById[deviceId] = retrieved
            onDevicesChanged?(discoveredDevices)
            peripheral = retrieved
        } else {
            throw BulbTransportError.deviceNotFound(deviceId)
        }

        if isConnected, activeDeviceId == deviceId {
            // Another bulb was on screen. Setting this one up again would drop its waiting commands.
            stopScanning()
            return
        }
        hangUp(CancellationError())
        connectGeneration &+= 1
        let generation = connectGeneration
        stopScanning()
        self.peripheral = peripheral
        connectionPhase = .connecting
        updateStatus(.connecting)

        let timeoutTask: Task<Void, Never>?
        if let deadline {
            timeoutTask = Task { @MainActor [weak self] in
                do {
                    try await Task.sleep(until: deadline, clock: .continuous)
                } catch {
                    return
                }
                guard !Task.isCancelled, let self,
                      self.connectGeneration == generation,
                      self.connectContinuation != nil else { return }
                self.hangUp(BluetoothOperationTimedOut())
                self.showDisconnected()
            }
        } else {
            timeoutTask = nil
        }
        defer { timeoutTask?.cancel() }

        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { (cont: CheckedContinuation<Void, Error>) in
                if Task.isCancelled {
                    if self.connectGeneration == generation {
                        self.hangUp(CancellationError())
                        self.showDisconnected()
                    }
                    cont.resume(throwing: CancellationError())
                    return
                }
                self.connectContinuation = cont
                central.connect(peripheral)
            }
        } onCancel: {
            Task { @MainActor [weak self] in
                guard let self,
                      self.connectGeneration == generation,
                      self.connectContinuation != nil else { return }
                self.disconnect()
            }
        }
        if Task.isCancelled, connectGeneration == generation {
            // The user moved on just as the bulb connected.
            disconnect()
            throw CancellationError()
        }
    }

    public func disconnect() {
        hangUp(CancellationError())
        showDisconnected()
    }

    /// Queues the command and returns. If this waited for the bulb, a later tap could get between two
    /// commands that belong together. `onWriteFailed` tells of one that is lost.
    public func writeGattCommand(_ bytes: Data) async throws {
        try enqueueCommand(bytes, tag: nil, expectsState: true)
    }

    func enqueueCommand(_ bytes: Data, tag: UInt64?, expectsState: Bool) throws {
        try validateCommand(bytes)
        send(Write(bytes: bytes, tag: tag, isUserWrite: true, expectsState: expectsState))
    }

    private func validateCommand(_ bytes: Data) throws {
        guard updateID == nil, isConnected, let peripheral else { throw BulbTransportError.notConnected }
        let limit = packetLimit(peripheral)
        guard bytes.count <= limit else {
            throw BulbTransportError.commandTooLarge(size: bytes.count, limit: limit)
        }
    }

    private func send(_ write: Write) {
        if write.isUserWrite { lastActivity = now() }
        if !recoveryTimeouts.isEmpty {
            // The queued write supersedes any outstanding read. Refresh once the queue drains.
            cancelRecovery()
            readAgain = true
        }
        var write = write
        // A drag can be faster than the bulb. Skip steps that are still waiting, but only next to
        // each other, so that no command overtakes another. Brightness zero can't stand in for the
        // step before it, because it doesn't wake a sleeping bulb.
        if writes.count > 1, let last = writes.last, last.answer == nil,
           let opcode = write.opcode, opcode == last.opcode, Self.sliderOpcodes.contains(opcode),
           write.bytes != Data([0x01, 0x02, 0]) {
            let dropped = writes.removeLast()
            write.expectsState = write.expectsState || dropped.expectsState
            if let tag = dropped.tag { onWriteDropped?(tag) }
        }
        writes.append(write)
        if writes.count == 1 { sendNext() }
    }

    /// Asks for a response. Without one, iOS can drop commands that it has no room for, and nobody
    /// learns of any that the bulb didn't get.
    private func sendNext() {
        guard let peripheral, let commandChar else { return }
        commandTask?.cancel()
        commandTask = nil
        if let next = writes.first {
            // Only the queue head is on the wire. A missing acknowledgement (even for
            // clock sync) blocks every later control. Never advance or retry on timeout.
            commandTask = Task { [weak self, commandTimeout] in
                do { try await Task.sleep(for: commandTimeout) } catch { return }
                guard !Task.isCancelled, let self else { return }
                let error = BulbTransportError.commandTimedOut
                if self.connectContinuation == nil { self.onWriteFailed?(error) }
                self.failConnecting(error)
            }
            peripheral.writeValue(next.bytes, for: commandChar, type: .withResponse)
        } else if readAgain {
            readAgain = false
            if let stateChar { recover(peripheral, stateChar) }
            if let telemetryChar { recover(peripheral, telemetryChar) }
        } else if awaitingPostWriteState {
            // The report may have arrived before the acknowledgement or gone missing.
            // Give notifications time to arrive, then use the bounded read path.
            commandTask = Task { [weak self, commandTimeout] in
                do { try await Task.sleep(for: commandTimeout) } catch { return }
                guard !Task.isCancelled, let self, self.awaitingPostWriteState,
                      let peripheral = self.peripheral, let state = self.stateChar else { return }
                self.recover(peripheral, state)
            }
        }
    }

    private func cancelRecovery() {
        for timeout in recoveryTimeouts.values { timeout.cancel() }
        recoveryTimeouts.removeAll()
        clippedDuringRecovery.removeAll()
    }

    /// A long read captures the value at offset zero. A later notification can arrive before
    /// the rest of that value. Coalesce those clips, keeping the same deadline until caught up.
    private func snapshotIsCurrent(_ peripheral: any BluetoothPeripheral, _ characteristic: CBCharacteristic) -> Bool {
        if clippedDuringRecovery.remove(characteristic.uuid) != nil {
            peripheral.readValue(for: characteristic)
            return false
        }
        recoveryTimeouts.removeValue(forKey: characteristic.uuid)?.cancel()
        return true
    }

    private func recover(_ peripheral: any BluetoothPeripheral, _ characteristic: CBCharacteristic) {
        // Notifications and reads share a callback. Coalesce clipped values until a complete
        // snapshot arrives, even if the read itself was clipped. Never recursively read.
        guard recoveryTimeouts[characteristic.uuid] == nil else { return }
        if recoveryTimeouts.isEmpty { recoveryRetriesRemaining = 1 }
        recoveryTimeouts[characteristic.uuid] = Task { [weak self, initialReadTimeout] in
            do { try await Task.sleep(for: initialReadTimeout) } catch { return }
            guard !Task.isCancelled else { return }
            self?.failConnecting(BluetoothOperationTimedOut())
        }
        peripheral.readValue(for: characteristic)
    }

    public func cachedState() -> BulbState? {
        hasReceivedState ? latestState : nil
    }

    public func cachedTelemetry() -> DeviceTelemetry? {
        hasReceivedTelemetry ? latestTelemetry : nil
    }

    public func readState() async throws -> BulbState {
        if updateID == nil, let peripheral, let stateChar {
            lastActivity = now()
            peripheral.readValue(for: stateChar)
            if let diagnosticsChar { peripheral.readValue(for: diagnosticsChar) }
        }
        return latestState
    }

    public func readTelemetry() async throws -> DeviceTelemetry {
        if updateID == nil, let peripheral, let telemetryChar {
            lastActivity = now()
            peripheral.readValue(for: telemetryChar)
        }
        return latestTelemetry
    }

    public func renderLiveFrame(state: BulbState, timeMs: UInt64) -> [Rgbw] {
        (try? BulbCoreBridge.renderFrame(state: state, timeMs: timeMs))
            ?? Array(repeating: .black, count: BulbHardware.ledCount)
    }

    public func execTextCommand(_ line: String, currentState: BulbState) async -> TextResult {
        guard let gattBytes = BulbCoreBridge.parseTextCommandToGatt(line, state: currentState) else {
            return TextResult(
                ok: false,
                message: line.lowercased().hasPrefix("sleep")
                    ? "Check the sleep command. Try 'sleep fade 45s' (0–600), 'sleep button on' or 'sleep blewake 30s' (0–65535 or off)."
                    : "Bluetooth accepts control commands such as 'pattern fire', 'color warm' or 'sleep timer 30m'.",
                gattHex: nil,
                state: latestState,
                telemetry: latestTelemetry,
                frame: renderLiveFrame(state: latestState, timeMs: 0)
            )
        }
        return await sendConsolePacket(gattBytes)
    }

    func sendConsolePacket(_ gattBytes: Data, tag: UInt64? = nil, expectsState: Bool = true) async -> TextResult {
        let hex = BulbCoreBridge.dataToHex(gattBytes)
        do {
            do {
                try validateCommand(gattBytes)
            } catch {
                // An edit that never entered the queue cannot get a peripheral callback.
                if let tag { onWriteRejected?(tag, error, false) }
                throw error
            }
            try await withCheckedThrowingContinuation {
                send(Write(bytes: gattBytes, tag: tag, isUserWrite: true, expectsState: expectsState, answer: $0))
            }
            return TextResult(
                ok: true,
                message: "Sent BLE GATT (\(gattBytes.count) bytes): \(hex)",
                gattHex: hex,
                state: latestState,
                telemetry: latestTelemetry,
                frame: renderLiveFrame(state: latestState, timeMs: 0)
            )
        } catch {
            return TextResult(
                ok: false,
                message: error.localizedDescription,
                gattHex: hex,
                state: latestState,
                telemetry: latestTelemetry,
                frame: renderLiveFrame(state: latestState, timeMs: 0)
            )
        }
    }

    private func updateStatus(_ next: BulbConnectionStatus) {
        status = next
        onStatusChanged?(next)
    }

    private func describeCentralState(_ state: CBManagerState) -> String {
        switch state {
        case .poweredOff: return "Bluetooth is powered off"
        case .unauthorized: return "Bluetooth permission denied"
        case .unsupported: return "Bluetooth LE unsupported on this device"
        case .resetting: return "Bluetooth is resetting"
        case .unknown: return "Bluetooth state unknown"
        case .poweredOn: return "Ready"
        @unknown default: return "Bluetooth unavailable"
        }
    }

    /// Lets go of the bulb. It accepts one connection at a time, so one left open would keep every
    /// other app out.
    private func hangUp(_ error: Error) {
        guard let peripheral else { return }
        if central?.state == .poweredOn {
            if peripheral.state == .connecting || peripheral.state == .connected || peripheral.state == .disconnecting {
                hangingUp.insert(peripheral.identifier)
            }
            central?.cancelPeripheralConnection(peripheral)
        }
        connectionEnded(error)
    }

    /// The disconnect is on the screen, so lost commands aren't reported one by one.
    private func connectionEnded(_ error: Error) {
        connectGeneration &+= 1
        initialReadGeneration &+= 1
        initialReadTask?.cancel()
        initialReadTask = nil
        connectionPhase = .idle
        sentClockSync = false
        peripheral = nil
        let reviewDisconnect = onReviewDisconnect
        onReviewDisconnect = nil
        reviewDisconnect?()
        let pending = pendingUpdate
        pendingUpdate = nil
        pending?.answer.resume(throwing: error)
        clearCharacteristics(error)
        if let cont = connectContinuation {
            connectContinuation = nil
            cont.resume(throwing: error)
        }
    }

    private func clearCharacteristics(_ error: Error) {
        lampService = nil
        updateChar = nil
        commandChar = nil
        stateChar = nil
        telemetryChar = nil
        diagnosticsChar = nil
        onDiagnostics?(nil)
        subscribedState = false
        subscribedTelemetry = false
        hasReceivedState = false
        hasReceivedTelemetry = false
        commandTask?.cancel()
        commandTask = nil
        let unanswered = writes
        writes = []
        readAgain = false
        awaitingPostWriteState = false
        cancelRecovery()
        recoveryRetriesRemaining = 0
        for (index, write) in unanswered.enumerated() {
            if index > 0, error as? BulbTransportError == .commandTimedOut {
                write.answer?.resume(throwing: BulbTransportError.commandDiscarded)
            } else {
                write.answer?.resume(throwing: error)
            }
        }
    }

    private func failConnecting(_ error: Error) {
        hangUp(error)
        showDisconnected()
    }

    /// A search for other bulbs goes on, and the user can still stop it.
    private func showDisconnected() {
        if case .unavailable = status {
            return
        }
        updateStatus(status == .scanning ? .scanning : .disconnected)
    }

    /// Whether an answer is about this connection. One to an earlier request can still arrive after
    /// the user chose the same bulb again.
    private func isCurrent(_ peripheral: any BluetoothPeripheral) -> Bool {
        peripheral.identifier == self.peripheral?.identifier
            && connectionPhase != .idle
            && connectionPhase != .connecting
            && peripheral.state == .connected
    }

    private func isCancelledConnectError(_ error: Error?) -> Bool {
        guard let error else { return true }
        let nsError = error as NSError
        if nsError.domain == CBErrorDomain {
            return nsError.code == CBError.operationCancelled.rawValue
        }
        return false
    }

    private func syncLocalClockOnConnect() {
        let now = Date()
        let comps = Calendar.current.dateComponents([.hour, .minute], from: now)
        let localMinute = UInt16((comps.hour ?? 0) * 60 + (comps.minute ?? 0))
        let unixSecs = UInt64(max(0, now.timeIntervalSince1970))
        if let bytes = try? BulbCoreBridge.encodeCommand(
            .syncClock(localMinuteOfDay: localMinute, unixSecs: unixSecs)
        ), let peripheral, bytes.count <= packetLimit(peripheral) {
            send(Write(bytes: bytes, tag: nil, isUserWrite: false, expectsState: false))
        }
    }

    private func completeSetupIfReady() {
        guard connectionPhase == .settingUp, isSetupComplete else { return }
        let cont = connectContinuation
        connectContinuation = nil
        initialReadTask?.cancel()
        initialReadTask = nil
        lastActivity = now()
        connectionPhase = .ready
        if status == .connecting {
            updateStatus(.connected)
        }
        if let cont {
            cont.resume()
        } else if let activeDeviceId {
            onServicesRestored?(activeDeviceId)
        }
    }
}

extension CoreBluetoothTransport: BluetoothCentralDelegate {
    func centralDidUpdateState() {
        guard let state = central?.state else { return }
        switch state {
        case .poweredOn:
            if wantScanWhenPoweredOn {
                startScanning()
            } else if !isConnected {
                updateStatus(.disconnected)
            }
        default:
            let reason = describeCentralState(state)
            // iOS restarts Bluetooth by itself, and the search can go on after that.
            let restarting = state == .resetting || state == .unknown
            wantScanWhenPoweredOn = restarting && status == .scanning
            if state != .poweredOff {
                // It also forgets the bulbs that it found.
                peripheralsById.removeAll()
                rssiById.removeAll()
                onDevicesChanged?([])
            }
            hangingUp.removeAll()
            connectionEnded(BulbTransportError.bluetoothUnavailable(reason))
            updateStatus(wantScanWhenPoweredOn ? .scanning : .unavailable(reason))
        }
    }

    func didDiscover(_ peripheral: any BluetoothPeripheral, rssi: Int) {
        let id = peripheral.identifier.uuidString
        peripheralsById[id] = peripheral
        rssiById[id] = rssi
        onDevicesChanged?(discoveredDevices)
    }

    func didConnect(_ peripheral: any BluetoothPeripheral) {
        guard peripheral.state == .connected else { return }
        guard peripheral.identifier == self.peripheral?.identifier else {
            if central?.state == .poweredOn {
                central?.cancelPeripheralConnection(peripheral)
            }
            return
        }
        guard connectionPhase == .connecting else { return }
        hangingUp.remove(peripheral.identifier)
        connectionPhase = .discoveringServices
        // Waiting for a sleeping bulb is user-cancelable. Firmware owns its own deadline.
        if updateID == nil { startSetupTimeout() }
        onLinkEstablished?()
        peripheral.discoverServices([serviceCBUUID])
    }

    // The radio can already be disconnected when we cancel, so hangUp has nothing to
    // cancel. Its queued failure or disconnect can arrive after we start another attempt.
    private var retryInProgress: Bool {
        connectionPhase == .connecting && (peripheral?.state == .connecting || peripheral?.state == .connected)
    }

    func didFailToConnect(_ peripheral: any BluetoothPeripheral, error: Error?) {
        let wasHangingUp = hangingUp.remove(peripheral.identifier) != nil
        guard peripheral.identifier == self.peripheral?.identifier else { return }
        guard connectionPhase == .connecting else { return }
        if wasHangingUp, isCancelledConnectError(error) {
            // A prior canceled connecting attempt reported late after a new attempt for the same
            // bulb already started; keep the new attempt alive instead of tearing it down.
            if central?.state == .poweredOn {
                central?.connect(peripheral)
            }
            return
        }
        guard !retryInProgress else { return }
        connectionEnded(error ?? BulbTransportError.notConnected)
        showDisconnected()
    }

    func didDisconnect(_ peripheral: any BluetoothPeripheral, error: Error?) {
        let wasHangingUp = hangingUp.remove(peripheral.identifier) != nil
        guard peripheral.identifier == self.peripheral?.identifier else { return }
        if wasHangingUp, connectionPhase == .connecting {
            // The previous connection finished tearing down after a new attempt for the same bulb
            // already started. iOS may have dropped the new request along with it, and asking twice
            // does no harm.
            if central?.state == .poweredOn {
                central?.connect(peripheral)
            }
            return
        }
        guard !retryInProgress else { return }
        connectionEnded(error ?? BulbTransportError.notConnected)
        showDisconnected()
    }

    func didModifyServices(_ peripheral: any BluetoothPeripheral, invalidatedServices: [CBService]) {
        guard isCurrent(peripheral), let lampService,
              invalidatedServices.contains(where: { $0 === lampService }) else { return }
        // Only the updater can decide whether a lost reply permits another attempt.
        if updateID != nil {
            failConnecting(BulbTransportError.notConnected)
            return
        }

        // Keep the original connect continuation and deadline if setup was interrupted.
        connectionPhase = .discoveringServices
        clearCharacteristics(BulbTransportError.notConnected)
        onServicesInvalidated?()
        if status == .connected { updateStatus(.connecting) }
        startSetupTimeout()
        peripheral.discoverServices([serviceCBUUID])
    }

    func didDiscoverServices(_ peripheral: any BluetoothPeripheral, error: Error?) {
        guard isCurrent(peripheral), connectionPhase == .discoveringServices else { return }
        if let error {
            failConnecting(error)
            return
        }
        guard let service = peripheral.services?.first(where: { $0.uuid == serviceCBUUID }) else {
            failConnecting(BulbTransportError.characteristicMissing("Primary Service"))
            return
        }
        lampService = service
        connectionPhase = .discoveringCharacteristics
        peripheral.discoverCharacteristics(
            updateID == nil ? [commandCBUUID, stateCBUUID, telemetryCBUUID, diagnosticsCBUUID, Self.updateUUID] : [Self.updateUUID],
            for: service
        )
    }

    func didDiscoverCharacteristics(_ peripheral: any BluetoothPeripheral, for service: CBService, error: Error?) {
        guard isCurrent(peripheral), connectionPhase == .discoveringCharacteristics,
              service === lampService else { return }
        if let error {
            failConnecting(error)
            return
        }
        func find(_ uuid: CBUUID) -> CBCharacteristic? {
            service.characteristics?.first { $0.uuid == uuid }
        }
        updateChar = find(Self.updateUUID)
        if updateID != nil {
            // The trial only needs Update. No clock writes, subscriptions or recovery reads.
            guard updateChar != nil else { return failConnecting(BulbTransportError.characteristicMissing("Update")) }
            hangingUp.remove(peripheral.identifier)
            connectionPhase = .ready
            if let cont = connectContinuation {
                connectContinuation = nil
                cont.resume()
            }
            return
        }
        guard let command = find(commandCBUUID) else {
            return failConnecting(BulbTransportError.characteristicMissing("Command"))
        }
        guard let state = find(stateCBUUID) else {
            return failConnecting(BulbTransportError.characteristicMissing("State"))
        }
        guard let telemetry = find(telemetryCBUUID) else {
            return failConnecting(BulbTransportError.characteristicMissing("Telemetry"))
        }
        commandChar = command
        stateChar = state
        telemetryChar = telemetry
        subscribedState = false
        subscribedTelemetry = false
        hasReceivedState = false
        hasReceivedTelemetry = false
        connectionPhase = .settingUp
        for characteristic in [state, telemetry] {
            peripheral.setNotifyValue(true, for: characteristic)
            peripheral.readValue(for: characteristic)
        }

        // iOS has nothing left to report about an earlier connection.
        hangingUp.remove(peripheral.identifier)
        if !sentClockSync {
            sentClockSync = true
            syncLocalClockOnConnect()
        }
        diagnosticsChar = find(diagnosticsCBUUID)
        if let diagnosticsChar { peripheral.readValue(for: diagnosticsChar) }
    }

    private func startSetupTimeout() {
        guard initialReadTask == nil else { return }
        initialReadGeneration &+= 1
        let generation = initialReadGeneration
        initialReadTask = Task { @MainActor [weak self] in
            try? await Task.sleep(for: self?.initialReadTimeout ?? .seconds(5))
            guard !Task.isCancelled, let self, self.initialReadGeneration == generation,
                  self.connectionPhase != .ready,
                  !self.isSetupComplete
            else { return }
            self.failConnecting(BulbTransportError.setupTimedOut)
        }
    }

    func didUpdateNotificationState(_ peripheral: any BluetoothPeripheral, for characteristic: CBCharacteristic, error: Error?) {
        guard isCurrent(peripheral),
              connectionPhase == .settingUp || connectionPhase == .ready,
              characteristic === stateChar || characteristic === telemetryChar else { return }
        if let error {
            failConnecting(error)
            return
        }
        switch characteristic.uuid {
        case stateCBUUID: subscribedState = true
        case telemetryCBUUID: subscribedTelemetry = true
        default: break
        }
        completeSetupIfReady()
    }

    private func handleRecoveryFailure(_ peripheral: any BluetoothPeripheral, characteristic: CBCharacteristic, error: Error) {
        if recoveryRetriesRemaining > 0 {
            recoveryRetriesRemaining -= 1
            peripheral.readValue(for: characteristic)
        } else {
            failConnecting(error)
        }
    }

    func didUpdateValue(_ peripheral: any BluetoothPeripheral, for characteristic: CBCharacteristic, error: Error?) {
        guard isCurrent(peripheral) else { return }
        if characteristic === updateChar, connectionPhase == .ready,
           let pending = pendingUpdate, !pending.writing {
            pendingUpdate = nil
            if let value = characteristic.value, error == nil {
                pending.answer.resume(returning: value)
            } else {
                pending.answer.resume(throwing: error ?? BulbTransportError.notConnected)
            }
            return
        }
        // Optional reads are independent of setup and command acknowledgements.
        if characteristic.uuid == diagnosticsCBUUID {
            guard characteristic === diagnosticsChar else { return }
            onDiagnostics?(error == nil ? characteristic.value.flatMap(BulbCoreBridge.decodeDiagnostics) : nil)
            return
        }
        guard connectionPhase == .settingUp || connectionPhase == .ready,
              characteristic === stateChar || characteristic === telemetryChar else { return }
        let isRecovering = recoveryTimeouts[characteristic.uuid] != nil
        let received = characteristic === stateChar ? hasReceivedState : hasReceivedTelemetry
        guard error == nil, let data = characteristic.value else {
            if isRecovering {
                handleRecoveryFailure(peripheral, characteristic: characteristic, error: error ?? BulbTransportError.notConnected)
            } else if connectionPhase == .settingUp, !received {
                // Retry only the initial read that actually failed. The other may still be pending.
                recover(peripheral, characteristic)
            }
            return
        }
        if !writes.isEmpty, received {
            // During clock sync the initial reads and their deadline still own setup.
            if connectionPhase == .ready, data.count == peripheral.maximumWriteValueLength(for: .withoutResponse) {
                readAgain = true
            }
            // This can be from before those commands, and would undo them on the screen. The bulb
            // reports again after each one.
            return
        }
        let wasSetupComplete = isSetupComplete
        switch characteristic.uuid {
        case stateCBUUID:
            if let state = try? BulbCoreBridge.decodeState(data) {
                guard snapshotIsCurrent(peripheral, characteristic) else { return }
                latestState = state
                hasReceivedState = true
                if writes.isEmpty && !readAgain {
                    commandTask?.cancel()
                    commandTask = nil
                    awaitingPostWriteState = false
                }
                if wasSetupComplete {
                    onStateUpdate?(state)
                }
                completeSetupIfReady()
                return
            }
        case telemetryCBUUID:
            if let telemetry = try? BulbCoreBridge.decodeTelemetry(data) {
                guard snapshotIsCurrent(peripheral, characteristic) else { return }
                latestTelemetry = telemetry
                hasReceivedTelemetry = true
                if wasSetupComplete {
                    onTelemetryUpdate?(telemetry)
                }
                completeSetupIfReady()
                return
            }
        default:
            break
        }
        if data.count == peripheral.maximumWriteValueLength(for: .withoutResponse) {
            // A clipped notification can overtake a setup retry. Leave its deadline intact.
            guard updateID == nil, connectionPhase == .ready else { return }
            // The firmware counts reads as activity. On small MTUs, recovering every periodic
            // report would otherwise keep its only connection alive past the ten-minute limit.
            if !isRecovering, now() - lastActivity >= .seconds(600) {
                disconnect()
                return
            }
            if isRecovering {
                // Even a read's own reply can be clipped. Wait for a full value or the deadline.
                clippedDuringRecovery.insert(characteristic.uuid)
            } else {
                recover(peripheral, characteristic)
            }
        } else if isRecovering {
            handleRecoveryFailure(peripheral, characteristic: characteristic, error: BulbTransportError.notConnected)
        }
    }

    func didWriteValue(_ peripheral: any BluetoothPeripheral, for characteristic: CBCharacteristic, error: Error?) {
        guard isCurrent(peripheral) else { return }
        if characteristic === updateChar, connectionPhase == .ready,
           let pending = pendingUpdate, pending.writing {
            pendingUpdate = nil
            if let error { pending.answer.resume(throwing: error) }
            else { pending.answer.resume(returning: Data()) }
            return
        }
        guard characteristic === commandChar, !writes.isEmpty else { return }
        commandTask?.cancel()
        commandTask = nil
        let write = writes.removeFirst()
        if let error {
            // Only refresh a live session. A failed setup clock sync has no predicted edit.
            if connectionPhase == .ready { readAgain = true }
            awaitingPostWriteState = false
            let reportError = write.answer == nil
            onWriteRejected?(write.tag, error, reportError)
            if let answer = write.answer {
                answer.resume(throwing: error)
            } else {
                onWriteFailed?(error)
            }
        } else {
            if write.expectsState {
                awaitingPostWriteState = true
            }
            onWriteSucceeded?(write.tag)
            write.answer?.resume()
        }
        sendNext()
    }
}

// MARK: - WsSimTransport (`ws://127.0.0.1:9753/ws` Live Hub Bridge)

struct WsDeviceSnapshotWire: Decodable {
    let id: String
    let name: String
    let state: BulbState
    let telemetry: DeviceTelemetry
    let stateHex: String?
    let telemetryHex: String?

    private enum CodingKeys: String, CodingKey {
        case id, name, state, telemetry
        case stateHex = "state_hex"
        case telemetryHex = "telemetry_hex"
    }
}

enum WsServerMessageWire: Decodable {
    case devices([WsDeviceSnapshotWire])
    case gattNotify(deviceId: String, charName: String, hex: String, reqId: UInt64?)
    case textResult(deviceId: String, result: TextResult)
    case pong
    case error(deviceId: String?, message: String, reqId: UInt64?)
    /// Sent by a hub newer than this app.
    case unknown

    private enum CodingKeys: String, CodingKey {
        case type
        case devices
        case deviceId = "device_id"
        case charName = "char"
        case hex
        case result
        case message
        case reqId = "req_id"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let type = try c.decode(String.self, forKey: .type)
        switch type {
        case "devices":
            self = .devices(try c.decode([WsDeviceSnapshotWire].self, forKey: .devices))
        case "gatt_notify":
            self = .gattNotify(
                deviceId: try c.decode(String.self, forKey: .deviceId),
                charName: try c.decode(String.self, forKey: .charName),
                hex: try c.decode(String.self, forKey: .hex),
                reqId: try c.decodeIfPresent(UInt64.self, forKey: .reqId)
            )
        case "text_result":
            self = .textResult(
                deviceId: try c.decode(String.self, forKey: .deviceId),
                result: try c.decode(TextResult.self, forKey: .result)
            )
        case "pong":
            self = .pong
        case "error":
            self = .error(
                deviceId: try c.decodeIfPresent(String.self, forKey: .deviceId),
                message: try c.decode(String.self, forKey: .message),
                reqId: try c.decodeIfPresent(UInt64.self, forKey: .reqId)
            )
        default:
            self = .unknown
        }
    }
}

/// Lightweight `URLSessionWebSocketTask` client talking to `bulb sim-server` (`ws://127.0.0.1:9753/ws`),
/// enabling live synchronization between iOS Simulator, CLI, and Web apps.
@MainActor
public final class WsSimTransport: BulbTransport {
    public let kind: BulbDeviceKind = .wsHub

    public nonisolated static let defaultURLString = "ws://127.0.0.1:9753/ws"

    private struct PendingTextRequest {
        let id: UUID
        let deviceId: String
        let continuation: CheckedContinuation<TextResult, Never>
        let timeoutTask: Task<Void, Never>
    }

    private let session: URLSession
    private var socketTask: URLSessionWebSocketTask?
    private var receiveTask: Task<Void, Never>?
    private var snapshotsById: [String: WsDeviceSnapshotWire] = [:]
    private var latestStates: [String: BulbState] = [:]
    private var latestTelemetry: [String: DeviceTelemetry] = [:]
    private var pendingTextRequest: PendingTextRequest?
    private var nextWriteReqId: UInt64 = 0
    private var pendingWriteReqIds: [String: UInt64] = [:]

    public private(set) var urlString: String
    public private(set) var activeDeviceId: String?
    public private(set) var status: BulbConnectionStatus = .disconnected
    public var isConnected: Bool { status == .connected && socketTask != nil }
    public var hasPendingWrite: Bool {
        activeDeviceId.flatMap { pendingWriteReqIds[$0] } != nil
    }

    public var onStatusChanged: ((BulbConnectionStatus) -> Void)?
    public var onDevicesChanged: (([BulbDeviceDescriptor]) -> Void)?
    public var onStateUpdate: ((BulbState) -> Void)?
    public var onTelemetryUpdate: ((DeviceTelemetry) -> Void)?

    public init(urlString: String = WsSimTransport.defaultURLString) {
        self.urlString = urlString
        let config = URLSessionConfiguration.default
        config.waitsForConnectivity = false
        self.session = URLSession(configuration: config)
    }

    deinit {
        receiveTask?.cancel()
        socketTask?.cancel(with: .goingAway, reason: nil)
    }

    public var devices: [BulbDeviceDescriptor] {
        snapshotsById.values
            .sorted { $0.id < $1.id }
            .map { BulbDeviceDescriptor(id: $0.id, name: latestStates[$0.id]?.name ?? $0.name, kind: .wsHub) }
    }

    /// Open WebSocket connection to `bulb sim-server` and subscribe to live device broadcasts.
    public func connectHub(urlString: String? = nil) async throws {
        if let urlString {
            self.urlString = urlString
        }
        guard let url = URL(string: self.urlString) else {
            throw BulbTransportError.invalidURL(self.urlString)
        }

        disconnect()
        updateStatus(.connecting)

        let task = session.webSocketTask(with: url)
        self.socketTask = task
        task.resume()

        // Verify connectivity with a Ping message
        do {
            try await sendJSON(["type": "ping"])
        } catch {
            task.cancel(with: .goingAway, reason: nil)
            if self.socketTask === task {
                self.socketTask = nil
                self.updateStatus(.disconnected)
            }
            throw error
        }
        guard self.socketTask === task else {
            task.cancel(with: .goingAway, reason: nil)
            throw BulbTransportError.notConnected
        }
        updateStatus(.connected)
        startReceiveLoop(task: task)
    }

    public func connect(deviceId: String) async throws {
        if !isConnected {
            try await connectHub()
        }
        activeDeviceId = deviceId
        try await sendJSON(["type": "select", "device_id": deviceId])
        if let st = latestStates[deviceId] {
            onStateUpdate?(st)
        }
        if let tel = latestTelemetry[deviceId] {
            onTelemetryUpdate?(tel)
        }
    }

    public func disconnect() {
        receiveTask?.cancel()
        receiveTask = nil
        socketTask?.cancel(with: .goingAway, reason: nil)
        socketTask = nil
        pendingWriteReqIds.removeAll()
        failPendingTextRequest(message: "WebSocket disconnected")
        // Device IDs are scoped to one server. A new hub may reuse the same IDs.
        activeDeviceId = nil
        snapshotsById.removeAll()
        latestStates.removeAll()
        latestTelemetry.removeAll()
        onDevicesChanged?([])
        updateStatus(.disconnected)
    }

    public func cachedState(for deviceId: String? = nil) -> BulbState? {
        let id = deviceId ?? activeDeviceId ?? devices.first?.id
        return id.flatMap { latestStates[$0] }
    }

    public func cachedTelemetry(for deviceId: String? = nil) -> DeviceTelemetry? {
        let id = deviceId ?? activeDeviceId ?? devices.first?.id
        return id.flatMap { latestTelemetry[$0] }
    }

    public func writeGattCommand(_ bytes: Data) async throws {
        guard isConnected, let socketTask else {
            throw BulbTransportError.notConnected
        }
        let deviceId = activeDeviceId ?? devices.first?.id ?? "sim-1"
        activeDeviceId = deviceId
        nextWriteReqId &+= 1
        let reqId = nextWriteReqId
        pendingWriteReqIds[deviceId] = reqId
        let message = try Self.message([
            "type": "gatt_write",
            "device_id": deviceId,
            "hex": BulbCoreBridge.dataToHex(bytes),
            "req_id": reqId,
        ])
        // Awaiting the send would let the next tap's write overtake this one.
        // The receive loop notices when the socket breaks.
        socketTask.send(message) { _ in }
    }

    public func readState() async throws -> BulbState {
        let id = activeDeviceId ?? devices.first?.id ?? "sim-1"
        if isConnected {
            try? await sendJSON(["type": "gatt_read", "device_id": id, "char": "state"])
        }
        return latestStates[id] ?? BulbState()
    }

    public func readTelemetry() async throws -> DeviceTelemetry {
        let id = activeDeviceId ?? devices.first?.id ?? "sim-1"
        if isConnected {
            try? await sendJSON(["type": "gatt_read", "device_id": id, "char": "telemetry"])
        }
        return latestTelemetry[id] ?? DeviceTelemetry()
    }

    public func renderLiveFrame(state: BulbState, timeMs: UInt64) -> [Rgbw] {
        (try? BulbCoreBridge.renderFrame(state: state, timeMs: timeMs))
            ?? Array(repeating: .black, count: BulbHardware.ledCount)
    }

    public func execTextCommand(_ line: String, currentState: BulbState) async -> TextResult {
        // Text replies carry a device ID but no request ID. Never let a second
        // command take over the continuation waiting for the first reply.
        guard isConnected, pendingTextRequest == nil else {
            return TextResult(
                ok: false,
                message: isConnected ? "A console command is still pending" : "Not connected to sim-server (\(urlString))",
                gattHex: nil,
                state: currentState,
                telemetry: DeviceTelemetry(),
                frame: renderLiveFrame(state: currentState, timeMs: 0)
            )
        }
        let deviceId = activeDeviceId ?? devices.first?.id ?? "sim-1"
        let requestId = UUID()
        return await withCheckedContinuation { cont in
            let timeoutTask = Task { @MainActor [weak self] in
                try? await Task.sleep(for: .seconds(3))
                guard !Task.isCancelled,
                      let self,
                      self.pendingTextRequest?.id == requestId
                else {
                    return
                }
                self.failPendingTextRequest(
                    message: "Timed out waiting for sim-server response",
                    deviceId: deviceId,
                    fallbackState: currentState
                )
                // Discard the socket so a late reply cannot satisfy a future command.
                self.disconnect()
            }
            self.pendingTextRequest = PendingTextRequest(
                id: requestId,
                deviceId: deviceId,
                continuation: cont,
                timeoutTask: timeoutTask
            )
            Task { @MainActor [weak self] in
                guard let self, self.pendingTextRequest?.id == requestId else { return }
                do {
                    try await self.sendJSON([
                        "type": "text_cmd",
                        "device_id": deviceId,
                        "line": line,
                    ])
                } catch {
                    guard self.pendingTextRequest?.id == requestId else { return }
                    self.failPendingTextRequest(
                        message: error.localizedDescription,
                        deviceId: deviceId,
                        fallbackState: currentState
                    )
                    self.disconnect()
                }
            }
        }
    }

    private func finishPendingTextRequest(with result: TextResult) {
        guard let pending = pendingTextRequest else { return }
        pendingTextRequest = nil
        pending.timeoutTask.cancel()
        pending.continuation.resume(returning: result)
    }

    private func failPendingTextRequest(
        message: String,
        deviceId: String? = nil,
        fallbackState: BulbState? = nil
    ) {
        guard let id = pendingTextRequest?.deviceId, deviceId == nil || deviceId == id else { return }
        let st = latestStates[id] ?? fallbackState ?? BulbState()
        let tel = latestTelemetry[id] ?? DeviceTelemetry()
        finishPendingTextRequest(with: TextResult(
            ok: false,
            message: message,
            gattHex: nil,
            state: st,
            telemetry: tel,
            frame: renderLiveFrame(state: st, timeMs: 0)
        ))
    }

    private func sendJSON(_ payload: [String: Any]) async throws {
        guard let socketTask else {
            throw BulbTransportError.notConnected
        }
        try await socketTask.send(Self.message(payload))
    }

    private static func message(_ payload: [String: Any]) throws -> URLSessionWebSocketTask.Message {
        let data = try JSONSerialization.data(withJSONObject: payload, options: [])
        guard let text = String(data: data, encoding: .utf8) else {
            throw BulbTransportError.webSocketError("UTF-8 encoding failed")
        }
        return .string(text)
    }

    private func startReceiveLoop(task: URLSessionWebSocketTask) {
        receiveTask?.cancel()
        receiveTask = Task { [weak self] in
            while !Task.isCancelled {
                do {
                    let message = try await task.receive()
                    guard let self, self.socketTask === task else { break }
                    switch message {
                    case let .string(text):
                        self.handleServerText(text)
                    case let .data(data):
                        if let text = String(data: data, encoding: .utf8) {
                            self.handleServerText(text)
                        }
                    @unknown default:
                        break
                    }
                } catch {
                    guard let self, self.socketTask === task else { break }
                    self.socketTask = nil
                    self.pendingWriteReqIds.removeAll()
                    self.failPendingTextRequest(message: "WebSocket disconnected")
                    self.updateStatus(.disconnected)
                    break
                }
            }
        }
    }

    private func handleServerText(_ text: String) {
        guard let data = text.data(using: .utf8),
              let msg = try? JSONDecoder().decode(WsServerMessageWire.self, from: data)
        else {
            return
        }

        switch msg {
        case let .devices(list):
            var nextMap: [String: WsDeviceSnapshotWire] = [:]
            for snap in list {
                nextMap[snap.id] = snap
                latestStates[snap.id] = snap.state
                latestTelemetry[snap.id] = snap.telemetry
            }
            snapshotsById = nextMap
            pendingWriteReqIds = pendingWriteReqIds.filter { nextMap[$0.key] != nil }
            if activeDeviceId == nil || nextMap[activeDeviceId ?? ""] == nil {
                activeDeviceId = list.first?.id
            }
            onDevicesChanged?(devices)
            if let activeId = activeDeviceId {
                if let st = latestStates[activeId] {
                    onStateUpdate?(st)
                }
                if let tel = latestTelemetry[activeId] {
                    onTelemetryUpdate?(tel)
                }
            }

        case let .gattNotify(deviceId, charName, hex, reqId):
            guard let bytes = BulbCoreBridge.hexToData(hex) else { return }
            if charName == "state", let state = try? BulbCoreBridge.decodeState(bytes) {
                if let reqId, pendingWriteReqIds[deviceId] == reqId {
                    pendingWriteReqIds.removeValue(forKey: deviceId)
                }
                let renamed = latestStates[deviceId]?.name != state.name
                latestStates[deviceId] = state
                if renamed { onDevicesChanged?(devices) }
                if deviceId == activeDeviceId {
                    onStateUpdate?(state)
                }
            } else if charName == "telemetry", let tel = try? BulbCoreBridge.decodeTelemetry(bytes) {
                latestTelemetry[deviceId] = tel
                if deviceId == activeDeviceId {
                    onTelemetryUpdate?(tel)
                }
            }

        case let .textResult(deviceId, result):
            guard pendingTextRequest?.deviceId == deviceId else { return }
            latestStates[deviceId] = result.state
            latestTelemetry[deviceId] = result.telemetry
            if deviceId == activeDeviceId {
                onStateUpdate?(result.state)
                onTelemetryUpdate?(result.telemetry)
            }
            finishPendingTextRequest(with: result)

        case .pong, .unknown:
            break

        case let .error(deviceId, message, reqId):
            if let reqId {
                pendingWriteReqIds = pendingWriteReqIds.filter { $0.value != reqId }
            } else {
                failPendingTextRequest(message: message, deviceId: deviceId)
            }
        }
    }

    private func updateStatus(_ next: BulbConnectionStatus) {
        status = next
        onStatusChanged?(next)
    }
}
