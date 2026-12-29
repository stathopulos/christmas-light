import CoreBluetooth
import CryptoKit
import Darwin
import Foundation
import UniformTypeIdentifiers
import XCTest
@testable import BulbKit

/// Minimal real-crypto OTA responder for platform tests (avoids touching `FirmwareUpdateTests.swift`).
@MainActor
private final class PlatformUpdateResponder {
    static let fixtureKeyPEM = """
    -----BEGIN OPENSSH PRIVATE KEY-----
    b3BlbnNzaC1rZXktdjEAAAAACmFlczI1Ni1jdHIAAAAGYmNyeXB0AAAAGAAAABBzXbJV7i
    D6mrL7SH1HeS+2AAAAAQAAAAEAAAAzAAAAC3NzaC1lZDI1NTE5AAAAIJjEGT8/PWmbARxy
    OQIabwi01ffIG3qYAiLbd/IncPXrAAAAkMcoxfbusXatZZG5XldbHY0NA6/7f6hMfT5qX1
    QUelbYmyvnCMozb+Zq/7laKItdnsK0TVthzBG/piD4itS/39VNAyrsv5WfBDOm5pijbBGA
    QEa0r+5r9ry4tXu3X/Iy3H5GgNkXUyMhmpjBogeNRQcU0okx1mqhksH5ZcGW3aijbgSk/r
    2HadT4duAQHgWY9A==
    -----END OPENSSH PRIVATE KEY-----
    """

    static let fixturePublicKeyBytes = Data([
        0x98, 0xc4, 0x19, 0x3f, 0x3f, 0x3d, 0x69, 0x9b,
        0x01, 0x1c, 0x72, 0x39, 0x02, 0x1a, 0x6f, 0x08,
        0xb4, 0xd5, 0xf7, 0xc8, 0x1b, 0x7a, 0x98, 0x02,
        0x22, 0xdb, 0x77, 0xf2, 0x27, 0x70, 0xf5, 0xeb,
    ])

    private let ownerPublicKey: Curve25519.Signing.PublicKey
    private var phase: UInt8 = 0 // idle
    private var outcome: UInt8 = 0
    private var errorCode: UInt8 = 0
    private var received: UInt32 = 0
    private var slot: UInt8 = 0
    private var fwVersion: (UInt8, UInt8, UInt8) = (1, 0, 0)
    private var nextFwVersion: (UInt8, UInt8, UInt8) = (1, 2, 3)
    private var nonce = Data(repeating: 0, count: 16)
    private var imageId = Data(repeating: 0, count: 20)
    private var expectedLen: UInt32 = 0
    private var expectedDigest = Data()
    private var buffer = Data()
    private var nonceCounter: UInt8 = 1

    var beginRefusalCode: UInt8?
    var onInstallAccepted: (() -> Void)?

    init() throws {
        ownerPublicKey = try Curve25519.Signing.PublicKey(rawRepresentation: Self.fixturePublicKeyBytes)
    }

    func attach(to bulb: FakeBulb) {
        bulb.onUpdateRead = { [weak self] in self?.encodeStatus() ?? Data() }
        bulb.onUpdateWrite = { [weak self] data in self?.handleWrite(data) }
    }

    private func encodeStatus() -> Data {
        var out = Data(repeating: 0, count: 52)
        out[0] = 1
        out[1] = phase
        out[2] = 1
        out[3] = errorCode
        var rx = received.littleEndian
        out.replaceSubrange(4..<8, with: withUnsafeBytes(of: &rx) { Data($0) })
        out[8] = outcome
        out[9] = 236
        out[10] = slot
        out[11] = fwVersion.0
        out[12] = fwVersion.1
        out[13] = fwVersion.2
        out.replaceSubrange(16..<32, with: nonce.prefix(16))
        out.replaceSubrange(32..<52, with: imageId.prefix(20))
        return out
    }

    private func refuse(_ code: UInt8) -> Error {
        errorCode = code
        return CBATTError(.unlikelyError)
    }

    private func nextNonce() -> Data {
        let byte = nonceCounter
        nonceCounter &+= 1
        if nonceCounter == 0 { nonceCounter = 1 }
        return Data(repeating: byte, count: 16)
    }

