import CoreBluetooth
@testable import BulbKit

/// Stands in for iOS and its radio. Like CoreBluetooth, it answers later, on the main queue and in
/// order, never from inside a call. Misuse that iOS only writes to its log is kept for the tests.
final class FakeBluetooth: BluetoothCentral {
    /// iOS reports the end of a connection a moment after the app asks for it. By then the app may have
    /// asked for a new one to the same bulb. Apple doesn't document what happens then, so the app has
    /// to cope with all of these.
    enum HangUp: CaseIterable {
        case reported, reportedAndConnectLost, unreported
    }

    weak var delegate: (any BluetoothCentralDelegate)?
    private(set) var state = CBManagerState.unknown
    private(set) var bulbs: [FakeBulb] = []
    private(set) var isScanning = false
    private(set) var scanCount = 0
    private(set) var retrievedIdentifiers: [UUID] = []
    private(set) var waitingEvents = 0
    var hangUp = HangUp.reported
    var misuse: [String] = []
    /// Called after each event, to notice what the app shows only for a moment.
    var afterEvent: () -> Void = {}

    /// Like a new `CBCentralManager`, this knows its state only a moment later.
    func start(_ delegate: any BluetoothCentralDelegate, as state: CBManagerState) -> any BluetoothCentral {
        self.delegate = delegate
        change(to: state)
        return self
    }

    func change(to state: CBManagerState) {
        later {
            self.state = state
            if state != .poweredOn {
                // iOS doesn't report the connections that this ends.
                self.isScanning = false
                self.bulbs.forEach { $0.forget(completely: state != .poweredOff) }
            }
            self.delegate?.centralDidUpdateState()
        }
    }

    func add(_ bulb: FakeBulb) {
        bulb.radio = self
        bulbs.append(bulb)
    }

    func later(after delay: DispatchTimeInterval? = nil, _ event: @escaping @MainActor () -> Void) {
        waitingEvents += 1
        let run = {
            MainActor.assumeIsolated {
                event()
                self.waitingEvents -= 1
                self.afterEvent()
            }
        }
        if let delay {
            DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: run)
        } else {
            DispatchQueue.main.async(execute: run)
        }
    }

    private func discover(_ bulb: FakeBulb) {
        later {
            guard self.isScanning, bulb.state == .disconnected else { return }
            bulb.isKnown = true
            self.delegate?.didDiscover(bulb, rssi: bulb.rssi)
        }
    }

    func scanForPeripherals(withServices serviceUUIDs: [CBUUID]?, options: [String: Any]?) {
        guard state == .poweredOn else { return misuse.append("scan without Bluetooth") }
        if serviceUUIDs != [FakeBulb.service] { misuse.append("scan for other devices") }
        scanCount += 1
        isScanning = true
        bulbs.forEach(discover)
    }

    func stopScan() {
        if state != .poweredOn { misuse.append("stop scanning without Bluetooth") }
        isScanning = false
    }

    func retrievePeripherals(withIdentifiers identifiers: [UUID]) -> [any BluetoothPeripheral] {
        guard state == .poweredOn else {
            misuse.append("retrieve peripherals without Bluetooth")
            return []
        }
        retrievedIdentifiers.append(contentsOf: identifiers)
        var found: [any BluetoothPeripheral] = []
        for id in identifiers {
            if let bulb = bulbs.first(where: { $0.identifier == id && $0.canRetrieve }) {
                bulb.isKnown = true
                found.append(bulb)
            }
        }
        return found
    }

    func connect(_ peripheral: any BluetoothPeripheral) {
        let bulb = peripheral as! FakeBulb
        guard state == .poweredOn else { return misuse.append("connect without Bluetooth") }
        guard bulb.isKnown else { return misuse.append("connect to a bulb from before the reset") }
        bulb.connect()
    }

    func cancelPeripheralConnection(_ peripheral: any BluetoothPeripheral) {
        guard state == .poweredOn else { return misuse.append("cancel without Bluetooth") }
        (peripheral as! FakeBulb).cancel()
    }
}

