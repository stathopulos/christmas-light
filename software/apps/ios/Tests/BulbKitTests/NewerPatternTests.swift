import Network
import XCTest
@testable import BulbKit

/// The app connected to a bulb that plays something only a later version knows.
final class NewerPatternTests: XCTestCase {
    private static let color = #"{"r":1,"g":2,"b":3,"w":4}"#
    private static let stop = #"{"color":\#(color),"duration_ds":15}"#

    /// Each mode as the hub sends it, and as in a state packet.
    private static let modes: [(name: String, json: String, bytes: [UInt8])] = [
        (
            "pattern",
            #"{"kind":"builtin","pattern":"newer","params":{"speed":1,"intensity":2,"primary":\#(color),"secondary":\#(color)}}"#,
            [1, 200, 1, 2, 1, 2, 3, 4, 1, 2, 3, 4]
        ),
        (
            "transition",
            #"{"kind":"custom","custom":{"kind":"sequence","stops":[\#(repeatElement(stop, count: 8).joined(separator: ","))],"len":1,"transition":"newer","speed":1}}"#,
            [2, 0, 200, 1, 1, 1, 2, 3, 4, 15, 0]
        ),
        (
            "motion",
            #"{"kind":"custom","custom":{"kind":"paint3x3","leds":[\#(repeatElement(color, count: 9).joined(separator: ","))],"motion":"newer","speed":1}}"#,
            [2, 1, 200, 1] + repeatElement([1, 2, 3, 4], count: 9).joined()
        ),
        ("custom kind", #"{"kind":"custom","custom":{"kind":"newer","size":3}}"#, [2, 200, 3, 7, 7, 7]),
        ("light mode", #"{"kind":"newer","size":3}"#, [200, 3, 7, 7, 7]),
    ]

    @MainActor
    func testANewerModeStaysUntilAnotherIsChosen() async throws {
        for (name, json, bytes) in Self.modes {
            let hub = try NewerHub(json: json, bytes: bytes)
            let vm = BulbViewModel(startBackgroundTick: false)
            vm.connectWSHub(url: await hub.start())
            try await wait("\(name) to appear") { vm.readyForCommands && vm.state.name == "Porch" }
            let label = { (mode: LightMode) in mode.label(palette: vm.paletteSwatches) }

            let shows = { (bulb: BulbState) in
                var expected = bulb
                expected.mode = vm.state.mode
                return vm.state == expected && label(vm.state.mode) == "Newer pattern"
            }
            XCTAssertTrue(shows(try hub.bulb.state()), "\(name): \(vm.state)")
            XCTAssertEqual(vm.selectedTab, .patterns)
            XCTAssertNil(vm.activeBuiltinPattern)
            XCTAssertFalse(vm.animatesPreview)
            let frame = vm.renderFrame()
            XCTAssertEqual(Set(frame).count, 1, "\(frame)")
            XCTAssertGreaterThan(frame[0].r, 0)
            XCTAssertEqual(frame[0], Rgbw(r: frame[0].r, g: frame[0].r, b: frame[0].r))

            // The packets that follow have the same mode, so they must not change tabs.
            vm.selectedTab = .color
            var sleep = SleepConfig()
            sleep.timerMins = 15
            let changes: [(BulbCommand, () -> Void)] = [
                (.setBrightness(brightness: 40), { vm.setBrightness(40) }),
                (.setSleepConfig(sleep: sleep), { vm.setSleepTimer(minutes: 15) }),
                (.savePreset(slot: 6), { vm.savePreset(6) }),
                (.setPower(on: false), { vm.setPower(false) }),
            ]
            let slider = PatternParams(speed: 9, intensity: 9, primary: .warmWhite, secondary: .black)
            for (index, (command, change)) in changes.enumerated() {
                // A slider for the last pattern can still be moving when the bulb gets a newer one.
                vm.updatePatternParams(slider, debounced: false)
                change()
                try await wait("\(name) to stay after \(command)") {
                    hub.received.count > index && (try? hub.bulb.state()).map(shows) == true
                }
            }
            XCTAssertEqual(hub.received, try changes.map { try BulbCoreBridge.encodeCommand($0.0) }, name)
            XCTAssertEqual(vm.selectedTab, .color)
            XCTAssertEqual(vm.presets[6].brightness, 40)
            XCTAssertEqual(label(vm.presets[6].mode), "Newer pattern")

            vm.selectBuiltinPattern(.fire)
            try await wait("the pattern") { !hub.playsNewerMode }
            try await wait("its answer") { vm.state.power }
            XCTAssertEqual(vm.activeBuiltinPattern, .fire)
            vm.disconnectWSHub()
        }
    }

    /// Text commands are worked out in Rust, from the state that the app has.
    func testConsoleCommandsWorkFromANewerState() throws {
        for (name, json, _) in Self.modes {
            var state = BulbState(power: true)
            state.mode = try JSONDecoder().decode(LightMode.self, from: Data(json.utf8))
            XCTAssertEqual(
                BulbCoreBridge.parseTextCommandToGatt("toggle", state: state),
                try BulbCoreBridge.encodeCommand(.setPower(on: false)), name
            )
        }
    }

    @MainActor
    func testWsStaleNotifyBeforeRecallResponseDoesNotCacheStalePreset() async throws {
        let hub = try NewerHub(json: #"{"kind":"solid","color":{"r":255,"g":200,"b":100,"w":0}}"#, bytes: [])
        hub.playsNewerMode = false
        try hub.bulb.writeGatt(try BulbCoreBridge.encodeCommand(.setBrightness(brightness: 200)))
        try hub.bulb.writeGatt(try BulbCoreBridge.encodeCommand(.savePreset(slot: 0)))
        try hub.bulb.writeGatt(try BulbCoreBridge.encodeCommand(.setBrightness(brightness: 40)))

        let vm = BulbViewModel(startBackgroundTick: false)
        vm.connectWSHub(url: await hub.start())
        try await wait("initial WS state") { vm.readyForCommands && vm.state.brightness == 40 }

        hub.holdReplies = true
        vm.recallPreset(0)
        try await wait("recall write reached hub") { hub.heldWrites.count == 1 }

        // A stale periodic hub broadcast without matching req_id must not clear awaitsUnknownPreset,
        // nor may re-selecting the same WS device clear pendingWriteReqIds.
        hub.sendState(reqId: nil)
        vm.selectWSDevice("b1")
        try await Task.sleep(for: .milliseconds(40))

        vm.savePreset(1)
        XCTAssertFalse(vm.presets[1].occupied, "Stale pre-recall state must not be cached in preset slot")
        try await wait("save write reached hub") { hub.heldWrites.count == 2 }

        hub.flushHeldWrites()
        try await wait("recalled brightness arrives") { vm.state.brightness == 200 && !vm.wsTransport.hasPendingWrite }
        vm.savePreset(2)
        XCTAssertTrue(vm.presets[2].occupied)
        XCTAssertEqual(vm.presets[2].brightness, 200)
        vm.disconnectWSHub()
    }

    @MainActor
    private func wait(_ what: String, until condition: () -> Bool) async throws {
        for _ in 0..<500 where !condition() {
            try await Task.sleep(for: .milliseconds(10))
        }
        guard condition() else { throw Timeout(waitingFor: what) }
    }

    private struct Timeout: Error { let waitingFor: String }
}

/// Stands in for a later `bulb sim-server`, with one bulb. It plays its newer mode until it is told
/// to play another one.
@MainActor
private final class NewerHub {
    let bulb = RustVirtualBulb(name: "Porch")
    var playsNewerMode = true
    var holdReplies = false
    private(set) var heldWrites: [(Data, UInt64?)] = []
    private(set) var received: [Data] = []
    private let json: String
    private let bytes: [UInt8]
    private let listener: NWListener
    private var connection: NWConnection?

    init(json: String, bytes: [UInt8]) throws {
        self.json = json
        self.bytes = bytes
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

    func sendState(reqId: UInt64? = nil) {
        guard var packet = try? bulb.readStateGatt() else { return }
        // The mode follows the version, power and brightness. The simulator's own is a solid color.
        if playsNewerMode { packet.replaceSubrange(3..<8, with: bytes) }
        let hex = BulbCoreBridge.dataToHex(packet)
        let reqField = reqId.map { #","req_id":\#($0)"# } ?? ""
        send(#"{"type":"gatt_notify","device_id":"b1","char":"state","hex":"\#(hex)"\#(reqField)}"#)
    }

    private struct Incoming: Decodable {
        let hex: String?
        let req_id: UInt64?
    }

    private func accept(_ connection: NWConnection) {
        self.connection = connection
        connection.start(queue: .main)
        receive(from: connection)
        guard let state = try? JSONEncoder().encode(bulb.state()),
              let telemetry = try? JSONEncoder().encode(bulb.telemetry()),
              var fields = try? JSONSerialization.jsonObject(with: state) as? [String: Any] else { return }
        fields["mode"] = try? JSONSerialization.jsonObject(with: Data(json.utf8))
        guard let newer = try? JSONSerialization.data(withJSONObject: fields) else { return }
        let device = #""state":\#(String(decoding: newer, as: UTF8.self)),"telemetry":\#(String(decoding: telemetry, as: UTF8.self))"#
        send(#"{"type":"devices","devices":[{"id":"b1","name":"Porch",\#(device)}]}"#)
    }

    private func send(_ text: String) {
        let context = NWConnection.ContentContext(
            identifier: "text", metadata: [NWProtocolWebSocket.Metadata(opcode: .text)]
        )
        connection?.send(content: Data(text.utf8), contentContext: context, completion: .idempotent)
    }

    func flushHeldWrites() {
        holdReplies = false
        let queued = heldWrites
        heldWrites.removeAll()
        for (packet, reqId) in queued {
            applyWrite(packet, reqId: reqId)
        }
    }

    private func applyWrite(_ packet: Data, reqId: UInt64?) {
        try? bulb.writeGatt(packet)
        // Opcodes that set a color, a pattern or a custom pattern.
        if [3, 4, 5].contains(packet[1]) { playsNewerMode = false }
        sendState(reqId: reqId)
    }

    private func receive(from connection: NWConnection) {
        connection.receiveMessage { [weak self] data, _, _, error in
            MainActor.assumeIsolated {
                guard let self, let data, error == nil else { return }
                if let message = try? JSONDecoder().decode(Incoming.self, from: data),
                   let packet = message.hex.flatMap(BulbCoreBridge.hexToData) {
                    self.received.append(packet)
                    if self.holdReplies {
                        self.heldWrites.append((packet, message.req_id))
                    } else {
                        self.applyWrite(packet, reqId: message.req_id)
                    }
                }
                self.receive(from: connection)
            }
        }
    }
}