    private func handleWrite(_ raw: Data) -> Error? {
        guard raw.count >= 2, raw[0] == 1 else { return refuse(10) }
        let body = raw.dropFirst(2)
        switch raw[1] {
        case 1: // Challenge
            guard body.isEmpty else { return refuse(10) }
            errorCode = 0
            nonce = nextNonce()
            if phase == 1 {
                phase = 0
                received = 0
                buffer.removeAll()
            }
            return nil
        case 2: // Begin
            guard body.count == 100 else { return refuse(10) }
            if let code = beginRefusalCode { return refuse(code) }
            let info = Data(body.prefix(36))
            let len = info.withUnsafeBytes { $0.loadUnaligned(as: UInt32.self).littleEndian }
            let digest = Data(info.dropFirst(4))
            let sig = Data(body.dropFirst(36))
            var signed = Data("christmas-bulb/update/v1".utf8)
            signed.append(nonce)
            signed.append(info)
            nonce = Data(repeating: 0, count: 16)
            guard ownerPublicKey.isValidSignature(sig, for: signed) else { return refuse(3) }
            expectedLen = len
            expectedDigest = digest
            imageId = Data(digest.prefix(20))
            buffer = Data()
            received = 0
            phase = 1
            errorCode = 0
            return nil
        case 3: // Data
            guard phase == 1, body.count >= 4 else { return refuse(7) }
            let offset = body.withUnsafeBytes { $0.loadUnaligned(as: UInt32.self).littleEndian }
            guard offset == received else { return refuse(7) }
            let chunk = Data(body.dropFirst(4))
            buffer.append(chunk)
            received += UInt32(chunk.count)
            errorCode = 0
            return nil
        case 4: // Install
            guard body.isEmpty, phase == 1 else { return refuse(7) }
            guard UInt32(buffer.count) == expectedLen, Data(SHA256.hash(data: buffer)) == expectedDigest else {
                return refuse(8)
            }
            phase = 3
            outcome = 0
            slot ^= 1
            fwVersion = nextFwVersion
            nonce = Data(repeating: 0, count: 16)
            errorCode = 0
            onInstallAccepted?()
            return nil
        case 5: // Confirm
            guard body.count == 64, phase == 3 else { return refuse(7) }
            var signed = Data("christmas-bulb/confirm/v1".utf8)
            signed.append(nonce)
            signed.append(imageId)
            guard ownerPublicKey.isValidSignature(Data(body), for: signed) else { return refuse(3) }
            nonce = Data(repeating: 0, count: 16)
            phase = 0
            outcome = 1
            errorCode = 0
            return nil
        case 6: // Cancel
            phase = 0
            received = 0
            buffer.removeAll()
            errorCode = 0
            return nil
        default:
            return refuse(10)
        }
    }
}

private final class HookRecorder: @unchecked Sendable {
    private let lock = NSLock()
    private var recordedEvents: [String] = []
    var events: [String] { lock.withLock { recordedEvents } }
    var coordinatedOffMainThread = false

    func record(_ event: String) {
        lock.lock()
        recordedEvents.append(event)
        lock.unlock()
    }

    func setOffMain(_ value: Bool) {
        lock.lock()
        coordinatedOffMainThread = value
        lock.unlock()
    }
}

@MainActor
final class FirmwareUpdatePlatformTests: XCTestCase {
    private var vm: BulbViewModel!
    private var radio: FakeBluetooth!
    private var mantel: FakeBulb!
    private var porch: FakeBulb!
    private var tempDir: URL!