/// A simulated bulb in range of the fake radio. Every read and write goes to the Rust simulator, so
/// nothing here knows the protocol.
final class FakeBulb: BluetoothPeripheral {
    static let service = CBUUID(string: BulbCoreBridge.serviceUUID)
    static let characteristics = [
        "update": CBUUID(string: "c1050006-b01b-4c48-9a54-786d61730001"),
        "command": CBUUID(string: BulbCoreBridge.commandUUID),
        "state": CBUUID(string: BulbCoreBridge.stateUUID),
        "telemetry": CBUUID(string: BulbCoreBridge.telemetryUUID),
        "diagnostics": CBUUID(string: BulbCoreBridge.diagnosticsUUID),
        "frame": CBUUID(string: BulbCoreBridge.frameUUID),
    ]
    static let lost = CBError(.peripheralDisconnected)

    /// iOS sends one thing at a time and keeps the rest waiting, in order.
    private final class Line {
        var operations: [(name: String, finish: (Error?) -> Void)] = []
        var isBusy = false
    }

    /// One connection. The app has to discover everything again in the next one.
    private final class Link {
        let requests = Line()
        var characteristics: [CBMutableCharacteristic] = []
        var subscribed: [CBMutableCharacteristic] = []
    }

    typealias Step = (_ proceed: @escaping (Error?) -> Void) -> Void

    let identifier = UUID()
    let bulb: RustVirtualBulb
    let rssi: Int
    fileprivate(set) weak var radio: FakeBluetooth!
    fileprivate(set) var isKnown = false
    var canRetrieve = true
    private(set) var state = CBPeripheralState.disconnected
    private(set) var services: [CBService]?
    private var link: Link?
    private var attempt: NSObject?
    private var hangingUp: NSObject?

    /// One-time events right before a step. They can fail it, delay it or cut the connection.
    var before: [String: Step] = [:]
    /// What this bulb doesn't have, by name.
    var missing: Set<String> = []
    var diagnostics: Data?
    var updateStatus = Data()
    var updateWrites: [Data] = []
    var onUpdateRead: (() -> Data)?
    var onUpdateWrite: ((Data) -> Error?)?
    var notificationLimit = Int.max
    var readLimit = Int.max
    var periodicTelemetry = true
    private(set) var reads: [String] = []
    var maxWriteWithResponse = 128
    var maxWriteWithoutResponse = 128
    /// Whether iOS answers what was still waiting when the connection was lost. It may or may not.
    var answersLostWrites = false
    /// The commands that the bulb accepted.
    private(set) var accepted: [Data] = []
    private(set) var reports = 0

    init(_ name: String, rssi: Int) {
        bulb = RustVirtualBulb(name: name)
        self.rssi = rssi
    }

    var name: String? { try? bulb.state().name }
    var isIdle: Bool { radio.waitingEvents == 0 && link?.requests.isBusy != true }

    func fail(_ step: String, _ error: Error = CBATTError(.unlikelyError)) {
        before[step] = { $0(error) }
    }

    /// Stops at `step` until the returned function is called.
    func hold(_ step: String) -> () -> Void {
        var released = false
        var resume: (() -> Void)?
        before[step] = { proceed in
            if released { proceed(nil) } else { resume = { proceed(nil) } }
        }
        return {
            released = true
            resume?()
        }
    }

    /// Someone presses the button, or another app changes the bulb.
    func change(_ line: String) throws {
        _ = try bulb.execTextCommand(line)
        report()
    }

    /// CoreBluetooth removes the service and may never answer outstanding requests.
    func invalidateLampService() {
        guard let service = services?.first, let link else { return }
        radio.later {
            guard self.link === link else { return }
            self.services = []
            self.keepReporting(over: Link())
            self.radio.delegate?.didModifyServices(self, invalidatedServices: [service])
        }
    }

    /// The bulb goes out of range or loses power.
    func drop() {
        guard let link else { return }
        end()
        state = .disconnected
        if answersLostWrites { link.requests.operations.forEach { $0.finish(Self.lost) } }
        tell { $0.didDisconnect(self, error: Self.lost) }
    }

    // MARK: What the radio does

    private func end() {
        link = nil
        attempt = nil
        services = nil
    }

    fileprivate func forget(completely: Bool) {
        end()
        hangingUp = nil
        state = .disconnected
        if completely { isKnown = false }
    }

