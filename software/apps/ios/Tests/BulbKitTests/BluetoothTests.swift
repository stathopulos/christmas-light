import Combine
import CoreBluetooth
import XCTest
@testable import BulbKit

/// The app, from its view model down, with a fake radio in place of the iPhone's.
@MainActor
final class BluetoothTests: XCTestCase {
    private var vm: BulbViewModel!
    private var radio: FakeBluetooth!
    private var mantel: FakeBulb!
    private var porch: FakeBulb!
    private var errors: [String] = []
    private var watching: AnyCancellable?

    override func setUp() async throws {
        vm = BulbViewModel(startBackgroundTick: false)
        radio = FakeBluetooth()
        mantel = FakeBulb("Mantel", rssi: -50)
        porch = FakeBulb("Porch", rssi: -70)
        radio.add(porch)
        radio.add(mantel)
        for line in ["color indigo", "brightness 40", "sim battery 3700"] { try mantel.change(line) }
        for line in ["pattern fire", "brightness 90"] { try porch.change(line) }
        errors = []
        watching = vm.$lastError.sink { [weak self] in if let error = $0 { self?.errors.append(error) } }
        useRadio()
    }

    override func tearDown() async throws {
        said()
        XCTAssertEqual(radio.misuse, [])
        for bulb in radio.bulbs { XCTAssertEqual(Array(bulb.before.keys), [], "These steps never happened") }
        vm.bleTransport.disconnect()
        watching = nil
    }

    // MARK: - Helpers

    private func useRadio(as state: CBManagerState = .poweredOn) {
        vm.bleTransport.makeCentral = { [radio] in radio!.start($0, as: state) }
    }

    private func until(_ message: String, file: StaticString = #filePath, line: UInt = #line, _ condition: () throws -> Bool) async throws {
        let deadline = Date().addingTimeInterval(10)
        while try !condition() {
            guard Date() < deadline else {
                XCTFail("\(message). The app shows \(vm.transportLabel), \(vm.bleStatus), \(vm.state), \(errors)", file: file, line: line)
                throw CancellationError()
            }
            try await Task.sleep(for: .milliseconds(2))
        }
    }

    /// Every message since the last call, so an unexpected one fails too.
    private func said(_ expected: String..., file: StaticString = #filePath, line: UInt = #line) {
        XCTAssertEqual(errors, expected, file: file, line: line)
        errors = []
        vm.lastError = nil
    }

    /// Everything on its way has landed. Something late could hide a mistake in the next step.
    private func settled(file: StaticString = #filePath, line: UInt = #line) async throws {
        var quiet = 0
        try await until("Bluetooth should come to rest", file: file, line: line) {
            quiet = radio.waitingEvents == 0 && radio.bulbs.allSatisfy(\.isIdle) ? quiet + 1 : 0
            return quiet > 2
        }
    }

    private func shows(_ bulb: FakeBulb, file: StaticString = #filePath, line: UInt = #line) async throws {
        try await until("The app should show what \(bulb.name ?? "") does", file: file, line: line) {
            try vm.transportLabel == "Bluetooth" && vm.readyForCommands
                && vm.activeDeviceId == bulb.identifier.uuidString
                && vm.state == bulb.bulb.state() && vm.telemetry == bulb.bulb.telemetry()
                && radio.waitingEvents == 0 && bulb.isIdle
        }
        XCTAssertEqual(vm.bleStatus, .connected, file: file, line: line)
    }

    private func find(_ count: Int = 2) async throws {
        vm.startBLEScan()
        try await until("The bulbs should be listed") { vm.bleDevices.count == count }
    }

    private func pick(_ bulb: FakeBulb) {
        vm.connectBLEDevice(bulb.identifier.uuidString)
    }

    private func connected(to bulb: FakeBulb, file: StaticString = #filePath, line: UInt = #line) async throws {
        pick(bulb)
        try await shows(bulb, file: file, line: line)
    }

    /// The bulb accepts one connection at a time. One left open by accident keeps everyone else out.
    private func isFree(_ bulb: FakeBulb, file: StaticString = #filePath, line: UInt = #line) async throws {
        try await settled(file: file, line: line)
        XCTAssertEqual(bulb.state, .disconnected, "\(bulb.name ?? "") is still connected", file: file, line: line)
    }