    override func setUp() async throws {
        vm = BulbViewModel(startBackgroundTick: false)
        radio = FakeBluetooth()
        mantel = FakeBulb("Mantel", rssi: -50)
        porch = FakeBulb("Porch", rssi: -70)
        radio.add(porch)
        radio.add(mantel)
        vm.bleTransport.makeCentral = { [radio] in radio!.start($0, as: .poweredOn) }
        tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("bulb-platform-tests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
    }

    override func tearDown() async throws {
        vm.bleTransport.disconnect()
        try? FileManager.default.removeItem(at: tempDir)
        XCTAssertEqual(radio.misuse, [])
    }

    private func makeImageFile(version: String = "1.2.3", bodySize: Int = 360) throws -> URL {
        var bytes = Data(repeating: 0x42, count: max(275, bodySize))
        bytes[0] = 0xe9
        bytes[12] = 5
        bytes[13] = 0
        let versionBytes = Array(version.utf8)
        bytes.replaceSubrange(48..<(48 + 32), with: Data(repeating: 0, count: 32))
        bytes.replaceSubrange(48..<(48 + versionBytes.count), with: versionBytes)
        let projectBytes = Array("bulb-fw-esp32c3".utf8)
        bytes.replaceSubrange(80..<(80 + 32), with: Data(repeating: 0, count: 32))
        bytes.replaceSubrange(80..<(80 + projectBytes.count), with: projectBytes)
        bytes.append(contentsOf: SHA256.hash(data: bytes))
        let url = tempDir.appendingPathComponent("app-\(version)-\(UUID().uuidString).bin")
        try bytes.write(to: url)
        return url
    }

    private func makeKeyFile() throws -> URL {
        let url = tempDir.appendingPathComponent("owner-\(UUID().uuidString).key")
        try Data(PlatformUpdateResponder.fixtureKeyPEM.utf8).write(to: url)
        return url
    }

    private func fastConfig(
        requestTimeout: Duration = .milliseconds(120),
        connectTimeout: Duration = .milliseconds(120),
        reconnectWindow: Duration = .seconds(2),
        reconnectRetry: Duration = .milliseconds(15),
        confirmTimeout: Duration? = .milliseconds(600)
    ) -> FirmwareUpdate.Configuration {
        FirmwareUpdate.Configuration(
            requestTimeout: requestTimeout,
            connectTimeout: connectTimeout,
            reconnectWindow: reconnectWindow,
            reconnectRetry: reconnectRetry,
            confirmTimeout: confirmTimeout,
            delaySleep: { _ in try await Task.sleep(for: .milliseconds(5)) }
        )
    }

    private func until(
        _ message: String,
        timeout: TimeInterval = 5,
        file: StaticString = #filePath,
        line: UInt = #line,
        _ condition: () throws -> Bool
    ) async throws {
        let deadline = Date().addingTimeInterval(timeout)
        while try !condition() {
            guard Date() < deadline else {
                XCTFail(message, file: file, line: line)
                throw CancellationError()
            }
            try await Task.sleep(for: .milliseconds(2))
        }
    }

    private func connectMantel() async throws {
        vm.startBLEScan()
        try await until("Bulbs discovered") { vm.bleDevices.count == 2 }
        vm.connectBLEDevice(mantel.identifier.uuidString)
        // Controls can be ready before the initial clock write finishes.
        try await until("Mantel connected and synced") {
            vm.readyForCommands && vm.activeDeviceId == mantel.identifier.uuidString && mantel.isIdle
        }
    }

    private func isFree(_ bulb: FakeBulb, file: StaticString = #filePath, line: UInt = #line) async throws {
        var quiet = 0
        try await until("Bluetooth should come to rest", file: file, line: line) {
            quiet = radio.waitingEvents == 0 && radio.bulbs.allSatisfy(\.isIdle) ? quiet + 1 : 0
            return quiet > 2
        }
        XCTAssertEqual(bulb.state, .disconnected, file: file, line: line)
    }

    // MARK: - Finding 1: Files Picker UTTypes & Coordinated Bounded Regular-File Access

    func testAllowedContentTypesAcceptKeyBinJsonAndRejectContainers() {
        let allowed = FirmwareFileAccess.allowedContentTypes
        func accepts(_ type: UTType) -> Bool {
            allowed.contains { type.conforms(to: $0) }
        }

        XCTAssertTrue(accepts(.data), "Raw data files must be selectable")
        XCTAssertTrue(accepts(.json), ".json files must be selectable")
        for ext in ["key", "bin", "json"] {
            let registered = UTType.types(tag: ext, tagClass: .filenameExtension, conformingTo: nil)
            XCTAssertFalse(registered.isEmpty, "Expected UTType(s) for .\(ext)")
            for type in registered {
                XCTAssertTrue(accepts(type), "Expected .\(ext) type \(type.identifier) to be selectable")
            }
        }
        if let keynotePkg = UTType("com.apple.iwork.keynote.key") {
            XCTAssertTrue(accepts(keynotePkg), "Keynote package UTType used for .key in Files must be selectable")
        }
        if let keynoteSingle = UTType("com.apple.iwork.keynote.sffkey") {
            XCTAssertTrue(accepts(keynoteSingle), "Keynote single-file UTType for .key must be selectable")
        }

        XCTAssertFalse(accepts(.folder), "Folders must not be selectable")
        XCTAssertFalse(accepts(.directory), "Directories must not be selectable")
        XCTAssertFalse(accepts(.package), "Arbitrary packages must not be selectable")
    }

    func testFileAccessReadsRegularKeyBinJsonFilesAndEnforcesBounds() async throws {
        let keyURL = tempDir.appendingPathComponent("owner.key")
        let binURL = tempDir.appendingPathComponent("app.bin")
        let jsonURL = tempDir.appendingPathComponent("owner.json")
        let exactBytes = Data(repeating: 0x5A, count: 32)
        try Data("-----BEGIN OPENSSH PRIVATE KEY-----\n".utf8).write(to: keyURL)
        try exactBytes.write(to: binURL)
        try Data("{\"key\":\"value\"}".utf8).write(to: jsonURL)

        let readKey = try await FirmwareFileAccess.read(keyURL, limit: 64)
        XCTAssertEqual(String(decoding: readKey, as: UTF8.self), "-----BEGIN OPENSSH PRIVATE KEY-----\n")

        let readBin = try await FirmwareFileAccess.read(binURL, limit: 32)
        XCTAssertEqual(readBin, exactBytes)

        let readJson = try await FirmwareFileAccess.read(jsonURL, limit: 64)
        XCTAssertEqual(String(decoding: readJson, as: UTF8.self), "{\"key\":\"value\"}")

        // Over-limit file is rejected.
        do {
            _ = try await FirmwareFileAccess.read(binURL, limit: 31)
            XCTFail("Expected oversized file to be rejected")
        } catch let error as FirmwareFailure {
            XCTAssertTrue(error.localizedDescription.contains("too large"), error.localizedDescription)
        }

        // Empty file is rejected.
        let emptyURL = tempDir.appendingPathComponent("empty.bin")
        try Data().write(to: emptyURL)
        do {
            _ = try await FirmwareFileAccess.read(emptyURL, limit: 32)
            XCTFail("Expected empty file to be rejected")
        } catch let error as FirmwareFailure {
            XCTAssertTrue(error.localizedDescription.contains("empty"), error.localizedDescription)
        }

        // Symlink to regular file works; symlink to directory is rejected.
        let linkToFile = tempDir.appendingPathComponent("link.bin")
        try FileManager.default.createSymbolicLink(at: linkToFile, withDestinationURL: binURL)
        let linkedData = try await FirmwareFileAccess.read(linkToFile, limit: 32)
        XCTAssertEqual(linkedData, exactBytes)

        let dirURL = tempDir.appendingPathComponent("subdir", isDirectory: true)
        try FileManager.default.createDirectory(at: dirURL, withIntermediateDirectories: true)
        let linkToDir = tempDir.appendingPathComponent("link-dir.key")
        try FileManager.default.createSymbolicLink(at: linkToDir, withDestinationURL: dirURL)
        do {
            _ = try await FirmwareFileAccess.read(linkToDir, limit: 64)
            XCTFail("Expected symlink to directory to be rejected")
        } catch is FirmwareFailure {
            // Expected
        }
    }

    func testFileAccessRejectsDirectoriesPackagesAndSpecialFiles() async throws {
        // 1. Plain directory.
        let folderURL = tempDir.appendingPathComponent("plain-folder", isDirectory: true)
        try FileManager.default.createDirectory(at: folderURL, withIntermediateDirectories: true)
        do {
            _ = try await FirmwareFileAccess.read(folderURL, limit: 1024)
            XCTFail("Expected folder to be rejected")
        } catch let error as FirmwareFailure {
            XCTAssertTrue(error.localizedDescription.contains("folder") || error.localizedDescription.contains("regular"), error.localizedDescription)
        }

        // 2. Keynote .key directory package.
        let keynotePkg = tempDir.appendingPathComponent("Presentation.key", isDirectory: true)
        try FileManager.default.createDirectory(at: keynotePkg, withIntermediateDirectories: true)
        try Data("slide".utf8).write(to: keynotePkg.appendingPathComponent("index.apxl"))
        do {
            _ = try await FirmwareFileAccess.read(keynotePkg, limit: 1024)
            XCTFail("Expected Keynote .key package to be rejected")
        } catch let error as FirmwareFailure {
            XCTAssertTrue(error.localizedDescription.contains("package") || error.localizedDescription.contains("folder"), error.localizedDescription)
        }

        // 3. .rtfd package.
        let rtfdPkg = tempDir.appendingPathComponent("Notes.rtfd", isDirectory: true)
        try FileManager.default.createDirectory(at: rtfdPkg, withIntermediateDirectories: true)
        try Data("rtf".utf8).write(to: rtfdPkg.appendingPathComponent("TXT.rtf"))
        do {
            _ = try await FirmwareFileAccess.read(rtfdPkg, limit: 1024)
            XCTFail("Expected .rtfd package to be rejected")
        } catch is FirmwareFailure {
            // Expected
        }

        // 4. Named pipe (FIFO) — must fail immediately without blocking on open().
        let fifoURL = tempDir.appendingPathComponent("pipe.bin")
        let rc = fifoURL.withUnsafeFileSystemRepresentation { path -> Int32 in
            guard let path else { return -1 }
            return Darwin.mkfifo(path, 0o600)
        }
        XCTAssertEqual(rc, 0, "mkfifo failed")
        do {
            _ = try await FirmwareFileAccess.read(fifoURL, limit: 1024)
            XCTFail("Expected FIFO to be rejected without hanging")
        } catch let error as FirmwareFailure {
            XCTAssertTrue(error.localizedDescription.contains("regular file"), error.localizedDescription)
        }

        // 5. Character devices (/dev/null, /dev/zero).
        for devPath in ["/dev/null", "/dev/zero"] {
            do {
                _ = try await FirmwareFileAccess.read(URL(fileURLWithPath: devPath), limit: 64)
                XCTFail("Expected \(devPath) to be rejected")
            } catch let error as FirmwareFailure {
                XCTAssertTrue(error.localizedDescription.contains("regular file"), error.localizedDescription)
            }
        }

        // 6. Non-file URL.
        do {
            _ = try await FirmwareFileAccess.read(URL(string: "https://example.com/app.bin")!, limit: 64)
            XCTFail("Expected non-file URL to be rejected")
        } catch let error as FirmwareFailure {
            XCTAssertTrue(error.localizedDescription.contains("local file"), error.localizedDescription)
        }
    }

    func testFileAccessUsesCoordinatedSecurityScopedReadOnDetachedWork() async throws {
        // Provider file materialized at a coordinated target distinct from the requested URL.
        let requestedURL = tempDir.appendingPathComponent("cloud-placeholder.key")
        let coordinatedURL = tempDir.appendingPathComponent("materialized.key")
        let expected = Data("materialized-provider-bytes".utf8)
        try expected.write(to: coordinatedURL)

        let recorder = HookRecorder()
        let hooks = FirmwareFileHooks(
            startAccessing: { _ in
                recorder.record("start")
                return true
            },
            stopAccessing: { _ in
                recorder.record("stop")
            },
            coordinateRead: { _, box, accessor in
                try await FirmwareFileHooks().coordinateRead(coordinatedURL, box) { url in
                    recorder.record("coordinate")
                    recorder.setOffMain(!Thread.isMainThread)
                    return try accessor(url)
                }
            }
        )

        let loaded = try await FirmwareFileAccess.read(requestedURL, limit: 128, hooks: hooks)
        XCTAssertEqual(loaded, expected)
        XCTAssertTrue(recorder.coordinatedOffMainThread, "Coordinated file read must run off the main thread")
        XCTAssertEqual(recorder.events, ["start", "coordinate", "stop"])

        // An accessor already granted by Foundation runs outside the cancelled Swift task.
        let lateHooks = FirmwareFileHooks(coordinateRead: { _, box, accessor in
            box.cancel()
            return try accessor(coordinatedURL)
        })
        do {
            _ = try await FirmwareFileAccess.read(requestedURL, limit: 128, hooks: lateHooks)
            XCTFail("A cancelled coordinator must stop an in-flight read")
        } catch is CancellationError {
            // Expected even though the calling task itself was never cancelled.
        }

        // Error path must still release security-scoped access.
        let errorRecorder = HookRecorder()
        let failingHooks = FirmwareFileHooks(
            startAccessing: { _ in
                errorRecorder.record("start")
                return true
            },
            stopAccessing: { _ in
                errorRecorder.record("stop")
            },
            coordinateRead: { _, _, _ in
                errorRecorder.record("coordinate")
                throw NSError(domain: NSCocoaErrorDomain, code: NSFileReadUnknownError)
            }
        )
        do {
            _ = try await FirmwareFileAccess.read(requestedURL, limit: 128, hooks: failingHooks)
            XCTFail("Expected coordination failure")
        } catch is FirmwareFailure {
            // Expected
        }
        XCTAssertEqual(errorRecorder.events, ["start", "coordinate", "stop"])

        // Cancellation while coordinating cancels cleanly.
        let cancelRecorder = HookRecorder()
        let cancelHooks = FirmwareFileHooks(
            startAccessing: { _ in true },
            stopAccessing: { _ in cancelRecorder.record("stop") },
            coordinateRead: { _, _, _ in
                cancelRecorder.record("started")
                do {
                    try await Task.sleep(for: .seconds(2))
                    cancelRecorder.record("timed out")
                } catch is CancellationError {
                    cancelRecorder.record("worker cancelled")
                }
                return Data()
            }
        )
        let readTask = Task {
            try await FirmwareFileAccess.read(requestedURL, limit: 128, hooks: cancelHooks)
        }
        try await until("Coordination started") {
            cancelRecorder.events.contains("started")
        }
        readTask.cancel()
        do {
            _ = try await readTask.value
            XCTFail("Expected CancellationError")
        } catch is CancellationError {
            XCTAssertEqual(cancelRecorder.events, ["started", "worker cancelled", "stop"])
        }
    }

    // MARK: - Finding 2: BulbRootView Identifiable Firmware Sheet Target & Alert Gating

    func testFirmwareSheetTargetAndAlertGating() {
        let deviceID = mantel.identifier.uuidString
        let first = BulbRootView.FirmwareSheetTarget(deviceID: deviceID)
        let second = BulbRootView.FirmwareSheetTarget(deviceID: deviceID)
        XCTAssertEqual(first.deviceID, deviceID)
        XCTAssertNotEqual(first.id, second.id, "Each presentation target must have a distinct identity")

        XCTAssertTrue(BulbRootView.shouldShowUnavailableAlert(sheet: nil, firmwareTarget: nil, lastError: "Error"))
        XCTAssertFalse(BulbRootView.shouldShowUnavailableAlert(sheet: nil, firmwareTarget: first, lastError: "Error"))
        XCTAssertFalse(BulbRootView.shouldShowUnavailableAlert(sheet: .bulbs, firmwareTarget: nil, lastError: "Error"))
        XCTAssertFalse(BulbRootView.shouldShowUnavailableAlert(sheet: nil, firmwareTarget: nil, lastError: nil))
    }

    // MARK: - Finding 3: Stale CoreBluetooth Callbacks & Prior Cancellation / Timeout Isolation

    func testStaleCallbacksDuringHangupAndCanceledConnectingDoNotTearDownNewConnection() async throws {
        vm.startBLEScan()
        try await until("Bulbs discovered") { vm.bleDevices.count == 2 }
        let link = vm.bleTransport
        let id = mantel.identifier.uuidString

        // 1. Stale didFailToConnect(.operationCancelled) from a canceled connecting attempt must not
        //    tear down a newly started connect attempt for the same bulb.
        radio.hangUp = .unreported
        let holdFirstConnect = mantel.hold("connect")
        let firstTask = Task { try await link.connect(deviceId: id) }
        try await until("First connect in flight") { mantel.before.isEmpty && link.status == .connecting }
        link.disconnect() // Puts mantel into hangingUp and cancels firstTask.
        _ = await firstTask.result
        holdFirstConnect()

        let holdSecondConnect = mantel.hold("connect")
        let secondTask = Task { try await link.connect(deviceId: id) }
        try await until("Second connect started") { link.status == .connecting }

        // Deliver a stale canceled didFailToConnect and stale didDiscoverServices while hanging up.
        link.didFailToConnect(mantel, error: CBError(.operationCancelled))
        link.didDiscoverServices(mantel, error: CBATTError(.unlikelyError))
        XCTAssertEqual(link.status, .connecting, "Stale callbacks during connecting must not abort new attempt")

        try await until("Second connect reached bulb") { mantel.before.isEmpty }
        holdSecondConnect()
        try await secondTask.value
        XCTAssertTrue(link.isConnected)

        // 2. Stale didFailToConnect, stale service/characteristic callbacks after already connected
        //    must be ignored and never tear down the active connection.
        link.didFailToConnect(mantel, error: CBError(.connectionTimeout))
        link.didDiscoverServices(mantel, error: CBATTError(.unlikelyError))
        let foreignService = CBMutableService(type: CBUUID(string: "180A"), primary: true)
        link.didDiscoverCharacteristics(mantel, for: foreignService, error: CBATTError(.unlikelyError))
        let staleStateChar = CBMutableCharacteristic(
            type: CBUUID(string: BulbCoreBridge.stateUUID),
            properties: [.read, .notify],
            value: nil,
            permissions: .readable
        )
        link.didUpdateNotificationState(mantel, for: staleStateChar, error: CBATTError(.unlikelyError))
        link.didUpdateValue(mantel, for: staleStateChar, error: CBATTError(.unlikelyError))
        XCTAssertTrue(link.isConnected, "Stale delegate callbacks must not disrupt active connection")

        // 3. Stale didDisconnect with non-nil error from prior hangup while new attempt is connecting.
        link.disconnect()
        let holdThirdConnect = mantel.hold("connect")
        let thirdTask = Task { try await link.connect(deviceId: id) }
        try await until("Third connect started") { link.status == .connecting }
        link.didDisconnect(mantel, error: CBError(.peripheralDisconnected))
        XCTAssertEqual(link.status, .connecting, "Stale hangup disconnect with error must not abort new connect")
        try await until("Third connect reached bulb") { mantel.before.isEmpty }
        holdThirdConnect()
        try await thirdTask.value
        XCTAssertTrue(link.isConnected)

        radio.hangUp = .reported
        link.disconnect()
        try await isFree(mantel)
    }

    func testPriorCancellationAndTimeoutCannotTearDownNewOperations() async throws {
        try await connectMantel()
        let link = vm.bleTransport
        let id = mantel.identifier.uuidString

        // 1. Canceling a prior connect task cannot tear down a subsequent connect task.
        link.disconnect()
        try await isFree(mantel)
        let holdConnect1 = mantel.hold("connect")
        let connect1 = Task { try await link.connect(deviceId: id) }
        try await until("Connect 1 in flight") { mantel.before.isEmpty && link.status == .connecting }
        connect1.cancel()
        let connect2 = Task { try await link.connect(deviceId: porch.identifier.uuidString) }
        holdConnect1()
        _ = await connect1.result
        try await connect2.value
        XCTAssertTrue(link.isConnected)
        XCTAssertEqual(link.activeDeviceId, porch.identifier.uuidString, "Prior connect cancellation must not tear down new connection")

        // 2. Timeout from an already-completed updateRequest cannot tear down the next updateRequest.
        try await until("Porch clock synced") { porch.isIdle }
        _ = try link.reserveUpdate(porch.identifier.uuidString)
        porch.updateStatus = Data([0xAA])
        let quickDeadline = ContinuousClock.now + .milliseconds(40)
        let firstReply = try await link.updateRequest(nil, until: quickDeadline)
        XCTAssertEqual(firstReply, Data([0xAA]))
        // Start a second request that spans past the first request's deadline.
        let holdSecondRead = porch.hold("read update")
        porch.updateStatus = Data([0xBB])
        let secondRead = Task { try await link.updateRequest(nil, until: ContinuousClock.now + .seconds(2)) }
        try await Task.sleep(for: .milliseconds(70))
        holdSecondRead()
        let secondReply = try await secondRead.value
        XCTAssertEqual(secondReply, Data([0xBB]), "First request's expired deadline must not abort second request")
        link.releaseUpdate()
        try await isFree(porch)

        // 3. Cancelled FirmwareUpdate unwinding late cannot release a subsequent reservation.
        try await connectMantel()
        let imageURL = try makeImageFile()
        let keyURL = try makeKeyFile()
        let responder = try PlatformUpdateResponder()
        responder.attach(to: mantel)

        let update1 = FirmwareUpdate(configuration: fastConfig())
        var pw = "fixture"
        update1.start(link, id: id, image: imageURL, key: keyURL, password: &pw)
        try await until("Update 1 awaiting approval") { update1.awaitingApproval }
        update1.cancel()
        try await until("Update 1 finished") { !update1.running }
        try await isFree(mantel)

        // Now connect again and reserve a brand-new update session; update1 must not touch it.
        mantel.onUpdateRead = nil
        try await connectMantel()
        let (_, token2) = try link.reserveUpdateSession(id)
        mantel.updateStatus = Data([0xCC])
        let status = try await link.updateRequest(nil)
        XCTAssertEqual(status, Data([0xCC]))
        link.releaseUpdate(token: token2)
        try await isFree(mantel)
    }

    // MARK: - Finding 4: Reconnect Exact UUID After .resetting Without Broad Scanning

    func testReconnectAfterBluetoothResetRetrievesExactUUIDWithoutScanning() async throws {
        try porch.change("name Mantel")
        try await connectMantel()
        let id = mantel.identifier.uuidString

        radio.change(to: .resetting)
        try await until("Reset clears cache") { !vm.readyForCommands && vm.bleDevices.isEmpty }
        radio.change(to: .poweredOn)
        try await until("Bluetooth powered back on") { vm.bleStatus == .disconnected }

        XCTAssertTrue(vm.canReconnectBluetooth, "Selected UUID should remain reconnectable after reset")
        let scansBefore = radio.scanCount
        vm.reconnectBluetooth()
        try await until("Reconnected to Mantel without scanning") {
            vm.readyForCommands && vm.activeDeviceId == id
        }
        XCTAssertEqual(radio.scanCount, scansBefore, "Reconnect after reset must not start a broad scan")
        XCTAssertEqual(radio.retrievedIdentifiers, [mantel.identifier])
        XCTAssertEqual(porch.state, .disconnected, "Must not switch to another bulb with the same name")
        XCTAssertFalse(radio.isScanning)
    }

    func testFirmwareUpdateReconnectAfterBluetoothResetRetrievesExactUUIDWithoutScanning() async throws {
        try porch.change("name Mantel")
        let responder = try PlatformUpdateResponder()
        responder.attach(to: mantel)
        try await connectMantel()
        let scansBeforeUpdate = radio.scanCount

        let imageURL = try makeImageFile()
        let keyURL = try makeKeyFile()
        let update = FirmwareUpdate(configuration: fastConfig(reconnectRetry: .milliseconds(40)))
        var pw = "fixture"
        update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &pw)
        try await until("Review ready") { update.awaitingApproval }
        update.approve()
        try await until("Entered post-reboot reconnect") { update.status == "Reconnecting after restart…" }
        radio.change(to: .resetting)
        try await until("Reset invalidated peripheral cache") { vm.bleDevices.isEmpty }
        radio.change(to: .poweredOn)
        try await until("Update confirmed after Bluetooth reset") { !update.running }

        XCTAssertEqual(update.status, "Confirmed firmware 1.2.3. Reconnect to resume controls.")
        XCTAssertEqual(radio.scanCount, scansBeforeUpdate, "OTA reconnect after reset must not scan broadly")
        XCTAssertEqual(radio.retrievedIdentifiers, [mantel.identifier])
        XCTAssertTrue(porch.updateWrites.isEmpty, "Must never write to another bulb")
        try await isFree(mantel)

        // When retrievePeripherals returns nothing, openConnection fails cleanly without scanning or switching.
        radio.change(to: .resetting)
        try await until("Reset") { vm.bleDevices.isEmpty }
        radio.change(to: .poweredOn)
        try await until("Powered on") { vm.bleStatus == .disconnected }
        mantel.canRetrieve = false
        let scansBeforeFail = radio.scanCount
        do {
            try await vm.bleTransport.connect(deviceId: mantel.identifier.uuidString)
            XCTFail("Expected deviceNotFound when exact UUID cannot be retrieved")
        } catch let error as BulbTransportError {
            XCTAssertEqual(error, .deviceNotFound(mantel.identifier.uuidString))
        }
        XCTAssertEqual(radio.scanCount, scansBeforeFail)
        XCTAssertEqual(porch.state, .disconnected)
    }