    fileprivate func connect() {
        guard state != .connected else { return tell { $0.didConnect(self) } }
        attempt = NSObject()
        state = .connecting
        if hangingUp == nil { startConnecting() }
    }

    private func startConnecting() {
        let attempt = attempt
        radio.later {
            guard self.attempt === attempt else { return }
            self.pass("connect") { error in
                guard self.attempt === attempt else { return }
                self.attempt = nil
                self.state = error == nil ? .connected : .disconnected
                if error == nil { self.keepReporting(over: Link()) }
                self.tell { error == nil ? $0.didConnect(self) : $0.didFailToConnect(self, error: error) }
            }
        }
    }

    fileprivate func cancel() {
        guard state == .connecting || state == .connected else { return }
        end()
        state = .disconnecting
        guard hangingUp == nil else { return }
        let ending = NSObject()
        hangingUp = ending
        // It takes the radio a moment.
        radio.later(after: .milliseconds(5)) {
            guard self.hangingUp === ending else { return }
            // Until now, an answer to an earlier request can still arrive.
            self.radio.delegate?.didDiscoverServices(self, error: nil)
            self.hangingUp = nil
            if self.attempt != nil, self.radio.hangUp == .unreported { return self.startConnecting() }
            if self.radio.hangUp == .reportedAndConnectLost { self.attempt = nil }
            if self.attempt == nil { self.state = .disconnected } else { self.startConnecting() }
            self.radio.delegate?.didDisconnect(self, error: nil)
        }
    }

    private func pass(_ step: String, _ proceed: @escaping (Error?) -> Void) {
        if let event = before.removeValue(forKey: step) { event(proceed) } else { proceed(nil) }
    }

    private func tell(_ event: @escaping @MainActor (any BluetoothCentralDelegate) -> Void) {
        radio.later { if let delegate = self.radio.delegate { event(delegate) } }
    }

    /// Whatever the bulb is lost in the middle of gets no answer.
    private func send(_ name: String, over line: KeyPath<Link, Line> = \.requests, _ finish: @escaping (Error?) -> Void) {
        guard let link else { return radio.misuse.append("\(name) without a connection") }
        link[keyPath: line].operations.append((name, finish))
        next(in: link[keyPath: line], of: link)
    }

    private func next(in line: Line, of link: Link) {
        guard !line.isBusy, let operation = line.operations.first else { return }
        line.isBusy = true
        radio.later {
            guard self.link === link else { return }
            self.pass(operation.name) { error in
                guard self.link === link else { return }
                line.operations.removeFirst()
                operation.finish(error)
                line.isBusy = false
                self.next(in: line, of: link)
            }
        }
    }

    private func name(_ characteristic: CBCharacteristic) -> String {
        if link?.characteristics.contains(where: { $0 === characteristic }) != true {
            radio.misuse.append("a characteristic from another connection")
        }
        return Self.characteristics.first { $0.value == characteristic.uuid }!.key
    }

    private func value(_ name: String) throws -> Data {
        switch name {
        case "update": return onUpdateRead?() ?? updateStatus
        case "diagnostics": return diagnostics ?? Data()
        case "state": return try bulb.readStateGatt()
        case "telemetry": return try bulb.readTelemetryGatt()
        default: throw CBATTError(.readNotPermitted)
        }
    }

