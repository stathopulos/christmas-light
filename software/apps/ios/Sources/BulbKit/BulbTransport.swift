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
    case notConnected
    case deviceNotFound(String)
    case bluetoothUnavailable(String)
    case characteristicMissing(String)
    case invalidURL(String)
    case webSocketError(String)

    public var errorDescription: String? {
        switch self {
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
/// discovering all 4 GATT characteristics, subscribing to State & Telemetry notifications,
/// syncing the device clock on connect, and writing Rust-encoded binary GATT packets.
@MainActor
public final class CoreBluetoothTransport: NSObject, BulbTransport {
    public let kind: BulbDeviceKind = .ble

    private let serviceCBUUID = CBUUID(string: BulbCoreBridge.serviceUUID)
    private let commandCBUUID = CBUUID(string: BulbCoreBridge.commandUUID)
    private let stateCBUUID = CBUUID(string: BulbCoreBridge.stateUUID)
    private let telemetryCBUUID = CBUUID(string: BulbCoreBridge.telemetryUUID)
    private let frameCBUUID = CBUUID(string: BulbCoreBridge.frameUUID)

    private var centralManager: CBCentralManager?
    private var peripheralsById: [String: CBPeripheral] = [:]
    private var rssiById: [String: Int] = [:]
    private var connectedPeripheral: CBPeripheral?

    private var commandChar: CBCharacteristic?
    private var stateChar: CBCharacteristic?
    private var telemetryChar: CBCharacteristic?
    private var frameChar: CBCharacteristic?

    private var wantScanWhenPoweredOn = false
    private var pendingConnectId: String?
    private var connectContinuation: CheckedContinuation<Void, Error>?

    private var latestState = BulbState()
    private var latestTelemetry = DeviceTelemetry()
    private var hasReceivedState = false
    private var hasReceivedTelemetry = false
    private var latestFrame: [Rgbw]?

    public private(set) var activeDeviceId: String?
    public private(set) var status: BulbConnectionStatus = .disconnected
    public var isConnected: Bool {
        connectedPeripheral?.state == .connected && commandChar != nil
    }

    public var onStatusChanged: ((BulbConnectionStatus) -> Void)?
    public var onDevicesChanged: (([BulbDeviceDescriptor]) -> Void)?
    public var onStateUpdate: ((BulbState) -> Void)?
    public var onTelemetryUpdate: ((DeviceTelemetry) -> Void)?

    public override init() {
        super.init()
    }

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

    private func ensureCentralManager() -> CBCentralManager {
        if let centralManager {
            return centralManager
        }
        let options: [String: Any] = [
            CBCentralManagerOptionShowPowerAlertKey: false,
        ]
        let mgr = CBCentralManager(delegate: self, queue: .main, options: options)
        self.centralManager = mgr
        return mgr
    }

    /// Begin scanning for nearby Christmas Bulbs advertising `BulbCoreBridge.serviceUUID`.
    public func startScanning() {
        let mgr = ensureCentralManager()
        switch mgr.state {
        case .poweredOn:
            wantScanWhenPoweredOn = false
            updateStatus(.scanning)
            mgr.scanForPeripherals(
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
        if let centralManager, centralManager.state == .poweredOn {
            centralManager.stopScan()
        }
        if status == .scanning {
            updateStatus(isConnected ? .connected : .disconnected)
        }
    }

    public func connect(deviceId: String) async throws {
        let mgr = ensureCentralManager()
        guard mgr.state == .poweredOn else {
            let reason = describeCentralState(mgr.state)
            updateStatus(.unavailable(reason))
            throw BulbTransportError.bluetoothUnavailable(reason)
        }
        guard let peripheral = peripheralsById[deviceId] else {
            throw BulbTransportError.deviceNotFound(deviceId)
        }

        if let prev = connectContinuation {
            connectContinuation = nil
            prev.resume(throwing: BulbTransportError.notConnected)
        }
        if let prevId = pendingConnectId,
           prevId != deviceId,
           let prevPeripheral = peripheralsById[prevId] {
            mgr.cancelPeripheralConnection(prevPeripheral)
        }
        if let existing = connectedPeripheral, existing.identifier != peripheral.identifier {
            connectedPeripheral = nil
            mgr.cancelPeripheralConnection(existing)
        }

        stopScanning()
        commandChar = nil
        stateChar = nil
        telemetryChar = nil
        frameChar = nil
        hasReceivedState = false
        hasReceivedTelemetry = false
        activeDeviceId = deviceId
        pendingConnectId = deviceId
        updateStatus(.connecting)

        try await withCheckedThrowingContinuation { (cont: CheckedContinuation<Void, Error>) in
            self.connectContinuation = cont
            peripheral.delegate = self
            mgr.connect(peripheral, options: nil)
        }
    }

    public func disconnect() {
        if let cont = connectContinuation {
            connectContinuation = nil
            cont.resume(throwing: CancellationError())
        }
        if let peripheral = connectedPeripheral ?? pendingConnectId.flatMap({ peripheralsById[$0] }), let centralManager {
            centralManager.cancelPeripheralConnection(peripheral)
        }
        connectedPeripheral = nil
        commandChar = nil
        stateChar = nil
        telemetryChar = nil
        frameChar = nil
        hasReceivedState = false
        hasReceivedTelemetry = false
        activeDeviceId = nil
        pendingConnectId = nil
        updateStatus(.disconnected)
    }

    public func writeGattCommand(_ bytes: Data) async throws {
        guard let peripheral = connectedPeripheral, peripheral.state == .connected else {
            throw BulbTransportError.notConnected
        }
        guard let commandChar else {
            throw BulbTransportError.characteristicMissing("Command")
        }
        let writeType: CBCharacteristicWriteType =
            commandChar.properties.contains(.writeWithoutResponse) ? .withoutResponse : .withResponse
        peripheral.writeValue(bytes, for: commandChar, type: writeType)
    }

    public func cachedState() -> BulbState? {
        hasReceivedState ? latestState : nil
    }

    public func cachedTelemetry() -> DeviceTelemetry? {
        hasReceivedTelemetry ? latestTelemetry : nil
    }

    public func readState() async throws -> BulbState {
        if let peripheral = connectedPeripheral, let stateChar {
            peripheral.readValue(for: stateChar)
        }
        return latestState
    }

    public func readTelemetry() async throws -> DeviceTelemetry {
        if let peripheral = connectedPeripheral, let telemetryChar {
            peripheral.readValue(for: telemetryChar)
        }
        return latestTelemetry
    }

    public func renderLiveFrame(state: BulbState, timeMs: UInt64) -> [Rgbw] {
        (try? BulbCoreBridge.renderFrame(state: state, timeMs: timeMs))
            ?? latestFrame
            ?? Array(repeating: .black, count: BulbHardware.ledCount)
    }

    public func execTextCommand(_ line: String, currentState: BulbState) async -> TextResult {
        guard let gattBytes = BulbCoreBridge.parseTextCommandToGatt(line, state: currentState) else {
            return TextResult(
                ok: false,
                message: "BLE mode only supports control commands (e.g. 'pattern fire', 'color warm', 'sleep timer 30m').",
                gattHex: nil,
                state: latestState,
                telemetry: latestTelemetry,
                frame: renderLiveFrame(state: latestState, timeMs: 0)
            )
        }
        let hex = BulbCoreBridge.dataToHex(gattBytes)
        do {
            try await writeGattCommand(gattBytes)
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

    private func failPendingConnect(peripheral: CBPeripheral, error: Error) {
        centralManager?.cancelPeripheralConnection(peripheral)
        if connectedPeripheral?.identifier == peripheral.identifier {
            connectedPeripheral = nil
            commandChar = nil
            stateChar = nil
            telemetryChar = nil
            frameChar = nil
        }
        if activeDeviceId == peripheral.identifier.uuidString {
            activeDeviceId = nil
        }
        if pendingConnectId == peripheral.identifier.uuidString {
            pendingConnectId = nil
        }
        updateStatus(.disconnected)
        if let cont = connectContinuation {
            connectContinuation = nil
            cont.resume(throwing: error)
        }
    }

    private func syncLocalClockOnConnect() {
        let now = Date()
        let comps = Calendar.current.dateComponents([.hour, .minute], from: now)
        let localMinute = UInt16((comps.hour ?? 0) * 60 + (comps.minute ?? 0))
        let unixSecs = UInt64(max(0, now.timeIntervalSince1970))
        if let bytes = try? BulbCoreBridge.encodeCommand(
            .syncClock(localMinuteOfDay: localMinute, unixSecs: unixSecs)
        ) {
            Task { @MainActor [weak self] in
                try? await self?.writeGattCommand(bytes)
            }
        }
    }
}

extension CoreBluetoothTransport: CBCentralManagerDelegate {
    nonisolated public func centralManagerDidUpdateState(_ central: CBCentralManager) {
        let state = central.state
        Task { @MainActor [weak self] in
            guard let self else { return }
            switch state {
            case .poweredOn:
                if self.wantScanWhenPoweredOn {
                    self.startScanning()
                } else if !self.isConnected {
                    self.updateStatus(.disconnected)
                }
            case .poweredOff, .unauthorized, .unsupported:
                self.wantScanWhenPoweredOn = false
                self.connectedPeripheral = nil
                self.commandChar = nil
                self.stateChar = nil
                self.telemetryChar = nil
                self.frameChar = nil
                self.activeDeviceId = nil
                self.pendingConnectId = nil
                let msg = self.describeCentralState(state)
                self.updateStatus(.unavailable(msg))
                if let cont = self.connectContinuation {
                    self.connectContinuation = nil
                    cont.resume(throwing: BulbTransportError.bluetoothUnavailable(msg))
                }
            case .unknown, .resetting:
                break
            @unknown default:
                break
            }
        }
    }

    nonisolated public func centralManager(
        _ central: CBCentralManager,
        didDiscover peripheral: CBPeripheral,
        advertisementData: [String: Any],
        rssi RSSI: NSNumber
    ) {
        let id = peripheral.identifier.uuidString
        let rssiValue = RSSI.intValue
        Task { @MainActor [weak self] in
            guard let self else { return }
            self.peripheralsById[id] = peripheral
            self.rssiById[id] = rssiValue
            self.onDevicesChanged?(self.discoveredDevices)
        }
    }

    nonisolated public func centralManager(_ central: CBCentralManager, didConnect peripheral: CBPeripheral) {
        Task { @MainActor [weak self] in
            guard let self else { return }
            guard peripheral.identifier.uuidString == self.pendingConnectId else {
                central.cancelPeripheralConnection(peripheral)
                return
            }
            self.connectedPeripheral = peripheral
            peripheral.delegate = self
            peripheral.discoverServices([self.serviceCBUUID])
        }
    }

    nonisolated public func centralManager(
        _ central: CBCentralManager,
        didFailToConnect peripheral: CBPeripheral,
        error: Error?
    ) {
        Task { @MainActor [weak self] in
            guard let self else { return }
            guard peripheral.identifier.uuidString == self.pendingConnectId else { return }
            self.pendingConnectId = nil
            if self.activeDeviceId == peripheral.identifier.uuidString {
                self.activeDeviceId = nil
            }
            self.updateStatus(.disconnected)
            if let cont = self.connectContinuation {
                self.connectContinuation = nil
                cont.resume(throwing: error ?? BulbTransportError.notConnected)
            }
        }
    }

    nonisolated public func centralManager(
        _ central: CBCentralManager,
        didDisconnectPeripheral peripheral: CBPeripheral,
        error: Error?
    ) {
        Task { @MainActor [weak self] in
            guard let self else { return }
            let id = peripheral.identifier.uuidString
            if self.connectedPeripheral?.identifier == peripheral.identifier {
                self.connectedPeripheral = nil
                self.commandChar = nil
                self.stateChar = nil
                self.telemetryChar = nil
                self.frameChar = nil
                if self.activeDeviceId == id {
                    self.activeDeviceId = nil
                }
                if self.pendingConnectId == nil || self.pendingConnectId == id {
                    self.updateStatus(.disconnected)
                }
            }
            if id == self.pendingConnectId {
                self.pendingConnectId = nil
                if let cont = self.connectContinuation {
                    self.connectContinuation = nil
                    cont.resume(throwing: error ?? BulbTransportError.notConnected)
                }
            }
        }
    }
}

extension CoreBluetoothTransport: CBPeripheralDelegate {
    nonisolated public func peripheral(_ peripheral: CBPeripheral, didDiscoverServices error: Error?) {
        Task { @MainActor [weak self] in
            guard let self else { return }
            guard peripheral.identifier == self.connectedPeripheral?.identifier else { return }
            if let error {
                self.failPendingConnect(peripheral: peripheral, error: error)
                return
            }
            guard let service = peripheral.services?.first(where: { $0.uuid == self.serviceCBUUID }) else {
                self.failPendingConnect(
                    peripheral: peripheral,
                    error: BulbTransportError.characteristicMissing("Primary Service")
                )
                return
            }
            peripheral.discoverCharacteristics(
                [self.commandCBUUID, self.stateCBUUID, self.telemetryCBUUID, self.frameCBUUID],
                for: service
            )
        }
    }

    nonisolated public func peripheral(
        _ peripheral: CBPeripheral,
        didDiscoverCharacteristicsFor service: CBService,
        error: Error?
    ) {
        Task { @MainActor [weak self] in
            guard let self else { return }
            guard peripheral.identifier == self.connectedPeripheral?.identifier else { return }
            if let error {
                self.failPendingConnect(peripheral: peripheral, error: error)
                return
            }
            for ch in service.characteristics ?? [] {
                switch ch.uuid {
                case self.commandCBUUID:
                    self.commandChar = ch
                case self.stateCBUUID:
                    self.stateChar = ch
                    if ch.properties.contains(.notify) {
                        peripheral.setNotifyValue(true, for: ch)
                    }
                    peripheral.readValue(for: ch)
                case self.telemetryCBUUID:
                    self.telemetryChar = ch
                    if ch.properties.contains(.notify) {
                        peripheral.setNotifyValue(true, for: ch)
                    }
                    peripheral.readValue(for: ch)
                case self.frameCBUUID:
                    self.frameChar = ch
                default:
                    break
                }
            }

            guard self.commandChar != nil else {
                self.failPendingConnect(
                    peripheral: peripheral,
                    error: BulbTransportError.characteristicMissing("Command")
                )
                return
            }

            self.pendingConnectId = nil
            self.updateStatus(.connected)
            self.syncLocalClockOnConnect()

            if let cont = self.connectContinuation {
                self.connectContinuation = nil
                cont.resume()
            }
        }
    }

    nonisolated public func peripheral(
        _ peripheral: CBPeripheral,
        didUpdateValueFor characteristic: CBCharacteristic,
        error: Error?
    ) {
        guard error == nil, let data = characteristic.value else { return }
        let peripheralId = peripheral.identifier
        let uuid = characteristic.uuid
        Task { @MainActor [weak self] in
            guard let self, peripheralId == self.connectedPeripheral?.identifier else { return }
            switch uuid {
            case self.stateCBUUID:
                if let state = try? BulbCoreBridge.decodeState(data) {
                    self.latestState = state
                    self.hasReceivedState = true
                    self.onStateUpdate?(state)
                }
            case self.telemetryCBUUID:
                if let telemetry = try? BulbCoreBridge.decodeTelemetry(data) {
                    self.latestTelemetry = telemetry
                    self.hasReceivedTelemetry = true
                    self.onTelemetryUpdate?(telemetry)
                }
            case self.frameCBUUID:
                if data.count == BulbHardware.ledCount * 4 {
                    var pixels = [Rgbw]()
                    pixels.reserveCapacity(BulbHardware.ledCount)
                    for i in 0..<BulbHardware.ledCount {
                        let base = i * 4
                        pixels.append(Rgbw(r: data[base], g: data[base + 1], b: data[base + 2], w: data[base + 3]))
                    }
                    self.latestFrame = pixels
                }
            default:
                break
            }
        }
    }
}

// MARK: - WsSimTransport (`ws://127.0.0.1:9753/ws` Live Hub Bridge)

private struct WsDeviceSnapshotWire: Decodable {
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

private enum WsServerMessageWire: Decodable {
    case devices([WsDeviceSnapshotWire])
    case gattNotify(deviceId: String, charName: String, hex: String)
    case textResult(deviceId: String, result: TextResult)
    case pong
    case error(deviceId: String?, message: String)

    private enum CodingKeys: String, CodingKey {
        case type
        case devices
        case deviceId = "device_id"
        case charName = "char"
        case hex
        case result
        case message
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
                hex: try c.decode(String.self, forKey: .hex)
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
                message: try c.decode(String.self, forKey: .message)
            )
        default:
            self = .error(deviceId: nil, message: "Unknown WS message type '\(type)'")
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

    public private(set) var urlString: String
    public private(set) var activeDeviceId: String?
    public private(set) var status: BulbConnectionStatus = .disconnected
    public var isConnected: Bool { status == .connected && socketTask != nil }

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
        let message = try Self.message([
            "type": "gatt_write",
            "device_id": deviceId,
            "hex": BulbCoreBridge.dataToHex(bytes),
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
        guard isConnected else {
            return TextResult(
                ok: false,
                message: "Not connected to sim-server (\(urlString))",
                gattHex: nil,
                state: currentState,
                telemetry: DeviceTelemetry(),
                frame: renderLiveFrame(state: currentState, timeMs: 0)
            )
        }
        let deviceId = activeDeviceId ?? devices.first?.id ?? "sim-1"
        let requestId = UUID()
        return await withCheckedContinuation { cont in
            self.failPendingTextRequest(
                message: "Superseded by newer command",
                deviceId: deviceId,
                fallbackState: currentState
            )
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
            }
            self.pendingTextRequest = PendingTextRequest(
                id: requestId,
                continuation: cont,
                timeoutTask: timeoutTask
            )
            Task { @MainActor [weak self] in
                guard let self else { return }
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
        guard pendingTextRequest != nil else { return }
        let id = deviceId ?? activeDeviceId ?? "sim-1"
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

    private func sendJSON(_ payload: [String: String]) async throws {
        guard let socketTask else {
            throw BulbTransportError.notConnected
        }
        try await socketTask.send(Self.message(payload))
    }

    private static func message(_ payload: [String: String]) throws -> URLSessionWebSocketTask.Message {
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

        case let .gattNotify(deviceId, charName, hex):
            guard let bytes = BulbCoreBridge.hexToData(hex) else { return }
            if charName == "state", let state = try? BulbCoreBridge.decodeState(bytes) {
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
            latestStates[deviceId] = result.state
            latestTelemetry[deviceId] = result.telemetry
            if deviceId == activeDeviceId {
                onStateUpdate?(result.state)
                onTelemetryUpdate?(result.telemetry)
            }
            finishPendingTextRequest(with: result)

        case .pong:
            break

        case let .error(deviceId, message):
            failPendingTextRequest(message: message, deviceId: deviceId)
        }
    }

    private func updateStatus(_ next: BulbConnectionStatus) {
        status = next
        onStatusChanged?(next)
    }
}
