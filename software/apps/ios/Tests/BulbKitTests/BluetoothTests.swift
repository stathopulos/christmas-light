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

    private func connectSmallMTU() async throws {
        mantel.periodicTelemetry = false
        mantel.maxWriteWithoutResponse = 20 // ATT MTU 23, even though CoreBluetooth offers longer writes.
        mantel.notificationLimit = 20
        try await find()
        pick(mantel)
        try await until("Initial reads complete") { vm.bleTransport.isConnected }
        try await settled()
    }

    func testIdleClippedTelemetryReleasesBulbAndAllowsReconnect() async throws {
        let link = vm.bleTransport
        var time = ContinuousClock.now
        link.now = { time }
        try await connectSmallMTU()
        let count = mantel.reads.count
        for seconds in [300, 299] {
            time += .seconds(seconds)
            mantel.reportTelemetry()
            try await settled()
        }
        XCTAssertEqual(Array(mantel.reads.dropFirst(count)), ["telemetry", "telemetry"])

        time += .seconds(1)
        mantel.reportTelemetry()
        try await isFree(mantel)
        XCTAssertEqual(mantel.reads.count, count + 2)
        XCTAssertTrue(vm.canReconnectBluetooth)
        said()

        vm.reconnectBluetooth()
        try await shows(mantel)
        let afterReconnect = mantel.reads.count
        mantel.reportTelemetry()
        try await settled()
        XCTAssertEqual(Array(mantel.reads.dropFirst(afterReconnect)), ["telemetry"])
    }

    func testIdleClippedTelemetryCountsCommandsAndExplicitReads() async throws {
        let link = vm.bleTransport
        var time = ContinuousClock.now
        link.now = { time }
        try await connectSmallMTU()
        func checkStillActive() async throws {
            try await settled()
            time += .seconds(599)
            mantel.reportTelemetry()
            try await settled()
            XCTAssertTrue(link.isConnected)
        }

        time += .seconds(599)
        try await link.writeGattCommand(Data([1, 2, 77]))
        try await checkStillActive()
        _ = try await link.readState()
        try await checkStillActive()
        _ = try await link.readTelemetry()
        try await checkStillActive()

        time += .seconds(1)
        mantel.reportTelemetry()
        try await isFree(mantel)
    }

    func testIdleTelemetryLeavesFullReportsAndUpdateReservationAlone() async throws {
        let link = vm.bleTransport
        var time = ContinuousClock.now
        link.now = { time }
        mantel.periodicTelemetry = false
        try await find()
        try await connected(to: mantel)
        time += .seconds(600)
        mantel.reportTelemetry()
        try await settled()
        XCTAssertTrue(link.isConnected)

        mantel.maxWriteWithoutResponse = 20
        mantel.notificationLimit = 20
        _ = try link.reserveUpdate(mantel.identifier.uuidString)
        defer { link.releaseUpdate() }
        let count = mantel.reads.count
        time += .seconds(600)
        mantel.reportTelemetry()
        try await settled()
        XCTAssertEqual(mantel.reads.count, count)
        XCTAssertTrue(link.isConnected)
    }

    func testClippedEchoesDuringClockSyncWaitForInitialRead() async throws {
        try await checkSetupEchoes(clockError: nil)
    }

    func testFailedClockSyncWaitsForInitialRead() async throws {
        try await checkSetupEchoes(clockError: CBATTError(.unlikelyError))
    }

    private func checkSetupEchoes(clockError: Error?) async throws {
        mantel.periodicTelemetry = false
        mantel.maxWriteWithoutResponse = 20
        mantel.notificationLimit = 20
        let deliver = mantel.hold("deliver telemetry")
        var acknowledge: ((Error?) -> Void)?
        mantel.before["write"] = { acknowledge = $0 }
        try await find()
        pick(mantel)
        try await until("Clock sync started") { acknowledge != nil }
        let reads = mantel.reads
        if clockError == nil {
            // State has arrived, telemetry hasn't. A clipped state echo used to queue recovery.
            try mantel.change("brightness 40")
            try await until("Echo delivered") { radio.waitingEvents == 0 }
            XCTAssertFalse(vm.bleTransport.hasPendingWrites)
        }
        acknowledge?(clockError)
        mantel.reportTelemetry()
        mantel.reportTelemetry()
        try await settled()
        XCTAssertEqual(mantel.reads, reads)
        XCTAssertEqual(vm.bleStatus, .connecting)
        deliver()
        try await settled()
        XCTAssertTrue(vm.readyForCommands)
        XCTAssertEqual(vm.state.name, "Mantel")
        XCTAssertEqual(vm.telemetry.batteryMv, 3700)
    }

    func testDisconnectBeforeActivationKeepsDisplayedBulb() async throws {
        try await find()
        try await connected(to: mantel)
        let displayed = vm.state
        let telemetry = vm.telemetry
        let link = vm.bleTransport
        link.disconnect()
        try await isFree(mantel)
        let previous = link.onStatusChanged
        defer { link.onStatusChanged = previous }
        var released = false
        link.onStatusChanged = { [weak link] status in
            previous?(status)
            // Setup has finished, but connectRemote has not resumed on the main actor.
            if status == .connected {
                released = true
                link?.disconnect()
            }
        }
        vm.reconnectBluetooth()
        try await until("Link was lost before activation") { released && vm.canReconnectBluetooth }
        try await isFree(mantel)
        XCTAssertEqual(vm.state, displayed)
        XCTAssertEqual(vm.telemetry, telemetry)
    }

    func testClockTimeoutBeforeReactivationKeepsDisplayedStateAndError() async throws {
        try await find()
        try await connected(to: mantel)
        let prior = vm.state
        let priorTelemetry = vm.telemetry
        let link = vm.bleTransport
        link.disconnect()
        try await isFree(mantel)
        let previous = link.onStatusChanged
        defer { link.onStatusChanged = previous }
        var timedOut = false
        link.onStatusChanged = { [weak link] status in
            previous?(status)
            if status == .connected {
                // Deliver the timeout at the setup/activation boundary without a timing race.
                timedOut = true
                link?.onWriteFailed?(BulbTransportError.commandTimedOut)
                link?.disconnect()
            }
        }
        vm.reconnectBluetooth()
        try await until("Connected session timed out before activation") { timedOut && vm.canReconnectBluetooth }
        try await isFree(mantel)
        XCTAssertEqual(vm.state, prior)
        XCTAssertEqual(vm.telemetry, priorTelemetry)
        XCTAssertEqual(vm.lastError, BulbTransportError.commandTimedOut.localizedDescription)
        said(BulbTransportError.commandTimedOut.localizedDescription)
    }

    func testDisconnectBeforeImmediateDispatchKeepsDisplayedBulb() async throws {
        try await find()
        try await connected(to: mantel)
        let accepted = mantel.accepted
        vm.identify()
        let displayed = vm.state
        let telemetry = vm.telemetry
        vm.bleTransport.disconnect()
        try await isFree(mantel)
        XCTAssertTrue(vm.canReconnectBluetooth)
        XCTAssertEqual(vm.state, displayed)
        XCTAssertEqual(vm.telemetry, telemetry)
        XCTAssertEqual(mantel.accepted, accepted)
    }

    func testOversizedWriteDuringUnknownRecallKeepsPresetUnknown() async throws {
        try mantel.change("preset save 1")
        try mantel.change("brightness 85")
        try await connectSmallMTU()
        let release = mantel.hold("write")
        await vm.sendCommandNow(.recallPreset(slot: 0))
        await vm.sendCommandNow(.setName(name: "123456789012345678"))
        said(BulbTransportError.commandTooLarge(size: 21, limit: 20).localizedDescription)
        XCTAssertEqual(vm.state.name, "Mantel")
        vm.savePreset(1)
        XCTAssertFalse(vm.presets[1].occupied)
        release()
        try await settled()
        XCTAssertEqual(vm.state.brightness, 40)
        XCTAssertFalse(vm.presets[1].occupied)
    }

    func testClippedSetupEchoesDoNotConsumeReadRetries() async throws {
        mantel.periodicTelemetry = false
        mantel.maxWriteWithoutResponse = 20
        mantel.notificationLimit = 20
        var release: (() -> Void)?
        mantel.before["read telemetry"] = { [mantel] proceed in
            release = mantel!.hold("read telemetry")
            proceed(CBATTError(.unlikelyError))
        }
        mantel.fail("write")
        try await find()
        pick(mantel)
        try await until("Retry started") { release != nil && mantel.before.isEmpty }
        let reads = mantel.reads
        mantel.reportTelemetry()
        mantel.reportTelemetry()
        try await until("Clipped echoes delivered") { radio.waitingEvents == 0 }
        XCTAssertEqual(mantel.reads, reads)
        XCTAssertEqual(vm.bleStatus, .connecting)
        release?()
        try await shows(mantel)
    }

    func testSmallMTUSnapshotsAndQueuedWrites() async throws {
        try await connectSmallMTU()
        let link = vm.bleTransport
        try mantel.change("brightness 81")
        try mantel.change("sim battery 3900")
        try await settled()
        XCTAssertEqual(link.cachedState()?.brightness, 81)
        XCTAssertEqual(link.cachedTelemetry()?.batteryMv, 3900)

        let count = mantel.reads.count
        let release = mantel.hold("write")
        try await link.writeGattCommand(Data([1, 2, 100]))
        try await link.writeGattCommand(Data([1, 2, 101]))
        try mantel.change("brightness 33")
        try await isBusy(mantel)
        XCTAssertEqual(link.cachedState()?.brightness, 81)
        release()
        try await settled()
        XCTAssertEqual(link.cachedState()?.brightness, 101)
        // The final write's clipped echoes overtake the first pair of reads. Only one
        // follow-up per characteristic is needed, regardless of the queued drag steps.
        XCTAssertEqual(Array(mantel.reads.dropFirst(count)), ["state", "telemetry", "state", "telemetry"])
        XCTAssertFalse(link.hasPendingWrites)
    }

    func testSmallMTURefreshesAfterClipsOvertakeLongReads() async throws {
        try await connectSmallMTU()
        let state = mantel.hold("deliver state")
        let telemetry = mantel.hold("deliver telemetry")
        let start = mantel.reads.count
        try mantel.change("brightness 81")
        try await until("Both snapshots captured") { mantel.before.isEmpty }
        try mantel.change("brightness 90")
        try mantel.change("sim battery 3900")
        try await settled()
        XCTAssertEqual(mantel.reads.count - start, 2)
        state()
        telemetry()
        try await settled()
        XCTAssertEqual(vm.state.brightness, 90)
        XCTAssertEqual(vm.telemetry.batteryMv, 3900)
        XCTAssertEqual(mantel.reads.dropFirst(start).sorted(), ["state", "state", "telemetry", "telemetry"])
        XCTAssertFalse(vm.bleTransport.hasPendingWrites)
    }

    func testSmallMTURefusesOversizedCommand() async throws {
        try await connectSmallMTU()
        let link = vm.bleTransport
        let accepted = mantel.accepted
        XCTAssertThrowsError(try link.enqueueCommand(Data(count: 21), tag: nil, expectsState: true)) {
            XCTAssertTrue($0.localizedDescription.contains("20"))
        }
        XCTAssertFalse(link.hasPendingWrites)
        try await settled()
        let name = "123456789012345678"
        let result = await link.execTextCommand("name " + name, currentState: vm.state)
        XCTAssertFalse(result.ok)
        XCTAssertTrue(result.message.contains("20"))
        await vm.sendCommandNow(.setName(name: name))
        said(result.message)
        XCTAssertEqual(vm.state.name, "Mantel")
        XCTAssertEqual(mantel.accepted, accepted)

        let fitting = String(name.dropLast())
        await vm.sendCommandNow(.setName(name: fitting))
        try await settled()
        XCTAssertEqual(mantel.accepted.last?.count, 20)
        XCTAssertEqual(link.cachedState()?.name, fitting)
    }

    func testConsoleCommandThatDoesNotFitChangesNothing() async throws {
        try await connectSmallMTU()
        vm.selectedTab = .custom
        vm.paintLeds[0] = Rgbw(r: 255, g: 0, b: 0, w: 0)
        let (tab, leds) = (vm.selectedTab, vm.paintLeds)

        vm.setSolidColor(.coolWhite, debounced: true)
        let tooLong = try await type("custom paint static all:blue")
        XCTAssertFalse(tooLong.ok)
        try await until("The edit before it should still be sent") { try mantel.bulb.state().mode == .solid(color: .coolWhite) }
        try await settled()
        let accepted = mantel.accepted

        // The save belongs to the drawing before it, which doesn't fit either.
        vm.applyCustomPaint(debounced: true)
        let save = try await type("preset save 1")
        XCTAssertFalse(save.ok)
        XCTAssertEqual(mantel.accepted, accepted)
        XCTAssertEqual(vm.selectedTab, tab)
        XCTAssertEqual(vm.paintLeds, leds)

        _ = try await type("preset save 1")
        XCTAssertEqual(vm.presets[0].mode, .solid(color: .coolWhite), "The app still knows what the bulb saves")
        try await shows(mantel)
    }

    func testSmallMTUClippedReadIsBounded() async throws {
        try await connectSmallMTU()
        let link = vm.bleTransport
        link.initialReadTimeout = .milliseconds(100)
        mantel.readLimit = 20
        let count = mantel.reads.count
        try await link.writeGattCommand(Data([1, 2, 77]))
        try await settled()
        try mantel.change("brightness 85")
        try await until("Clipped reads time out") { !link.isConnected }
        XCTAssertEqual(Array(mantel.reads.dropFirst(count)), ["state", "telemetry"])
        XCTAssertFalse(link.hasPendingWrites)
    }

    func testSmallMTUInvalidatedReadCannotRefreshNewService() async throws {
        try await connectSmallMTU()
        let old = try XCTUnwrap(mantel.services?.first?.characteristics?.first {
            $0.uuid == CBUUID(string: BulbCoreBridge.stateUUID)
        } as? CBMutableCharacteristic)
        let stale = try mantel.bulb.readStateGatt()
        let release = mantel.hold("read state")
        try mantel.change("brightness 85")
        try await until("Waiting for readback") { mantel.before.isEmpty }
        mantel.invalidateLampService()
        try await shows(mantel)
        release()
        let count = mantel.reads.count
        for data in [stale, stale.prefix(20)] {
            old.value = data
            radio.delegate?.didUpdateValue(mantel, for: old, error: nil)
        }
        XCTAssertEqual(mantel.reads.count, count)
        XCTAssertEqual(vm.bleTransport.cachedState()?.brightness, 85)
    }

    func testCleanDiagnosticsAppearOnlyAfterTheNewFeatureIsRead() async throws {
        try await find()
        try await connected(to: mantel)
        XCTAssertNil(vm.diagnostics)
        XCTAssertTrue(vm.bleTransport.supportsFirmwareUpdate)
        let id = vm.activeDeviceId
        vm.disconnectBLEDevice()
        try await isFree(mantel)

        // The same peripheral now advertises a table containing Diagnostics.
        mantel.diagnostics = Data([1, 0, 0])
        try await connected(to: mantel)
        XCTAssertEqual(vm.activeDeviceId, id)
        XCTAssertEqual(vm.diagnostics, BulbDiagnostics(recovery: false, token: nil, record: nil))
        XCTAssertFalse(vm.hasNewCrash)
        let old = try XCTUnwrap(mantel.services?.first?.characteristics?.first {
            $0.uuid == CBUUID(string: BulbCoreBridge.diagnosticsUUID)
        } as? CBMutableCharacteristic)

        // A clean value for an invalidated table cannot establish support now.
        mantel.diagnostics = nil
        mantel.invalidateLampService()
        try await shows(mantel)
        old.value = Data([1, 0, 0])
        radio.delegate?.didUpdateValue(mantel, for: old, error: nil)
        XCTAssertNil(vm.diagnostics)
        XCTAssertFalse(vm.hasNewCrash)
        XCTAssertTrue(vm.readyForCommands)
    }

    func testServiceChangeDropsCommandsAndRefreshesFeaturesOnSameBulb() async throws {
        mantel.missing = ["update"]
        mantel.diagnostics = Data([1, 1, 0])
        try await find()
        try await connected(to: mantel)
        let link = vm.bleTransport
        XCTAssertFalse(link.supportsFirmwareUpdate)
        XCTAssertNotNil(vm.diagnostics)
        let old = try XCTUnwrap(mantel.services?.first)
        let accepted = mantel.accepted
        let finish = mantel.hold("write")
        var result: TextResult?
        Task { result = await link.execTextCommand("color warm", currentState: vm.state) }
        try await until("Text write started") { self.mantel.before.isEmpty }
        try link.enqueueCommand(Data([1, 2, 77]), tag: nil, expectsState: true)
        radio.delegate?.didModifyServices(mantel, invalidatedServices: [CBMutableService(type: CBUUID(string: "180F"), primary: true)])
        XCTAssertTrue(link.hasPendingWrites)
        XCTAssertTrue(vm.readyForCommands)

        mantel.missing = []
        mantel.diagnostics = nil
        let resume = mantel.hold("find characteristics")
        mantel.invalidateLampService()
        try await until("Rediscovery started and text command failed") { self.mantel.before.isEmpty && result != nil }
        XCTAssertEqual(result?.ok, false)
        XCTAssertFalse(link.hasPendingWrites)
        XCTAssertFalse(vm.readyForCommands)
        XCTAssertNil(vm.diagnostics)
        XCTAssertThrowsError(try link.enqueueCommand(Data(), tag: nil, expectsState: true))
        finish()
        radio.delegate?.didDiscoverCharacteristics(mantel, for: old, error: FakeBulb.lost)
        try mantel.change("brightness 82")
        resume()
        try await shows(mantel)
        radio.delegate?.didModifyServices(mantel, invalidatedServices: [old])
        XCTAssertTrue(link.supportsFirmwareUpdate)
        XCTAssertNil(vm.diagnostics)
        XCTAssertEqual(mantel.accepted, accepted)
        XCTAssertTrue(porch.accepted.isEmpty)
        vm.setBrightness(62)
        try await shows(mantel)
        XCTAssertEqual(mantel.accepted.count, accepted.count + 1)
    }

    func testLateAcknowledgementCannotCompleteWriteAfterRediscovery() async throws {
        try await find()
        try await connected(to: mantel)
        let link = vm.bleTransport
        let late = mantel.hold("acknowledge write")
        try link.enqueueCommand(Data([1, 2, 75]), tag: nil, expectsState: false)
        try await until("Old command applied") { mantel.before.isEmpty }
        mantel.invalidateLampService()
        try await shows(mantel)

        let finish = mantel.hold("write")
        try link.enqueueCommand(Data([1, 2, 76]), tag: nil, expectsState: false)
        try await until("New command in flight") { mantel.before.isEmpty }
        late()
        try await until("Old acknowledgement delivered") { radio.waitingEvents == 0 }
        XCTAssertTrue(link.hasPendingWrites)
        finish()
        try await shows(mantel)
        XCTAssertFalse(link.hasPendingWrites)
    }

    func testServiceChangeDuringSetupKeepsOriginalConnect() async throws {
        try await find()
        let finish = mantel.hold("read state")
        pick(mantel)
        try await until("Reading initial state") { self.mantel.before.isEmpty }
        mantel.invalidateLampService()
        try await shows(mantel)
        finish()
        // The clock write queued behind the stalled read was lost too.
        XCTAssertTrue(mantel.accepted.isEmpty)
    }

    func testStalledRediscoveryTimesOutAndCannotDisplaceNewSelection() async throws {
        try await find()
        try await connected(to: mantel)
        vm.bleTransport.initialReadTimeout = .milliseconds(100)
        let finish = mantel.hold("find service")
        mantel.invalidateLampService()
        try await until("Stalled rediscovery should release the bulb") { self.vm.canReconnectBluetooth }
        finish()
        try await isFree(mantel)
        try await connected(to: mantel)

        let resume = mantel.hold("find characteristics")
        mantel.invalidateLampService()
        try await until("Rediscovery started") { self.mantel.before.isEmpty }
        try await connected(to: porch)
        resume()
        try await isFree(mantel)
        try await shows(porch)
    }

    func testServiceChangeDuringUpdateFailsRequestAndLeavesReconnectToSender() async throws {
        try await find()
        try await connected(to: mantel)
        let link = vm.bleTransport
        let id = vm.activeDeviceId
        _ = try link.reserveUpdate(id)
        let finish = mantel.hold("write update")
        let pending = Task { try await link.updateRequest(Data([1]), until: .now + .seconds(2)) }
        try await until("Update write started") { self.mantel.before.isEmpty }
        mantel.invalidateLampService()
        do {
            _ = try await pending.value
            XCTFail("Invalidated write succeeded")
        } catch { XCTAssertEqual(error as? BulbTransportError, .notConnected) }
        finish()
        try await isFree(mantel)
        XCTAssertFalse(link.supportsFirmwareUpdate)
        mantel.updateStatus = Data([3])
        try await link.reconnectUpdate()
        let reply = try await link.updateRequest(nil)
        XCTAssertEqual(reply, mantel.updateStatus)
        XCTAssertEqual(link.activeDeviceId, id)
        XCTAssertTrue(mantel.updateWrites.isEmpty)
        XCTAssertTrue(porch.accepted.isEmpty)
        link.releaseUpdate()
    }

    func testInvalidFirmwareClearsPasswordAndAllowsRetryWithoutWriting() async throws {
        try await find()
        try await connected(to: mantel)
        let update = FirmwareUpdate()
        var password = "fixture"
        let file = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try Data("invalid firmware".utf8).write(to: file)
        defer { try? FileManager.default.removeItem(at: file) }
        update.start(vm.bleTransport, id: vm.activeDeviceId, image: file, key: file, password: &password)
        XCTAssertTrue(password.isEmpty)
        try await until("Sender should reject invalid app.bin") { !update.running }
        XCTAssertTrue(update.status.contains("app.bin"), update.status)
        XCTAssertFalse(update.status.contains("fixture"))
        XCTAssertTrue(mantel.updateWrites.isEmpty)
        try await shows(mantel)
    }

    func testUpdateReservesRadioAndRediscoversSameBulb() async throws {
        try await find()
        try await connected(to: mantel)
        let link = vm.bleTransport
        let id = mantel.identifier.uuidString
        XCTAssertEqual(try link.reserveUpdate(id).limit, 128)
        XCTAssertThrowsError(try link.enqueueCommand(Data(), tag: nil, expectsState: false))
        mantel.fail("write update")
        do {
            _ = try await link.updateRequest(Data([1]))
            XCTFail("An ATT refusal must reach the sender")
        } catch { XCTAssertTrue(error is CBATTError) }
        _ = try await link.updateRequest(Data([2]))
        XCTAssertEqual(mantel.updateWrites, [Data([2])])
        link.disconnect()
        try await settled()
        mantel.updateStatus = Data([3])
        try await link.reconnectUpdate()
        XCTAssertEqual(link.activeDeviceId, id)
        let status = try await link.updateRequest(nil)
        XCTAssertEqual(status, mantel.updateStatus)
        XCTAssertTrue(porch.updateWrites.isEmpty)
        link.releaseUpdate()
        try await isFree(mantel)
    }

    func testUpdateCancellationAndPendingControls() async throws {
        try await find()
        try await connected(to: mantel)
        let link = vm.bleTransport
        let id = mantel.identifier.uuidString
        let release = mantel.hold("write")
        vm.setBrightness(77)
        try await isBusy(mantel)
        XCTAssertThrowsError(try link.reserveUpdate(id))
        release()
        try await shows(mantel)
        _ = try link.reserveUpdate(id)
        let finish = mantel.hold("read update")
        let pending = Task { try await link.updateRequest(nil) }
        try await until("Update read started") { self.mantel.before.isEmpty }
        link.releaseUpdate()
        do {
            _ = try await pending.value
            XCTFail("Cancelled read succeeded")
        } catch { XCTAssertTrue(error is CancellationError) }
        finish()
        try await isFree(mantel)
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

    /// `bulb` is stuck on purpose, and the app has asked for everything that it is going to.
    private func isBusy(_ bulb: FakeBulb) async throws {
        try await until("The bulb should be busy") { !bulb.isIdle && radio.waitingEvents == 0 }
        try await Task.sleep(for: .milliseconds(5))
    }

    /// The app shows what `bulb` really does, and nothing is on its way that could change that.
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

    /// Types into the text console.
    private func type(_ line: String, file: StaticString = #filePath, at: UInt = #line) async throws -> TextResult {
        var result: TextResult?
        Task { result = await vm.runTextCommand(line) }
        try await until("The console should answer", file: file, line: at) { result != nil }
        return result!
    }

    // MARK: - Finding, connecting and switching

    func testFindABulbAndFollowIt() async throws {
        try await find()
        XCTAssertEqual(vm.bleDevices.map(\.name), ["Mantel", "Porch"], "The nearest comes first")
        XCTAssertTrue(vm.isScanningBLE)
        let clock = mantel.hold("write")
        pick(mantel)
        try await until("The first look shouldn't wait for the clock") { vm.state.brightness == 40 && vm.telemetry.batteryMv == 3700 }
        clock()
        try await shows(mantel)
        XCTAssertFalse(radio.isScanning, "Looking for more bulbs drains the battery")
        XCTAssertEqual(vm.state.name, "Mantel")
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
        try await isBusy(porch)
        try await connected(to: mantel)
        written()
        try await isFree(porch)
        XCTAssertTrue(try mantel.bulb.state().power)
        XCTAssertEqual(try mantel.bulb.state().brightness, 40)

        vm.disconnectBLEDevice()
        XCTAssertEqual(vm.transportLabel, "Simulator")
        try await isFree(mantel)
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
        for step in ["find service", "find characteristics", "subscribe state", "read state", "subscribe telemetry", "read telemetry"] {
            mantel.before[step] = { [mantel] _ in mantel!.drop() }
            pick(mantel)
            try await until("Losing the bulb at \(step) should be reported") { !errors.isEmpty }
            XCTAssertEqual(errors.count, 1)
            errors = []
            try await isFree(mantel)
            XCTAssertEqual(vm.transportLabel, "Simulator")
            XCTAssertEqual(vm.bleStatus, .disconnected)
        }
        // Once subscriptions and initial reads finish, the app has moved on to the bulb.
        mantel.before["write"] = { [mantel] _ in mantel!.drop() }
        pick(mantel)
        try await until("The app should let go") { mantel.before.isEmpty && vm.transportLabel == "Disconnected" }
        try await showsNothing(of: mantel)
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

    func testCrashAcknowledgementSurvivesReconnectAndRelaunch() async throws {
        let suite = UUID().uuidString
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        vm = BulbViewModel(startBackgroundTick: false, defaults: defaults)
        useRadio()
        var packet = Data([1, 0, 1, 3, 1]) + Data(repeating: 0, count: 48)
        mantel.diagnostics = packet
        try porch.change("name Mantel")
        porch.diagnostics = packet
        try await find()
        try await connected(to: mantel)
        XCTAssertTrue(vm.hasNewCrash)
        XCTAssertEqual(vm.diagnostics?.recovery, false)
        XCTAssertTrue(defaults.persistentDomain(forName: suite)?.isEmpty ?? true)
        let id = vm.activeDeviceId
        let token = try XCTUnwrap(vm.diagnostics?.token)
        vm.reportShown(deviceId: id, token: token)
        XCTAssertFalse(vm.hasNewCrash)
        XCTAssertEqual(defaults.persistentDomain(forName: suite) as? [String: String], ["lastViewedCrash." + id: token])

        mantel.drop()
        try await until("Disconnect") { vm.canReconnectBluetooth }
        XCTAssertNil(vm.diagnostics)
        packet[1] = 1
        mantel.diagnostics = packet + Data([255])
        vm.reconnectBluetooth()
        try await shows(mantel)
        XCTAssertTrue(vm.diagnostics?.recovery == true)
        XCTAssertFalse(vm.hasNewCrash)
        vm.selectSimDevice("sim-1")
        XCTAssertNil(vm.diagnostics)
        try await connected(to: porch)
        vm.reportShown(deviceId: id, token: token)
        XCTAssertTrue(vm.hasNewCrash)

        vm.disconnectBLEDevice()
        try await settled()
        vm = BulbViewModel(startBackgroundTick: false, defaults: defaults)
        useRadio()
        try await find()
        try await connected(to: mantel)
        XCTAssertFalse(vm.hasNewCrash)
        XCTAssertNotNil(vm.diagnostics?.record)
        packet[4] = 2
        mantel.diagnostics = packet
        _ = try await vm.bleTransport.readState()
        try await settled()
        XCTAssertTrue(vm.hasNewCrash)
        vm.reportShown(deviceId: id, token: token)
        XCTAssertTrue(vm.hasNewCrash)
    }

    func testOptionalDiagnosticsAndRecoveryWithoutRecord() async throws {
        let packet = Data([1, 0, 1, 1]) + Data(repeating: 0, count: 49)
        try await find()
        try await connected(to: mantel)
        XCTAssertNil(vm.diagnostics)
        vm.disconnectBLEDevice()
        mantel.diagnostics = packet
        try await connected(to: mantel)
        let token = try XCTUnwrap(vm.diagnostics?.token)
        vm.reportShown(deviceId: vm.activeDeviceId, token: token)
        mantel.fail("read diagnostics")
        for bytes in [packet, Data([2, 0, 0]), packet.dropLast()] {
            mantel.diagnostics = bytes
            _ = try await vm.bleTransport.readState()
            try await settled()
            XCTAssertNil(vm.diagnostics)
            XCTAssertTrue(vm.readyForCommands)
        }
        mantel.diagnostics = packet + Data([123])
        _ = try await vm.bleTransport.readState()
        try await settled()
        XCTAssertEqual(vm.diagnostics?.token, token)
        XCTAssertFalse(vm.hasNewCrash)
        mantel.diagnostics = Data([1, 1, 0])
        _ = try await vm.bleTransport.readState()
        try await settled()
        XCTAssertEqual(vm.diagnostics, BulbDiagnostics(recovery: true, token: nil, record: nil))
        mantel.diagnostics = packet
        _ = try await vm.bleTransport.readState()
        try await settled()
        XCTAssertTrue(vm.hasNewCrash)
    }

    // MARK: - Bulbs that drop out

    func testBluetoothEditsStopAtSessionBoundaries() async throws {
        try await find()
        try await connected(to: mantel)
        let prior = vm.state
        let accepted = mantel.accepted.count
        vm.debounceNanoseconds = 60_000_000_000
        vm.setBrightness(111)
        XCTAssertEqual(vm.state.brightness, 111)
        let resume = mantel.hold("find characteristics")
        mantel.invalidateLampService()
        try await until("Rediscovery is waiting") { self.mantel.before.isEmpty }
        XCTAssertFalse(vm.readyForCommands)
        XCTAssertEqual(vm.state, prior, "Discard the unsent slider preview during rediscovery")
        vm.setBrightness(112, debounced: false)
        XCTAssertEqual(vm.state, prior, "A sheet closing during rediscovery cannot issue a command")
        resume()
        try await shows(mantel)
        XCTAssertEqual(mantel.accepted.count, accepted)

        vm.setBrightness(113)
        XCTAssertEqual(vm.state.brightness, 113)
        mantel.drop()
        try await until("Disconnected") { vm.canReconnectBluetooth }
        XCTAssertEqual(vm.state, prior)
        await vm.sendCommandNow(.setBrightness(brightness: 114))
        XCTAssertEqual(vm.state, prior)
        vm.reconnectBluetooth()
        try await shows(mantel)
        XCTAssertEqual(mantel.accepted.count, accepted + 1, "Only the clock is sent after reconnect")
        vm.setBrightness(115, debounced: false)
        try await shows(mantel)
        XCTAssertEqual(vm.state.brightness, 115)
    }

    func testDiscoveryTimeoutStartsOnlyAfterLinkAndAllowsRetry() async throws {
        try await find()
        vm.bleTransport.initialReadTimeout = .milliseconds(100)
        for step in ["find service", "find characteristics"] {
            let wake = mantel.hold("connect")
            let finish = mantel.hold(step)
            pick(mantel)
            try await until("Waiting for wake") { mantel.before["connect"] == nil }
            try await Task.sleep(for: .milliseconds(150))
            XCTAssertTrue(vm.bleTransport.waitingForPeripheral)
            said()
            wake()
            try await until("Discovery started") { mantel.before.isEmpty }
            try await until("Setup timed out") { !errors.isEmpty }
            said(BulbTransportError.setupTimedOut.localizedDescription)
            try await isFree(mantel)
            finish()
        }
        try await connected(to: mantel)
    }

    func testLostAcknowledgementDiscardsPreviewsAndQueueAndIgnoresLateReply() async throws {
        try await find()
        try await connected(to: mantel)
        let link = vm.bleTransport
        let prior = vm.state
        let count = mantel.accepted.count
        link.commandTimeout = .milliseconds(150)
        let late = mantel.hold("acknowledge write")
        var first: TextResult?
        Task { first = await vm.runTextCommand("sleep fade 45s") }
        try await until("Bulb applied command") { mantel.before.isEmpty }
        XCTAssertNotEqual(vm.state, prior)
        await vm.sendCommandNow(.setBrightness(brightness: 111))
        vm.debounceNanoseconds = 60_000_000_000
        vm.setBrightness(112)
        XCTAssertEqual(vm.state.brightness, 112)
        let queued = await vm.runTextCommand("color warm")
        XCTAssertFalse(queued.ok)
        XCTAssertEqual(queued.message, BulbTransportError.commandDiscarded.localizedDescription)
        try await until("Both console calls finished") { first != nil && vm.canReconnectBluetooth }
        XCTAssertEqual(first?.ok, false)
        XCTAssertTrue(first?.message.contains("may have reached the bulb") == true)
        said(BulbTransportError.commandTimedOut.localizedDescription)
        XCTAssertEqual(vm.state, prior)
        XCTAssertFalse(link.hasPendingWrites)
        try await isFree(mantel)
        XCTAssertEqual(mantel.accepted.count, count + 1)

        link.commandTimeout = .seconds(5)
        vm.reconnectBluetooth()
        try await shows(mantel)
        XCTAssertEqual(mantel.accepted.count, count + 2, "Only the clock should be sent on reconnect")
        XCTAssertNotEqual(vm.state, prior)
        let finish = mantel.hold("write")
        // No state echo is required here, so an old reply would immediately clear the queue.
        try link.enqueueCommand(Data([1, 2, prior.brightness]), tag: nil, expectsState: false)
        try await until("New write in flight") { mantel.before.isEmpty }
        late()
        try await until("Old acknowledgement delivered") { radio.waitingEvents == 0 }
        XCTAssertTrue(link.hasPendingWrites)
        finish()
        try await shows(mantel)
        XCTAssertFalse(link.hasPendingWrites)
        XCTAssertEqual(mantel.accepted.count, count + 3)
    }

    func testSecondControlGetsItsOwnDeadlineAndKeepsFirstConfirmedEdit() async throws {
        try await find()
        try await connected(to: mantel)
        let link = vm.bleTransport
        let finish = mantel.hold("write")
        await vm.sendCommandNow(.setBrightness(brightness: 101))
        try await until("First control in flight") { mantel.before.isEmpty }
        link.commandTimeout = .milliseconds(100)
        let lost = mantel.hold("write")
        await vm.sendCommandNow(.setBrightness(brightness: 102))
        finish()
        try await until("Second control timed out") { vm.canReconnectBluetooth }
        said(BulbTransportError.commandTimedOut.localizedDescription)
        XCTAssertEqual(vm.state.brightness, 101)
        XCTAssertFalse(link.hasPendingWrites)
        try await isFree(mantel)
        lost()
    }

    func testClockSyncTimeoutReleasesQueuedControls() async throws {
        try await find()
        vm.bleTransport.commandTimeout = .milliseconds(150)
        let finish = mantel.hold("write")
        pick(mantel)
        try await until("Clock pending after setup") { mantel.before.isEmpty && vm.readyForCommands }
        let prior = vm.state
        await vm.sendCommandNow(.setBrightness(brightness: 111))
        try await until("Clock timeout") { vm.canReconnectBluetooth }
        said(BulbTransportError.commandTimedOut.localizedDescription)
        XCTAssertEqual(vm.state, prior)
        try await isFree(mantel)
        finish()
        XCTAssertTrue(mantel.accepted.isEmpty)
    }

    func testCancelWhileWaitingForSleepingBulbAndRetry() async throws {
        try await find()
        try await connected(to: mantel)
        mantel.drop()
        try await until("Ready to reconnect") { vm.canReconnectBluetooth }
        let scans = radio.scanCount
        let lateConnection = mantel.hold("connect")
        vm.reconnectBluetooth()
        try await until("Waiting for a wake window") { mantel.before.isEmpty }
        XCTAssertEqual(vm.transportLabel, "Waiting for bulb…")
        XCTAssertFalse(vm.readyForCommands)
        XCTAssertFalse(vm.canReconnectBluetooth)

        vm.cancelConnection(for: .ble)
        XCTAssertTrue(vm.canReconnectBluetooth)
        XCTAssertEqual(vm.transportLabel, "Disconnected")
        lateConnection()
        try await showsNothing(of: mantel)

        let wake = mantel.hold("connect")
        let read = mantel.hold("read state")
        vm.reconnectBluetooth()
        try await until("Retry pending") { mantel.before["connect"] == nil }
        XCTAssertEqual(vm.transportLabel, "Waiting for bulb…")
        wake()
        try await until("Reading after wake") { mantel.before.isEmpty }
        XCTAssertEqual(vm.transportLabel, "Reading bulb…")
        XCTAssertFalse(vm.readyForCommands)
        read()
        try await shows(mantel)
        XCTAssertEqual(radio.scanCount, scans)
        said()
    }

    func testBulbThatDropsOutWhileIdleAndComesBack() async throws {
        try await find()
        try await connected(to: mantel)
        mantel.drop()
        try await until("The app should let go") { !vm.readyForCommands }
        try await showsNothing(of: mantel)
        said()
        XCTAssertTrue(vm.canReconnectBluetooth)
        try mantel.change("pattern aurora")
        let looked = mantel.hold("read state")
        let before = mantel.accepted.count
        vm.reconnectBluetooth()
        try await until("The app shouldn't show what the bulb did last time") { vm.transportLabel == "Reading bulb…" }
        XCTAssertFalse(vm.canReconnectBluetooth)
        XCTAssertFalse(vm.readyForCommands)
        looked()
        try await shows(mantel)
        XCTAssertEqual(vm.activeBuiltinPattern, .aurora)
        XCTAssertEqual(mantel.accepted.count, before + 1, "Reconnect should send only the clock")
        XCTAssertFalse(vm.canReconnectBluetooth)
        said()
        vm.disconnectBLEDevice()
        try await isFree(mantel)
        XCTAssertFalse(vm.canReconnectBluetooth)
        vm.reconnectBluetooth()
        try await isFree(mantel)
        XCTAssertEqual(vm.transportLabel, "Simulator")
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
            try await isBusy(mantel)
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
        for duringACommand in [false, true] {
            try await connected(to: mantel)
            if duringACommand {
                _ = mantel.hold("write")
                vm.togglePower()
                try await isBusy(mantel)
            }
            radio.change(to: .poweredOff)
            try await until("The app should let go") { !vm.readyForCommands }
            try await settled()
            XCTAssertEqual(vm.transportLabel, "Disconnected")
            XCTAssertEqual(vm.bleStatus, .unavailable("Bluetooth is powered off"))
            pick(mantel)
            try await until("Connecting can't work now") { !errors.isEmpty }
            said("Bluetooth unavailable: Bluetooth is powered off")
            radio.change(to: .poweredOn)
            try await until("Bluetooth is back") { vm.bleStatus == .disconnected }
        }
        try await connected(to: mantel)
        XCTAssertTrue(vm.state.power, "The command from before must not arrive now")
    }

    func testBluetoothTurnedOffWhileConnecting() async throws {
        try await find()
        for step in ["connect", "find service", "find characteristics"] {
            mantel.before[step] = { [radio] _ in radio!.change(to: .poweredOff) }
            pick(mantel)
            try await until("The connection should fail at \(step)") { !errors.isEmpty }
            said("Bluetooth unavailable: Bluetooth is powered off")
            XCTAssertEqual(vm.transportLabel, "Simulator")
            XCTAssertEqual(vm.bleStatus, .unavailable("Bluetooth is powered off"))
            radio.change(to: .poweredOn)
            try await until("Bluetooth is back") { vm.bleStatus == .disconnected }
        }
        try await connected(to: mantel)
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
        try await isBusy(mantel)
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

    func testQueuedDisconnectCannotEndRetryOnSameBulb() async throws {
        try await find()
        let link = vm.bleTransport
        let id = mantel.identifier.uuidString
        try await link.connect(deviceId: id)
        mantel.drop()
        // The radio is disconnected, but didDisconnect is still queued on the main thread.
        try await link.connect(deviceId: id)
        XCTAssertTrue(link.isConnected)
    }

    func testQueuedConnectFailureCannotEndRetryOnSameBulb() async throws {
        try await find()
        let link = vm.bleTransport
        let id = mantel.identifier.uuidString
        var fail: ((Error?) -> Void)?
        mantel.before["connect"] = { fail = $0 }
        let first = Task { try await link.connect(deviceId: id) }
        try await until("First attempt started") { fail != nil }
        fail?(FakeBulb.lost)
        link.disconnect()
        try await link.connect(deviceId: id)
        XCTAssertTrue(link.isConnected)
        do {
            try await first.value
            XCTFail("First connection should have been cancelled")
        } catch is CancellationError {}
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
        try await isBusy(mantel)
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

    // MARK: - Dragging a slider

    func testDragFasterThanTheBulbCanFollow() async throws {
        try await find()
        try await connected(to: mantel)
        let before = mantel.accepted.count
        let first = mantel.hold("write")
        for level in stride(from: UInt8(200), through: 60, by: -10) {
            vm.setBrightness(level, debounced: false)
        }
        var seen: Set<UInt8> = []
        radio.afterEvent = { [self] in seen.insert(vm.state.brightness) }
        try await isBusy(mantel)
        let second = mantel.hold("write")
        first()
        try await until("The first step should arrive") { mantel.accepted.count == before + 1 }
        XCTAssertEqual(try mantel.bulb.state().brightness, 200, "The first step should go out right away")
        try await isBusy(mantel)
        // Steps can be skipped, but not across another change.
        vm.setSolidColor(vm.paletteSwatches[6])
        vm.setPower(false)
        vm.setSolidColor(vm.paletteSwatches[10])
        vm.setBrightness(60, debounced: false)
        try await isBusy(mantel)
        second()
        try await shows(mantel)
        XCTAssertEqual(seen, [60], "The slider jumped back")
        XCTAssertEqual(vm.state.brightness, 60)
        XCTAssertEqual(vm.state.mode, .solid(color: vm.paletteSwatches[10]))
        XCTAssertTrue(vm.state.power, "The last changes should win")
        XCTAssertEqual(mantel.accepted.count, before + 6, "Steps the bulb has no time for should be skipped")
    }

    func testDragAtTheSpeedOfTheApp() async throws {
        try await find()
        try await connected(to: mantel)
        let sliders: [(name: String, set: (UInt8) -> Void, shown: () -> UInt8)] = [
            ("brightness", { [self] in vm.setBrightness($0) }, { [self] in vm.state.brightness }),
            ("fade out", { [self] in vm.setFadeOutSecs(UInt16($0)) }, { [self] in UInt8(vm.state.sleep.fadeOutSecs) }),
            ("current limit", { [self] in vm.setPowerLimit(100 + UInt16($0)) }, { [self] in UInt8(vm.state.powerLimitMa - 100) }),
        ]
        for slider in sliders {
            var newest: UInt8 = 0
            var jumps: [String] = []
            func drag(to level: UInt8) {
                newest = level
                slider.set(level)
            }
            // The answer to each step arrives after the next one was sent, or while it waits to be.
            for level in stride(from: UInt8(50), through: 100, by: 10) {
                let written = mantel.hold("write")
                drag(to: level)
                radio.afterEvent = { if slider.shown() != newest { jumps.append("\(slider.shown()) and not \(newest)") } }
                try await isBusy(mantel)
                drag(to: level + 5)
                if level % 20 == 0 { try await Task.sleep(for: .milliseconds(60)) }
                written()
                try await Task.sleep(for: .milliseconds(60))
            }
            try await shows(mantel)
            XCTAssertEqual(slider.shown(), 105)
            XCTAssertEqual(jumps, [], slider.name)
            radio.afterEvent = {}
        }
    }

    func testSkippedStepThatWouldHaveWokenTheBulb() async throws {
        try await find()
        try await connected(to: mantel)
        try mantel.change("sleep now fade=0")
        try await shows(mantel)
        let first = mantel.hold("write")
        vm.setPowerLimit(300, debounced: false)
        vm.setBrightness(80, debounced: false)
        vm.setBrightness(0, debounced: false)
        XCTAssertTrue(vm.state.power, "The first step wakes it, and zero only makes it dark")
        try await isBusy(mantel)
        first()
        try await until("The last step should arrive") { try mantel.bulb.state().brightness == 0 }
        try await shows(mantel)
        XCTAssertTrue(vm.state.power)
    }

    func testReportsFromBeforeACommandDontUndoIt() async throws {
        try await find()
        try await connected(to: mantel)
        try mantel.change("sleep now fade=0")
        try await shows(mantel)
        let written = mantel.hold("write")
        vm.wake()
        try await isBusy(mantel)
        var seen: Set<Bool> = []
        radio.afterEvent = { [self] in seen.insert(vm.telemetry.isSleeping) }
        let reports = mantel.reports
        try await until("The bulb should report twice that it is asleep") { mantel.reports >= reports + 2 && mantel.radio.waitingEvents == 0 }
        written()
        try await shows(mantel)
        XCTAssertEqual(seen, [false], "The app went back to sleep for a moment")

        // This one arrives after the tap, but before the command is sent.
        var levels: Set<UInt8> = []
        radio.afterEvent = { [self] in levels.insert(vm.state.brightness) }
        try mantel.change("brightness 70")
        vm.setBrightness(200, debounced: false)
        try await until("The command should arrive") { try mantel.bulb.state().brightness == 200 }
        try await shows(mantel)
        XCTAssertEqual(levels, [200], "The slider jumped back")
    }

    func testEverySliderSkipsStepsAndNothingElseDoes() async throws {
        try await find()
        try await connected(to: mantel)
        let params = BulbCoreBridge.defaultPatternParams(for: .fire)
        let sliders: [(UInt8) -> BulbCommand] = [
            { .setBrightness(brightness: $0) },
            { .setSolidColor(color: Rgbw(r: $0, g: 0, b: 0)) },
            { .setBuiltinPattern(pattern: .fire, params: PatternParams(speed: $0, intensity: 1, primary: params.primary, secondary: params.secondary)) },
            { .setCustomPattern(custom: .paint3x3(leds: Array(repeating: .black, count: 9), motion: .static, speed: $0)) },
            { .setSleepConfig(sleep: SleepConfig(fadeOutSecs: UInt16($0))) },
            { .setPowerLimit(limitMa: 100 + UInt16($0)) },
        ]
        for (command, sent) in sliders.map({ ($0, 2) }) + [({ .savePreset(slot: $0) }, 5)] {
            let before = mantel.accepted.count
            let first = mantel.hold("write")
            for step in UInt8(1)...5 { vm.sendCommand(command(step)) }
            try await isBusy(mantel)
            first()
            let last = try BulbCoreBridge.encodeCommand(command(5))
            try await until("The last step should arrive") { mantel.accepted.last == last }
            try await settled()
            XCTAssertEqual(mantel.accepted.count - before, sent, "\(command(5))")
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
            let before = mantel.accepted.count
            mantel.fail("write", error)
            change()
            try await until("A lost command should be reported") { !errors.isEmpty }
            said("Unlikely error.")
            try await shows(mantel)
            XCTAssertEqual(mantel.accepted.count, before, "The app showed the lost change until it asked again")
        }
        // Presets aren't reported, so the app must not claim to know what is in one.
        mantel.fail("write", error)
        vm.savePreset(5)
        XCTAssertTrue(vm.presets[5].occupied)
        try await until("A lost command should be reported") { !errors.isEmpty }
        said("Unlikely error.")
        try await shows(mantel)
        XCTAssertFalse(vm.presets[5].occupied)

        // A bulb that is asleep stays asleep.
        try mantel.change("sleep now fade=0")
        try await shows(mantel)
        mantel.fail("write", error)
        vm.wake()
        try await until("A lost command should be reported") { !errors.isEmpty }
        said("Unlikely error.")
        try await shows(mantel)
        XCTAssertTrue(vm.telemetry.isSleeping)

        // The next one still works.
        vm.wake()
        try await until("The bulb should wake up") { try mantel.bulb.state().power }
        try await shows(mantel)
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
        try await isBusy(mantel)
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
        var result = try await type("brightness 50%")
        XCTAssertTrue(result.ok)
        XCTAssertEqual(try mantel.bulb.state().brightness, 128)
        try await shows(mantel)

        mantel.fail("write", NSError(domain: CBATTErrorDomain, code: 14, userInfo: [NSLocalizedDescriptionKey: "Unlikely error."]))
        result = try await type("off")
        XCTAssertFalse(result.ok)
        XCTAssertEqual(result.message, "Unlikely error.")
        try await shows(mantel)

        mantel.before["write"] = { [mantel] _ in mantel!.drop() }
        result = try await type("off")
        XCTAssertFalse(result.ok)
        try await showsNothing(of: mantel)
    }

    func testWakeEditsOnSmallMTU() async throws {
        mantel.maxWriteWithResponse = 20
        try mantel.change("sleep blewake 65s")
        try await connectSmallMTU()
        let count = mantel.accepted.count
        vm.debounceNanoseconds = 10_000_000_000
        vm.setFadeOutSecs(45)
        var expected = vm.state.sleep
        expected.wakeOnButton = false
        XCTAssertNil(vm.requestWakeEdit(.button(false)))
        try await shows(mantel)
        XCTAssertEqual(vm.state.sleep, expected)
        XCTAssertEqual(mantel.accepted.count, count + 1)
        XCTAssertLessThanOrEqual(try XCTUnwrap(mantel.accepted.last).count, 20)

        // Cancelling the alert discards the request without changing the switch or bulb.
        XCTAssertNotNil(vm.requestWakeEdit(.bluetooth(0)))
        try await settled()
        XCTAssertEqual(vm.state.sleep, expected)
        XCTAssertEqual(mantel.accepted.count, count + 1)

        let request = try XCTUnwrap(vm.requestWakeEdit(.bluetooth(0)))
        vm.setFadeOutSecs(55)
        vm.confirmWakeEdit(request)
        expected.fadeOutSecs = 55
        expected.bleWakeIntervalSecs = 0
        try await shows(mantel)
        XCTAssertEqual(vm.state.sleep, expected)
        XCTAssertEqual(mantel.accepted.count, count + 2)

        mantel.fail("write")
        XCTAssertNil(vm.requestWakeEdit(.bluetooth(30)))
        try await until("Failed edit reported") { !errors.isEmpty }
        try await shows(mantel)
        XCTAssertEqual(vm.state.sleep, expected)
        XCTAssertEqual(errors.count, 1)
        errors = []
    }

    func testWakeConfirmationExpiresOnReconnect() async throws {
        try mantel.change("sleep blewake off")
        try await connectSmallMTU()
        let request = try XCTUnwrap(vm.requestWakeEdit(.button(false)))
        mantel.drop()
        try await until("Disconnected") { vm.canReconnectBluetooth }
        vm.reconnectBluetooth()
        try await shows(mantel)
        let count = mantel.accepted.count
        vm.confirmWakeEdit(request)
        try await settled()
        XCTAssertEqual(mantel.accepted.count, count)
        XCTAssertTrue(vm.state.sleep.wakeOnButton)
    }

    func testSleepConsoleEditsPreservePendingFadeAndUnreportedSettings() async throws {
        try await find()
        try await connected(to: mantel)
        vm.debounceNanoseconds = 10_000_000_000
        vm.setFadeOutSecs(45)
        var expected = vm.state.sleep
        expected.wakeOnButton = false
        let release = mantel.hold("notify state")
        let first = try await type("sleep button off")
        XCTAssertTrue(first.ok)
        XCTAssertEqual(first.state.sleep, expected)
        XCTAssertEqual(vm.state.sleep, expected)
        let written = mantel.hold("write")
        async let queued = type("sleep blewake 65s")
        try await isBusy(mantel)
        release()
        try await isBusy(mantel)
        written()
        let second = try await queued
        expected.bleWakeIntervalSecs = 65
        XCTAssertTrue(second.ok)
        XCTAssertEqual(try mantel.bulb.state().sleep, expected)
        let third = try await type("sleep fade 17s")
        expected.fadeOutSecs = 17
        XCTAssertTrue(third.ok)
        try await shows(mantel)
        XCTAssertEqual(vm.state.sleep, expected)
        mantel.fail("write")
        let failed = try await type("sleep button on")
        XCTAssertFalse(failed.ok)
        try await shows(mantel)
        XCTAssertEqual(vm.state.sleep, expected)
        let invalid = try await type("sleep button on off")
        XCTAssertFalse(invalid.ok)
        XCTAssertEqual(try mantel.bulb.state().sleep, expected)
    }

    /// Each command starts from what the previous one does, although the bulb hasn't answered yet.
    func testTextConsoleCommandsInARow() async throws {
        try await find()
        try await connected(to: mantel)
        let written = mantel.hold("write")
        async let first = type("toggle")
        try await isBusy(mantel)
        XCTAssertFalse(vm.state.power)
        async let second = type("toggle")
        try await isBusy(mantel)
        XCTAssertTrue(vm.state.power)
        written()
        let results = try await [first, second]
        XCTAssertEqual(results.map(\.state.power), [false, true])
        XCTAssertTrue(try mantel.bulb.state().power)
        try await shows(mantel)
    }

    func testTextConsoleRightBeforeASlider() async throws {
        try await find()
        try await connected(to: mantel)
        let written = mantel.hold("write")
        vm.togglePower()
        try await isBusy(mantel)
        async let typed = type("brightness 20%")
        try await isBusy(mantel)
        vm.setBrightness(60, debounced: false)
        try await isBusy(mantel)
        written()
        let result = try await typed
        XCTAssertTrue(result.ok, "It should get its own answer")
        try await until("The slider should win") { try mantel.bulb.state().brightness == 60 }
        try await shows(mantel)
    }

    // MARK: - The layer above CoreBluetooth

    func testFailedSubscribeOrMissingInitialStateReleasesBulb() async throws {
        try await find()
        let error = NSError(domain: CBATTErrorDomain, code: 14, userInfo: [NSLocalizedDescriptionKey: "Subscribe failed."])
        for step in ["subscribe state", "subscribe telemetry"] {
            mantel.fail(step, error)
            pick(mantel)
            try await until("Failed \(step) should fail connect and release the bulb") { !errors.isEmpty }
            said("Subscribe failed.")
            XCTAssertEqual(vm.transportLabel, "Simulator")
            try await isFree(mantel)
        }

        // If any subscription or initial read never finishes, time out, report the error, and release the bulb.
        vm.bleTransport.initialReadTimeout = .milliseconds(50)
        for step in ["subscribe state", "read state", "read telemetry"] {
            let release = mantel.hold(step)
            pick(mantel)
            try await until("Initial \(step) should start") { mantel.before.isEmpty }
            try await until("Missing \(step) should time out and release the bulb") { !errors.isEmpty }
            XCTAssertEqual(errors.count, 1)
            errors = []
            XCTAssertEqual(vm.transportLabel, "Simulator")
            release()
            try await isFree(mantel)
        }
    }

    func testMissingStateAfterAcknowledgementReadsBackWithoutResending() async throws {
        try await find()
        try await connected(to: mantel)
        vm.bleTransport.commandTimeout = .milliseconds(100)
        let before = mantel.accepted.count
        let release = mantel.hold("notify state")
        defer { release() }
        vm.setBrightness(165, debounced: false)
        try await until("Recovery read reconciled the edit") {
            self.vm.bleTransport.cachedState()?.brightness == 165 && !self.vm.bleTransport.hasPendingWrites
        }
        XCTAssertEqual(mantel.accepted.count, before + 1)
    }

    /// The bulb can report a change before it confirms the command.
    func testReportBeforeTheAcknowledgementIsNotMissed() async throws {
        try await find()
        try await connected(to: mantel)
        vm.bleTransport.commandTimeout = .seconds(60) // This would wait that long for another report.
        // The second command changes nothing that the bulb reports, but something else does.
        for (command, change) in [(BulbCommand.setBrightness(brightness: 165), "brightness 165"), (.identify, "off")] {
            var acknowledge: ((Error?) -> Void)?
            mantel.before["write"] = { acknowledge = $0 }
            vm.sendCommand(command)
            try await until("The command is on its way") { acknowledge != nil }
            try mantel.change(change)
            try await until("The report arrived") { radio.waitingEvents == 0 }
            mantel.before["notify state"] = { _ in }
            acknowledge?(nil)
            try await until("The app is done") { !vm.bleTransport.hasPendingWrites }
            try await shows(mantel)
        }
    }

    func testLostConnectionTakesBackWhatWasNotSent() async throws {
        for searching in [false, true] {
            try await find()
            try await connected(to: mantel)
            _ = mantel.hold("write")
            async let typed = type("name Fireplace")
            try await isBusy(mantel)
            XCTAssertEqual(vm.state.name, "Fireplace")
            if searching { vm.startBLEScan() }
            mantel.drop()
            let result = try await typed
            XCTAssertFalse(result.ok)
            XCTAssertEqual(vm.state.name, "Mantel")
        }
    }

    func testFailedRecoveryReadRetriesOnceThenDisconnects() async throws {
        try await find()
        try await connected(to: mantel)
        let error = NSError(domain: CBATTErrorDomain, code: 14, userInfo: [NSLocalizedDescriptionKey: "Unlikely error."])

        // Saving a preset while recovery read is still pending must not cache the failed optimistic 220;
        // once the recovery read returns, subsequent saves cache the real state (40).
        mantel.fail("write", error)
        let holdRecovery = mantel.hold("read state")
        vm.setBrightness(220, debounced: false)
        try await until("Write failure should be reported") { !errors.isEmpty }
        said("Unlikely error.")
        vm.savePreset(0)
        XCTAssertFalse(vm.presets[0].occupied, "Must not cache failed optimistic state as preset")
        holdRecovery()
        try await shows(mantel)
        XCTAssertEqual(vm.state.brightness, 40)
        vm.savePreset(1)
        XCTAssertTrue(vm.presets[1].occupied)
        XCTAssertEqual(vm.presets[1].brightness, 40)
        try await until("Preset save write completes") { !vm.bleTransport.hasPendingWrites }
        try await shows(mantel)

        // First recovery read fails, retry succeeds -> real state restored.
        mantel.fail("write", error)
        mantel.fail("read state", error)
        vm.setBrightness(220, debounced: false)
        try await until("Write failure should be reported") { !errors.isEmpty }
        said("Unlikely error.")
        try await shows(mantel)
        XCTAssertTrue(mantel.before.isEmpty, "Failed recovery read hook should have been consumed")
        XCTAssertEqual(vm.state.brightness, 40)

        // Both recovery read and retry fail -> disconnects cleanly instead of leaving 220 on screen.
        mantel.fail("write", error)
        mantel.before["read state"] = { [mantel] proceed in
            mantel?.fail("read state", error)
            proceed(error)
        }
        vm.setBrightness(220, debounced: false)
        try await until("Unrecoverable read should disconnect") { vm.transportLabel == "Disconnected" }
        said("Unlikely error.")
        try await showsNothing(of: mantel)
    }

    func testReselectWithPendingWriteDoesNotCacheStalePreset() async throws {
        try await find()
        try await connected(to: mantel)

        // Hold brightness 200, switch away and back -> keeps predicted 200 and must not cache stale 40.
        let written = mantel.hold("write")
        vm.setBrightness(200, debounced: false)
        try await isBusy(mantel)
        vm.selectSimDevice("sim-1")
        pick(mantel)
        try await until("Back on Bluetooth") { vm.transportLabel == "Bluetooth" }
        XCTAssertEqual(vm.state.brightness, 200, "Re-selecting must preserve pending predicted state")
        vm.savePreset(0)
        XCTAssertFalse(vm.presets[0].occupied, "Must not cache unconfirmed state as preset preview")
        written()
        try await shows(mantel)
        XCTAssertEqual(vm.state.brightness, 200)

        // Write acknowledgement delivered while post-write state notification is still held separately:
        // re-selecting during that interval must still preserve brightness 160 and withhold preset caching.
        let beforeCount = mantel.accepted.count
        let releaseNotify = mantel.hold("notify state")
        vm.setBrightness(160, debounced: false)
        try await until("Write should be acknowledged while notify is held") {
            mantel.accepted.count == beforeCount + 1 && mantel.before.isEmpty && radio.waitingEvents == 0
        }
        XCTAssertTrue(vm.bleTransport.hasPendingWrites, "Post-write state notification has not arrived yet")
        vm.selectSimDevice("sim-1")
        pick(mantel)
        try await until("Back on Bluetooth after ack") { vm.transportLabel == "Bluetooth" }
        XCTAssertEqual(vm.state.brightness, 160, "Re-selecting after ack must not revert to stale pre-write state")
        let beforeSave = mantel.accepted.count
        vm.savePreset(0)
        XCTAssertFalse(vm.presets[0].occupied, "Must not cache preset before post-write state notification arrives")
        try await until("Withheld save should be acknowledged before switching away") {
            mantel.accepted.count == beforeSave + 1 && radio.waitingEvents == 0
        }
        // Withheld preset must not reappear from confirmedBle on another transport roundtrip either.
        vm.selectSimDevice("sim-1")
        pick(mantel)
        try await until("Back on Bluetooth again") { vm.transportLabel == "Bluetooth" }
        XCTAssertFalse(vm.presets[0].occupied, "Withheld preset must stay unoccupied across re-selection")
        releaseNotify()
        try await shows(mantel)
        XCTAssertEqual(vm.state.brightness, 160)

        // Holding a normal preset save from a known state across a re-selection must keep the
        // valid preview once the save completes and across later re-selections.
        let holdKnownSave = mantel.hold("write")
        vm.savePreset(0)
        XCTAssertTrue(vm.presets[0].occupied)
        XCTAssertEqual(vm.presets[0].brightness, 160)
        try await isBusy(mantel)
        vm.selectSimDevice("sim-1")
        pick(mantel)
        try await until("Back on Bluetooth while known save is still pending") { vm.transportLabel == "Bluetooth" }
        XCTAssertTrue(vm.presets[0].occupied, "Pending known save should still preview on re-selection")
        holdKnownSave()
        try await until("Known save write completes") { !vm.bleTransport.hasPendingWrites }
        vm.selectSimDevice("sim-1")
        pick(mantel)
        try await until("Back on Bluetooth after known save completed") { vm.transportLabel == "Bluetooth" }
        XCTAssertTrue(vm.presets[0].occupied, "Completed known save must stay cached across re-selection")
        XCTAssertEqual(vm.presets[0].brightness, 160)

        // A save from the console counts like one from the controls, also while switching away.
        let holdConsoleSave = mantel.hold("write")
        let consoleTask = Task { await vm.runTextCommand("preset save 2") }
        try await isBusy(mantel)
        vm.selectSimDevice("sim-1")
        holdConsoleSave()
        let res = await consoleTask.value
        XCTAssertTrue(res.ok)
        pick(mantel)
        try await until("Back on Bluetooth after inactive console save") { vm.transportLabel == "Bluetooth" }
        XCTAssertEqual(vm.presets[1], vm.presets[0])
        try await shows(mantel)
    }

    func testPeriodicTelemetryDoesNotOverwriteScanningStatus() async throws {
        try await find()
        try await connected(to: mantel)
        vm.startBLEScan()
        XCTAssertEqual(vm.bleStatus, .scanning)
        let before = mantel.reports
        try await until("Periodic telemetry should arrive while scanning") { mantel.reports >= before + 2 && radio.waitingEvents == 0 }
        XCTAssertEqual(vm.bleStatus, .scanning, "Periodic telemetry must not hide an active scan")
        XCTAssertTrue(vm.isScanningBLE && radio.isScanning)
        vm.stopBLEScan()
        XCTAssertEqual(vm.bleStatus, .connected)
    }

    func testFailedSetupForSecondBulbDoesNotLeakStateOntoFirstBulb() async throws {
        try await find()
        try await connected(to: mantel)
        XCTAssertEqual(vm.state.name, "Mantel")
        let mantelId = vm.activeDeviceId

        // Switching to Porch where state read succeeds but telemetry subscription fails must not
        // overwrite Mantel's name/state on screen.
        let error = NSError(domain: CBATTErrorDomain, code: 14, userInfo: [NSLocalizedDescriptionKey: "Subscribe failed."])
        porch.fail("subscribe telemetry", error)
        pick(porch)
        try await until("Failed second bulb setup should report error") { !errors.isEmpty }
        said("Subscribe failed.")
        try await isFree(porch)
        XCTAssertEqual(vm.activeDeviceId, mantelId)
        XCTAssertEqual(vm.state.name, "Mantel", "Incomplete setup for Porch must not leak onto Mantel")

        // A rejected setup write (such as the automatic clock sync) on a failing second bulb must
        // not overwrite Mantel's displayed state with the empty reset confirmedBle snapshot.
        let readError = NSError(domain: CBATTErrorDomain, code: 2, userInfo: [NSLocalizedDescriptionKey: "Read failed."])
        let writeError = NSError(domain: CBATTErrorDomain, code: 19, userInfo: [NSLocalizedDescriptionKey: "Clock write rejected."])
        func failStateRead() {
            porch.before["read state"] = { proceed in
                failStateRead()
                proceed(readError)
            }
        }
        failStateRead()
        porch.fail("write", writeError)
        pick(porch)
        try await until("Failed second bulb setup with write rejection should finish") {
            !vm.isConnectingRemote && radio.waitingEvents == 0
        }
        porch.before.removeValue(forKey: "read state")
        said("Read failed.")
        try await isFree(porch)
        XCTAssertEqual(vm.activeDeviceId, mantelId)
        XCTAssertEqual(vm.state.name, "Mantel", "Rejected setup write on Porch must not overwrite Mantel")
    }

    func testOverlappingBleConnectThenDisconnectCancelsSecondAttemptCleanly() async throws {
        try await find()
        let releaseFirst = mantel.hold("find service")
        pick(mantel)
        try await until("First connect pending") { mantel.before.isEmpty && vm.bleStatus == .connecting }

        let releaseSecond = porch.hold("find service")
        pick(porch)
        try await until("Second connect pending") { porch.before.isEmpty && vm.bleStatus == .connecting }
        // Let Task1's cancellation defer settle on MainActor before disconnecting.
        await Task.yield()
        try await Task.sleep(for: .milliseconds(10))

        vm.disconnectBLEDevice()
        XCTAssertEqual(vm.bleStatus, .disconnected)
        XCTAssertFalse(vm.isConnectingRemote)
        releaseFirst()
        releaseSecond()
        try await isFree(mantel)
        try await isFree(porch)
        said()
    }

    func testUnrelatedRejectedWritePreservesConfirmedFade() async throws {
        try await find()
        try await connected(to: mantel)
        let error = NSError(domain: CBATTErrorDomain, code: 14, userInfo: [NSLocalizedDescriptionKey: "Unlikely error."])

        vm.sendCommand(.sleepNow(fadeOutSecs: 90))
        try await until("Fade write should be confirmed") { !vm.bleTransport.hasPendingWrites && vm.shown.fadeTotalMs == 90_000 }
        try await shows(mantel)
        XCTAssertEqual(vm.shown.fadeTotalMs, 90_000)
        XCTAssertGreaterThan(vm.shown.fadeUntilMs, 0)
        XCTAssertTrue(vm.animatesPreview)

        // Reject an unrelated rename -> fade timing must survive the failure and recovery read.
        mantel.fail("write", error)
        vm.setName("Porch")
        try await until("Rename failure should be reported") { !errors.isEmpty }
        said("Unlikely error.")
        try await shows(mantel)
        XCTAssertEqual(vm.state.name, "Mantel")
        XCTAssertEqual(vm.shown.fadeTotalMs, 90_000, "Unrelated rejected write must not erase a confirmed fade")
        XCTAssertGreaterThan(vm.shown.fadeUntilMs, 0)
        XCTAssertTrue(vm.animatesPreview)
    }

    func testDisconnectingOneTransportDoesNotCancelOtherPendingConnection() async throws {
        try await find()
        // Simulate an active hub session while a Bluetooth connection is pending.
        vm.activeTransportKind = .wsHub
        let releaseService = mantel.hold("find service")
        pick(mantel)
        try await until("Bluetooth connect should be pending") { mantel.before.isEmpty && vm.bleStatus == .connecting }

        vm.disconnectWSHub()
        XCTAssertEqual(vm.bleStatus, .connecting, "Disconnecting the hub must not cancel a pending BLE connection")
        XCTAssertTrue(vm.isConnectingRemote, "Picker must remain open while the other transport is still connecting")
        releaseService()
        try await shows(mantel)
        XCTAssertFalse(vm.isConnectingRemote)
    }

    func testBluetoothResetAfterCancelDoesNotSwallowNextFailure() async throws {
        try await find()
        _ = mantel.hold("find service")
        pick(mantel)
        try await isBusy(mantel)
        vm.cancelConnection()
        radio.change(to: .resetting)
        try await until("Bluetooth resetting") { vm.bleStatus == .unavailable("Bluetooth is resetting") }
        radio.change(to: .poweredOn)
        try await until("Bluetooth back") { vm.bleStatus == .disconnected }
        try await find()

        let error = NSError(domain: CBErrorDomain, code: 0, userInfo: [NSLocalizedDescriptionKey: "Connect failed."])
        mantel.fail("connect", error)
        pick(mantel)
        try await until("Real connect failure must not be swallowed") { !errors.isEmpty }
        said("Connect failed.")
        try await isFree(mantel)
    }

    func testRetappingPendingBulbStillEnforcesInitialReadTimeout() async throws {
        vm.bleTransport.initialReadTimeout = .milliseconds(150)
        try await find()
        let releaseRead = mantel.hold("read state")
        pick(mantel)
        try await until("Waiting for initial read") { mantel.before.isEmpty && vm.bleStatus == .connecting && !vm.bleTransport.isConnected }
        // Re-selecting the same bulb while still reading must not disable the initial read timeout.
        let releaseRead2 = mantel.hold("read state")
        pick(mantel)
        try await until("Initial read timeout should still release the bulb") { !errors.isEmpty }
        XCTAssertEqual(errors.count, 1)
        errors = []
        releaseRead()
        releaseRead2()
        try await isFree(mantel)
    }

    func testSimulatorTelemetryUpdatesImmediatelyAfterSendCommandNow() async throws {
        let initialMa = vm.telemetry.estimatedMa
        await vm.sendCommandNow(.setPower(on: false))
        XCTAssertFalse(vm.state.power)
        XCTAssertLessThan(vm.telemetry.estimatedMa, initialMa)
    }

    /// Nothing else tests this layer. iOS skips a callback with a misspelled name without a word.
    func testCallbacksHaveTheNamesThatIOSCalls() {
        for name in [
            "centralManagerDidUpdateState:",
            "centralManager:didDiscoverPeripheral:advertisementData:RSSI:",
            "centralManager:didConnectPeripheral:",
            "centralManager:didFailToConnectPeripheral:error:",
            "centralManager:didDisconnectPeripheral:error:",
            "peripheral:didDiscoverServices:",
            "peripheral:didModifyServices:",
            "peripheral:didDiscoverCharacteristicsForService:error:",
            "peripheral:didUpdateNotificationStateForCharacteristic:error:",
            "peripheral:didUpdateValueForCharacteristic:error:",
            "peripheral:didWriteValueForCharacteristic:error:",
        ] {
            XCTAssertTrue(SystemBluetoothCentral.instancesRespond(to: NSSelectorFromString(name)), name)
        }
    }
}