    /// Like the firmware, report telemetry all the time. A real bulb does it every second.
    private func keepReporting(over link: Link) {
        self.link = link
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(100)) {
            guard self.link === link else { return }
            if self.periodicTelemetry { self.reportTelemetry() }
            self.keepReporting(over: link)
        }
    }

    func reportTelemetry() { report(only: "telemetry") }

    /// The firmware also reports everything after each command and when the bulb changes by itself.
    private func report(only: String? = nil) {
        let currentLink = link
        for characteristic in currentLink?.subscribed ?? [] {
            let name = name(characteristic)
            guard only == nil || only == name, let value = try? value(name).prefix(notificationLimit) else { continue }
            reports += 1
            if let event = before.removeValue(forKey: "notify \(name)") {
                radio.later {
                    event { error in
                        guard self.link === currentLink, error == nil else { return }
                        self.tell {
                            guard self.link === currentLink else { return }
                            characteristic.value = value
                            $0.didUpdateValue(self, for: characteristic, error: nil)
                        }
                    }
                }
            } else {
                tell {
                    guard self.link === currentLink else { return }
                    characteristic.value = value
                    $0.didUpdateValue(self, for: characteristic, error: nil)
                }
            }
        }
    }

    // MARK: What the app asks for

    func discoverServices(_ serviceUUIDs: [CBUUID]?) {
        send("find service") { error in
            if error == nil {
                let found = serviceUUIDs == [Self.service] && !self.missing.contains("service")
                self.services = found ? [CBMutableService(type: Self.service, primary: true)] : []
            }
            self.tell { $0.didDiscoverServices(self, error: error) }
        }
    }

    func discoverCharacteristics(_ characteristicUUIDs: [CBUUID]?, for service: CBService) {
        send("find characteristics") { error in
            if error == nil {
                let found = Self.characteristics
                    .filter { $0.key != "diagnostics" || self.diagnostics != nil }
                    .filter { characteristicUUIDs?.contains($0.value) != false && !self.missing.contains($0.key) }
                    .map { name, uuid in
                        let writes = name == "command"
                        return CBMutableCharacteristic(
                            type: uuid,
                            properties: writes ? [.write, .writeWithoutResponse] : (name == "diagnostics" ? [.read] : [.read, .notify]),
                            value: nil,
                            permissions: writes ? .writeable : .readable
                        )
                    }
                self.link?.characteristics = found
                (service as! CBMutableService).characteristics = found
            }
            self.tell { $0.didDiscoverCharacteristics(self, for: service, error: error) }
        }
    }

    func readValue(for characteristic: CBCharacteristic) {
        let name = name(characteristic)
        reads.append(name)
        send("read \(name)") { error in
            let result = Result { try error.map { throw $0 } ?? self.value(name).prefix(self.readLimit) }
            // A notification or write acknowledgement can overtake a read callback.
            self.pass("deliver \(name)") { _ in
                self.tell {
                    switch result {
                    case let .success(value):
                        (characteristic as! CBMutableCharacteristic).value = value
                        $0.didUpdateValue(self, for: characteristic, error: nil)
                    case let .failure(error):
                        $0.didUpdateValue(self, for: characteristic, error: error)
                    }
                }
            }
        }
    }

    func setNotifyValue(_ enabled: Bool, for characteristic: CBCharacteristic) {
        send("subscribe \(name(characteristic))") { error in
            if error == nil, enabled { self.link?.subscribed.append(characteristic as! CBMutableCharacteristic) }
            self.tell { $0.didUpdateNotificationState(self, for: characteristic, error: error) }
        }
    }

    func maximumWriteValueLength(for type: CBCharacteristicWriteType) -> Int {
        type == .withResponse ? maxWriteWithResponse : maxWriteWithoutResponse
    }

    func writeValue(_ data: Data, for characteristic: CBCharacteristic, type: CBCharacteristicWriteType) {
        let target = name(characteristic)
        if type == .withResponse {
            if target == "update" {
                send("write update") { error in
                    let error = error ?? {
                        self.updateWrites.append(data)
                        return self.onUpdateWrite?(data)
                    }()
                    self.tell { $0.didWriteValue(self, for: characteristic, error: error) }
                }
                return
            }
            send("write") { error in
                let error = error ?? self.accept(data)
                // The bulb can apply a command even if iOS never delivers its acknowledgement.
                self.pass("acknowledge write") { failure in
                    self.tell { $0.didWriteValue(self, for: characteristic, error: failure ?? error) }
                }
                if error == nil { self.report() }
            }
        } else {
            radio.misuse.append("write without response")
        }
    }

    private func accept(_ data: Data) -> Error? {
        do {
            try bulb.writeGatt(data)
            accepted.append(data)
            return nil
        } catch {
            // The firmware's answer to a command that it can't read.
            return NSError(domain: CBATTErrorDomain, code: 0x13, userInfo: [NSLocalizedDescriptionKey: "The value is not allowed."])
        }
    }
}