    private func showsNothing(of bulb: FakeBulb, file: StaticString = #filePath, line: UInt = #line) async throws {
        try await isFree(bulb, file: file, line: line)
        XCTAssertFalse(vm.readyForCommands, file: file, line: line)
        XCTAssertEqual(vm.transportLabel, "Disconnected", file: file, line: line)
        XCTAssertEqual(vm.bleStatus, .disconnected, file: file, line: line)
    }

    // MARK: - Finding, connecting and switching

    func testFindABulbAndFollowIt() async throws {
        try await find()
        XCTAssertEqual(vm.bleDevices.map(\.name), ["Mantel", "Porch"], "The nearest comes first")
        XCTAssertTrue(vm.isScanningBLE)
        try await connected(to: mantel)
        XCTAssertFalse(radio.isScanning, "Looking for more bulbs drains the battery")
        XCTAssertEqual(vm.state.name, "Mantel")
        XCTAssertEqual(vm.state.brightness, 40)
        XCTAssertEqual(porch.state, .disconnected)
        XCTAssertTrue(try mantel.bulb.telemetry().clockSynced, "The bulb needs the time for its schedule")

        // The bulb also changes by itself.
        try mantel.change("sim button")
        XCTAssertFalse(try mantel.bulb.state().power)
        try await shows(mantel)
        try mantel.change("pattern fire")
        try await shows(mantel)
        XCTAssertEqual(vm.activeBuiltinPattern, .fire)
    }

    func testChangeTheLight() async throws {
        try await find()
        try await connected(to: mantel)
        vm.togglePower()
        try await until("The bulb should turn off") { try !mantel.bulb.state().power }
        try await shows(mantel)
        vm.setSolidColor(vm.paletteSwatches[3])
        try await until("The bulb should change color") { try mantel.bulb.state().mode == .solid(color: vm.paletteSwatches[3]) }
        try await shows(mantel)
        XCTAssertTrue(vm.state.power)
    }

    func testSwitchBetweenBulbs() async throws {
        try await find()
        try await connected(to: mantel)
        try await connected(to: porch)
        XCTAssertEqual(vm.state.name, "Porch")
        try await isFree(mantel)
        vm.setBrightness(200)
        try await until("Porch should follow") { try porch.bulb.state().brightness == 200 }
        try await shows(porch)
        XCTAssertEqual(try mantel.bulb.state().brightness, 40)

        // A change that is still on its way must not reach the next bulb.
        let written = porch.hold("write")
        vm.togglePower()
        vm.setBrightness(10, debounced: false)
        try await settledExcept(porch)
        try await connected(to: mantel)
        written()
        try await isFree(porch)
        XCTAssertTrue(try mantel.bulb.state().power)
        XCTAssertEqual(try mantel.bulb.state().brightness, 40)

        vm.disconnectBLEDevice()
        XCTAssertEqual(vm.transportLabel, "Simulator")
        try await isFree(mantel)
    }

    /// `bulb` is held on purpose, but the app has asked for everything it is going to.
    private func settledExcept(_ bulb: FakeBulb) async throws {
        try await until("The bulb should be busy") { !bulb.isIdle && radio.waitingEvents == 0 }
        try await Task.sleep(for: .milliseconds(5))
    }

    // MARK: - Connections that fail

    func testConnectionThatFailsPartwayThenWorks() async throws {
        try await find()
        let error = NSError(domain: CBErrorDomain, code: 0, userInfo: [NSLocalizedDescriptionKey: "Unknown error."])
        for step in ["connect", "find service", "find characteristics"] {
            mantel.fail(step, error)
            pick(mantel)
            try await until("Failing to \(step) should be reported") { !errors.isEmpty }
            said("Unknown error.")
            try await isFree(mantel)
            XCTAssertEqual(vm.transportLabel, "Simulator")
            XCTAssertEqual(vm.bleStatus, .disconnected)
        }
        try await connected(to: mantel)
    }

    func testSomethingThatIsNotAWorkingBulb() async throws {
        try await find()
        for (part, message) in [
            ("service", "Primary Service"), ("command", "Command"), ("state", "State"), ("telemetry", "Telemetry"),
        ] {
            mantel.missing = [part]
            pick(mantel)
            try await until("A bulb without \(part) should be refused") { !errors.isEmpty }
            said("GATT characteristic missing: \(message)")
            try await isFree(mantel)
        }
        // The app doesn't use this one.
        mantel.missing = ["frame"]
        try await connected(to: mantel)
    }