    // MARK: - Finding 5: Missing Update Guidance, Spurious 0-of-N Progress, Bluetooth-Off Reason

    func testMissingUpdateCharacteristicShowsUSBGuidance() async throws {
        mantel.missing = ["update"]
        try await connectMantel()
        XCTAssertFalse(vm.bleTransport.supportsFirmwareUpdate)

        let imageURL = try makeImageFile()
        let keyURL = try makeKeyFile()
        let update = FirmwareUpdate(configuration: fastConfig())
        var pw = "fixture"
        update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &pw)

        XCTAssertTrue(pw.isEmpty)
        XCTAssertFalse(update.running)
        XCTAssertEqual(update.status, FirmwareUpdate.missingUpdateGuidance)
        XCTAssertTrue(update.status.contains("USB"), update.status)
        XCTAssertTrue(vm.bleTransport.isConnected, "Missing Update characteristic should leave controls connected")
        XCTAssertTrue(mantel.updateWrites.isEmpty)
    }

    func testReviewCancelDisconnectAndBeginRefusalDoNotShowSpuriousZeroOfNProgress() async throws {
        let imageURL = try makeImageFile()
        let keyURL = try makeKeyFile()

        // 1. Cancel during review.
        do {
            let responder = try PlatformUpdateResponder()
            responder.attach(to: mantel)
            try await connectMantel()

            let update = FirmwareUpdate(configuration: fastConfig())
            var pw = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &pw)
            try await until("Review ready") { update.awaitingApproval }
            XCTAssertFalse(update.showsTransferProgress)

            update.cancel()
            try await until("Cancelled") { !update.running }
            XCTAssertNotNil(update.review)
            XCTAssertEqual(update.sent, 0)
            XCTAssertFalse(update.showsTransferProgress, "Review cancel must not show spurious 0 of N progress")
            try await isFree(mantel)
        }

        // 2. Disconnect during review.
        do {
            let responder = try PlatformUpdateResponder()
            responder.attach(to: mantel)
            try await connectMantel()

            let update = FirmwareUpdate(configuration: fastConfig())
            var pw = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &pw)
            try await until("Review ready") { update.awaitingApproval }
            mantel.drop()
            try await until("Disconnected during review") { !update.running }
            XCTAssertEqual(update.sent, 0)
            XCTAssertFalse(update.showsTransferProgress, "Review disconnect must not show spurious 0 of N progress")
            try await isFree(mantel)
        }

        // 3. Begin refusal before any data chunk is sent.
        do {
            let responder = try PlatformUpdateResponder()
            responder.beginRefusalCode = 4 // LowBattery
            responder.attach(to: mantel)
            try await connectMantel()

            let update = FirmwareUpdate(configuration: fastConfig())
            var pw = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &pw)
            try await until("Review ready") { update.awaitingApproval }
            update.approve()
            try await until("Begin refused") { !update.running }
            XCTAssertEqual(update.sent, 0)
            XCTAssertFalse(update.showsTransferProgress, "Pre-transfer Begin failure must not show spurious 0 of N progress")
            try await isFree(mantel)
        }

        // 4. Approved transfer DOES show progress and keeps final N of N visible.
        do {
            let responder = try PlatformUpdateResponder()
            responder.attach(to: mantel)
            try await connectMantel()

            let update = FirmwareUpdate(configuration: fastConfig())
            var pw = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &pw)
            try await until("Review ready") { update.awaitingApproval }
            update.approve()
            try await until("Confirmed") { !update.running }
            XCTAssertEqual(update.sent, update.review?.total)
            XCTAssertTrue(update.showsTransferProgress)
            try await isFree(mantel)
        }
    }

    func testBluetoothPoweredOffDuringReconnectSurfacesReasonAndRecovers() async throws {
        let imageURL = try makeImageFile()
        let keyURL = try makeKeyFile()

        // 1. Bluetooth turned off during reconnect shows clear reason, then recovers when turned back on.
        do {
            let responder = try PlatformUpdateResponder()
            responder.attach(to: mantel)
            try await connectMantel()

            let update = FirmwareUpdate(configuration: fastConfig(reconnectWindow: .seconds(3), reconnectRetry: .milliseconds(40)))
            var pw = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &pw)
            try await until("Review ready") { update.awaitingApproval }
            update.approve()
            try await until("Entered post-reboot reconnect") { update.status == "Reconnecting after restart…" }
            radio.change(to: .poweredOff)

            try await until("Bluetooth-off reason shown during reconnect") {
                update.status.contains("Bluetooth is powered off")
            }
            XCTAssertTrue(update.running)
            XCTAssertEqual(vm.bleStatus, .unavailable("Bluetooth is powered off"))

            radio.change(to: .poweredOn)
            try await until("Recovered and confirmed after Bluetooth turned back on") { !update.running }
            XCTAssertEqual(update.status, "Confirmed firmware 1.2.3. Reconnect to resume controls.")
            try await isFree(mantel)
        }

        // 2. Bluetooth stays powered off through the reconnect window -> final failure retains reason.
        do {
            let responder = try PlatformUpdateResponder()
            responder.attach(to: mantel)
            try await connectMantel()

            let update = FirmwareUpdate(configuration: fastConfig(
                connectTimeout: .milliseconds(50),
                reconnectWindow: .milliseconds(160),
                reconnectRetry: .milliseconds(30)
            ))
            var pw = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &pw)
            try await until("Review ready") { update.awaitingApproval }
            update.approve()
            try await until("Entered post-reboot reconnect") { update.status == "Reconnecting after restart…" }
            radio.change(to: .poweredOff)
            try await until("Reconnect window expired while Bluetooth off") { !update.running }

            XCTAssertTrue(update.status.contains("Bluetooth is powered off"), update.status)
            XCTAssertTrue(update.status.contains("Installation is uncertain"), update.status)
            radio.change(to: .poweredOn)
            try await until("Bluetooth restored for cleanup") { vm.bleStatus == .disconnected }
            try await isFree(mantel)
        }
    }
}