    func testBulbThatDropsOutWhileConnecting() async throws {
        try await find()
        for step in ["find service", "find characteristics"] {
            mantel.before[step] = { [mantel] _ in mantel!.drop() }
            pick(mantel)
            try await until("Losing the bulb should be reported") { !errors.isEmpty }
            XCTAssertEqual(errors.count, 1)
            errors = []
            try await isFree(mantel)
            XCTAssertEqual(vm.transportLabel, "Simulator")
            XCTAssertEqual(vm.bleStatus, .disconnected)
        }
        // From here on the app has already moved on to the bulb.
        for step in ["subscribe state", "read state", "subscribe telemetry", "read telemetry", "write"] {
            mantel.before[step] = { [mantel] _ in mantel!.drop() }
            pick(mantel)
            try await until("The app should let go") { vm.transportLabel == "Disconnected" }
            try await showsNothing(of: mantel)
        }
        try await connected(to: mantel)
    }

    func testCatchUpAfterMissingTheFirstLook() async throws {
        try await find()
        mantel.fail("read state")
        try await connected(to: mantel)
        vm.disconnectBLEDevice()
        mantel.fail("read telemetry")
        try await connected(to: mantel)
    }

    // MARK: - Bulbs that drop out

    func testBulbThatDropsOutWhileIdleAndComesBack() async throws {
        try await find()
        try await connected(to: mantel)
        mantel.drop()
        try await until("The app should let go") { !vm.readyForCommands }
        try await showsNothing(of: mantel)
        try mantel.change("pattern aurora")
        try await connected(to: mantel)
        XCTAssertEqual(vm.activeBuiltinPattern, .aurora)
    }

    func testBulbThatDropsOutDuringACommand() async throws {
        try await find()
        for answers in [false, true] {
            mantel.answersLostWrites = answers
            try await connected(to: mantel)
            let before = mantel.accepted.count
            _ = mantel.hold("write")
            vm.setBrightness(250, debounced: false)
            vm.setSolidColor(vm.paletteSwatches[3])
            vm.togglePower()
            try await settledExcept(mantel)
            mantel.drop()
            try await until("The app should let go") { !vm.readyForCommands }
            try await showsNothing(of: mantel)
            try await connected(to: mantel)
            XCTAssertEqual(mantel.accepted.count, before + 1, "Only the clock should be sent")
            XCTAssertEqual(vm.state.brightness, 40)
        }
    }

    // MARK: - Bluetooth itself

    func testBluetoothThatIsOffOrNotAllowed() async throws {
        for (state, message) in [
            (CBManagerState.poweredOff, "Bluetooth is powered off"),
            (.unauthorized, "Bluetooth permission denied"),
            (.unsupported, "Bluetooth LE unsupported on this device"),
        ] {
            vm = BulbViewModel(startBackgroundTick: false)
            useRadio(as: state)
            vm.startBLEScan()
            // iOS asks for permission first.
            XCTAssertTrue(vm.isScanningBLE)
            try await until("The app should say why") { vm.bleStatus == .unavailable(message) }
            vm.startBLEScan()
            XCTAssertEqual(vm.bleStatus, .unavailable(message))
            radio.change(to: .poweredOn)
            try await until("Bluetooth is back") { vm.bleStatus == .disconnected }
            try await find()
        }
    }

    func testBluetoothTurnedOffWhileConnected() async throws {
        try await find()
        for step in ["idle", "write", "connect", "find service", "find characteristics", "read state"] {
            if step == "write" || step == "idle" { try await connected(to: mantel) }
            if step == "write" {
                _ = mantel.hold("write")
                vm.togglePower()
                try await settledExcept(mantel)
            } else if step != "idle" {
                mantel.before[step] = { [radio] _ in radio!.change(to: .poweredOff) }
                pick(mantel)
            }
            if step == "write" || step == "idle" { radio.change(to: .poweredOff) }
            try await until("The app should notice at \(step)") { vm.bleStatus == .unavailable("Bluetooth is powered off") }
            try await settled()
            XCTAssertFalse(vm.bleTransport.isConnected)
            if ["connect", "find service", "find characteristics"].contains(step) {
                said("Bluetooth unavailable: Bluetooth is powered off")
            } else {
                XCTAssertEqual(vm.transportLabel, "Disconnected")
            }
            pick(mantel)
            try await until("Connecting can't work") { !errors.isEmpty }
            said("Bluetooth unavailable: Bluetooth is powered off")
            radio.change(to: .poweredOn)
            try await until("Bluetooth is back") { vm.bleStatus == .disconnected }
            vm.selectSimDevice("sim-1")
        }
        try await connected(to: mantel)
        XCTAssertTrue(vm.state.power)
    }

    func testBluetoothThatRestarts() async throws {
        try await find()
        try await connected(to: mantel)
        radio.change(to: .resetting)
        try await until("The app should let go") { !vm.readyForCommands }
        try await settled()
        XCTAssertEqual(vm.transportLabel, "Disconnected")
        XCTAssertEqual(vm.bleStatus, .unavailable("Bluetooth is resetting"))
        XCTAssertEqual(vm.bleDevices, [], "iOS no longer knows these bulbs")
        radio.change(to: .poweredOn)
        try await until("Bluetooth is back") { vm.bleStatus == .disconnected }

        // A search goes on by itself.
        try await find()
        radio.change(to: .resetting)
        try await until("The list should be empty") { vm.bleDevices.isEmpty }
        XCTAssertTrue(vm.isScanningBLE)
        radio.change(to: .poweredOn)
        try await until("The bulbs should be found again") { vm.bleDevices.count == 2 }

        // So does a wait for the bulb, but with an error.
        _ = mantel.hold("find service")
        pick(mantel)
        try await settledExcept(mantel)
        radio.change(to: .resetting)
        try await until("The connection should fail") { !errors.isEmpty }
        said("Bluetooth unavailable: Bluetooth is resetting")
        radio.change(to: .poweredOn)
        try await until("Bluetooth is back") { vm.bleStatus == .disconnected }
        try await find()
        try await connected(to: mantel)
    }

    // MARK: - Changing one's mind

    func testChooseAnotherBulbWhileConnecting() async throws {
        try await find()
        for step in ["connect", "find service", "find characteristics", "read state"] {
            let resume = mantel.hold(step)
            pick(mantel)
            try await until("Mantel should be busy") { mantel.before.isEmpty }
            try await connected(to: porch)
            resume()
            try await isFree(mantel)
            try await shows(porch)
            vm.disconnectBLEDevice()
            try await isFree(porch)
        }
    }

    func testPickTheSameBulbAgainWhileConnecting() async throws {
        try await find()
        for hangUp in FakeBluetooth.HangUp.allCases {
            radio.hangUp = hangUp
            for step in ["connect", "find service", "find characteristics"] {
                _ = mantel.hold(step)
                pick(mantel)
                try await until("Mantel should be busy") { mantel.before.isEmpty }
                pick(mantel)
                // An answer from the first connection can still arrive.
                radio.later(after: .milliseconds(1)) { [self] in radio.delegate?.didDiscoverServices(mantel, error: nil) }
                try await shows(mantel)
                vm.disconnectBLEDevice()
                try await connected(to: mantel)
                vm.disconnectBLEDevice()
                try await isFree(mantel)
            }
            // It connects at the same moment.
            mantel.before["connect"] = { [self] proceed in
                proceed(nil)
                pick(mantel)
            }
            pick(mantel)
            try await until("Mantel should connect") { mantel.before.isEmpty }
            try await shows(mantel)

            // The connection still works normally after that.
            mantel.drop()
            try await until("The app should let go") { !vm.readyForCommands }
            try await showsNothing(of: mantel)
            vm.selectSimDevice("sim-1")
        }
    }

    func testCancelAConnection() async throws {
        try await find()
        for step in ["connect", "find service", "find characteristics"] {
            let resume = mantel.hold(step)
            pick(mantel)
            try await until("Mantel should be busy") { mantel.before.isEmpty }
            vm.cancelConnection()
            XCTAssertEqual(vm.bleStatus, .disconnected)
            resume()
            try await isFree(mantel)
            XCTAssertEqual(vm.transportLabel, "Simulator")
        }
        // The connection succeeds, and someone taps another bulb before the app gets to it.
        radio.afterEvent = { [self] in
            if vm.bleStatus == .connected { vm.selectSimDevice("sim-2") }
        }
        pick(mantel)
        try await until("Mantel should connect") { vm.activeDeviceId == "sim-2" }
        radio.afterEvent = {}
        try await isFree(mantel)
        XCTAssertEqual(vm.transportLabel, "Simulator")
    }

    func testPickABulbThatIsAlreadyConnected() async throws {
        try await find()
        try await connected(to: mantel)
        let before = mantel.accepted.count
        let written = mantel.hold("write")
        vm.togglePower()
        try await settledExcept(mantel)
        vm.selectSimDevice("sim-1")
        pick(mantel)
        try await until("The app should go back to it at once") { vm.transportLabel == "Bluetooth" }
        written()
        try await until("The change should still arrive") { try !mantel.bulb.state().power }
        try await shows(mantel)
        XCTAssertEqual(mantel.accepted.count, before + 1, "Nothing needs to be set up again")
    }

    func testBulbThatDropsOutDuringASearch() async throws {
        try await find()
        try await connected(to: mantel)
        for leave in [{ [self] in mantel.drop() }, { [self] in vm.disconnectBLEDevice() }] {
            vm.startBLEScan()
            leave()
            try await until("The app should let go") { !vm.bleTransport.isConnected }
            try await settled()
            XCTAssertTrue(vm.isScanningBLE && radio.isScanning, "The search should go on")
            vm.stopBLEScan()
            XCTAssertFalse(vm.isScanningBLE || radio.isScanning)
            try await connected(to: mantel)
        }
    }

    // MARK: - Commands that don't arrive

    func testCommandThatIsLost() async throws {
        try await find()
        try await connected(to: mantel)
        let error = NSError(domain: CBATTErrorDomain, code: 14, userInfo: [NSLocalizedDescriptionKey: "Unlikely error."])
        for change in [
            { [self] in vm.togglePower() },
            { [self] in vm.setSolidColor(vm.paletteSwatches[3]) },
            { [self] in vm.setBrightness(200) },
            { [self] in vm.setSleepTimer(minutes: 30) },
        ] {
            mantel.fail("write", error)
            change()
            try await until("A lost command should be reported") { !errors.isEmpty }
            said("Unlikely error.")
            try await shows(mantel)
        }
        // The next one still works.
        vm.togglePower()
        try await until("The bulb should turn off") { try !mantel.bulb.state().power }
        try await shows(mantel)
    }

    func testCommandThatIsLostBetweenOthers() async throws {
        try await find()
        try await connected(to: mantel)
        let first = mantel.hold("write")
        vm.setSolidColor(vm.paletteSwatches[3])
        vm.setPower(false)
        vm.setBrightness(77, debounced: false)
        try await settledExcept(mantel)
        mantel.fail("write")
        first()
        try await until("The last one should arrive") { try mantel.bulb.state().brightness == 77 }
        try await shows(mantel)
        XCTAssertTrue(vm.state.power, "The bulb never got the command to turn off")
        XCTAssertEqual(errors.count, 1)
        errors = []
    }

    func testCommandThatTheBulbRefuses() async throws {
        try await find()
        try await connected(to: mantel)
        try await vm.bleTransport.writeGattCommand(Data([1, 0xff]))
        try await until("A refused command should be reported") { !errors.isEmpty }
        said("The value is not allowed.")
        try await shows(mantel)
    }

    func testTextConsole() async throws {
        try await find()
        try await connected(to: mantel)
        var result = await vm.runTextCommand("brightness 50%")
        XCTAssertTrue(result.ok)
        XCTAssertEqual(try mantel.bulb.state().brightness, 128)
        try await shows(mantel)

        mantel.fail("write", NSError(domain: CBATTErrorDomain, code: 14, userInfo: [NSLocalizedDescriptionKey: "Unlikely error."]))
        result = await vm.runTextCommand("off")
        XCTAssertFalse(result.ok)
        XCTAssertEqual(result.message, "Unlikely error.")
        try await shows(mantel)

        mantel.before["write"] = { [mantel] _ in mantel!.drop() }
        result = await vm.runTextCommand("off")
        XCTAssertFalse(result.ok)
        try await showsNothing(of: mantel)
    }

    // MARK: - The layer above CoreBluetooth

    /// Nothing else tests this layer. iOS skips a callback with a misspelled name without a word.
    func testCallbacksHaveTheNamesThatIOSCalls() {
        for name in [
            "centralManagerDidUpdateState:",
            "centralManager:didDiscoverPeripheral:advertisementData:RSSI:",
            "centralManager:didConnectPeripheral:",
            "centralManager:didFailToConnectPeripheral:error:",
            "centralManager:didDisconnectPeripheral:error:",
            "peripheral:didDiscoverServices:",
            "peripheral:didDiscoverCharacteristicsForService:error:",
            "peripheral:didUpdateValueForCharacteristic:error:",
            "peripheral:didWriteValueForCharacteristic:error:",
        ] {
            XCTAssertTrue(SystemBluetoothCentral.instancesRespond(to: NSSelectorFromString(name)), name)
        }
    }
}
