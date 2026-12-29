import CoreBluetooth
import CryptoKit
import Foundation
import XCTest
@testable import BulbKit

/// Real cryptographic fake bulb update responder speaking the exact `bulb-core::update` wire
/// protocol over `FakeBulb`'s Update characteristic.
@MainActor
private final class FakeUpdateResponder {
    enum Phase: UInt8 {
        case idle = 0
        case receiving = 1
        case restarting = 2
        case trial = 3
    }

    enum Outcome: UInt8 {
        case none = 0
        case kept = 1
        case rolledBack = 2
    }

    enum WireError: UInt8 {
        case unsupported = 1
        case unclaimed = 2
        case badSignature = 3
        case lowBattery = 4
        case busy = 5
        case wrongImage = 6
        case outOfOrder = 7
        case corrupt = 8
        case flash = 9
        case malformed = 10
    }

    // Test-only fixture OpenSSH Ed25519 key (passphrase: "fixture", bcrypt rounds: 1).
    nonisolated static let fixtureKeyPEM = """
    -----BEGIN OPENSSH PRIVATE KEY-----
    b3BlbnNzaC1rZXktdjEAAAAACmFlczI1Ni1jdHIAAAAGYmNyeXB0AAAAGAAAABBzXbJV7i
    D6mrL7SH1HeS+2AAAAAQAAAAEAAAAzAAAAC3NzaC1lZDI1NTE5AAAAIJjEGT8/PWmbARxy
    OQIabwi01ffIG3qYAiLbd/IncPXrAAAAkMcoxfbusXatZZG5XldbHY0NA6/7f6hMfT5qX1
    QUelbYmyvnCMozb+Zq/7laKItdnsK0TVthzBG/piD4itS/39VNAyrsv5WfBDOm5pijbBGA
    QEa0r+5r9ry4tXu3X/Iy3H5GgNkXUyMhmpjBogeNRQcU0okx1mqhksH5ZcGW3aijbgSk/r
    2HadT4duAQHgWY9A==
    -----END OPENSSH PRIVATE KEY-----
    """

    nonisolated static let fixturePublicKeyBytes = Data([
        0x98, 0xc4, 0x19, 0x3f, 0x3f, 0x3d, 0x69, 0x9b,
        0x01, 0x1c, 0x72, 0x39, 0x02, 0x1a, 0x6f, 0x08,
        0xb4, 0xd5, 0xf7, 0xc8, 0x1b, 0x7a, 0x98, 0x02,
        0x22, 0xdb, 0x77, 0xf2, 0x27, 0x70, 0xf5, 0xeb,
    ])

    var ownerPublicKey: Curve25519.Signing.PublicKey
    var phase: Phase = .idle
    var claimed = true
    var error: WireError?
    var outcome: Outcome = .none
    var received: UInt32 = 0
    var maxData: UInt8 = 236
    var slot: UInt8 = 0
    var fwVersion: (UInt8, UInt8, UInt8) = (1, 0, 0)
    var nextFwVersion: (UInt8, UInt8, UInt8) = (1, 2, 3)
    var nonce = Data(repeating: 0, count: 16)
    var imageId = Data(repeating: 0, count: 20)

    var expectedLen: UInt32 = 0
    var expectedDigest = Data()
    var buffer = Data()

    // Fault injection hooks
    var beginRefusal: WireError?
    var installRefusal: WireError?
    var confirmBusyCount = 0
    var confirmRefusal: WireError?
    var postRebootRolledBack = false
    var dropFirstDataAck = false
    var onInstallAccepted: (() -> Void)?
    var onDataWritten: ((Int) -> Void)?

    private var nonceCounter: UInt8 = 1
    private(set) var beginCount = 0
    private(set) var dataWriteCount = 0
    private(set) var installCount = 0
    private(set) var confirmCount = 0

    init(publicKeyBytes: Data = FakeUpdateResponder.fixturePublicKeyBytes) throws {
        ownerPublicKey = try Curve25519.Signing.PublicKey(rawRepresentation: publicKeyBytes)
    }

    func attach(to bulb: FakeBulb) {
        bulb.onUpdateRead = { [weak self] in self?.encodeStatus() ?? Data() }
        bulb.onUpdateWrite = { [weak self] data in self?.handleWrite(data, on: bulb) }
    }

    func encodeStatus() -> Data {
        var out = Data(repeating: 0, count: 52)
        out[0] = 1
        out[1] = phase.rawValue
        out[2] = claimed ? 1 : 0
        out[3] = error?.rawValue ?? 0
        var rx = received.littleEndian
        out.replaceSubrange(4..<8, with: withUnsafeBytes(of: &rx) { Data($0) })
        out[8] = outcome.rawValue
        out[9] = maxData
        out[10] = slot
        out[11] = fwVersion.0
        out[12] = fwVersion.1
        out[13] = fwVersion.2
        out.replaceSubrange(16..<32, with: nonce.prefix(16))
        out.replaceSubrange(32..<52, with: imageId.prefix(20))
        return out
    }

    private func refuse(_ reason: WireError) -> Error {
        error = reason
        return CBATTError(.unlikelyError)
    }

    private func nextNonce() -> Data {
        let byte = nonceCounter
        nonceCounter &+= 1
        if nonceCounter == 0 { nonceCounter = 1 }
        return Data(repeating: byte, count: 16)
    }

    private func handleWrite(_ raw: Data, on bulb: FakeBulb) -> Error? {
        guard raw.count >= 2, raw[0] == 1 else { return refuse(.malformed) }
        let op = raw[1]
        let body = raw.dropFirst(2)
        switch op {
        case 1: // Challenge
            guard body.isEmpty else { return refuse(.malformed) }
            guard claimed else { return refuse(.unclaimed) }
            error = nil
            nonce = nextNonce()
            if phase == .receiving {
                phase = .idle
                received = 0
                buffer.removeAll()
            }
            return nil

        case 2: // Begin
            beginCount += 1
            guard body.count == 4 + 32 + 64 else { return refuse(.malformed) }
            guard claimed else { return refuse(.unclaimed) }
            if let refusal = beginRefusal { return refuse(refusal) }
            guard nonce != Data(repeating: 0, count: 16) else { return refuse(.badSignature) }
            let infoBytes = Data(body.prefix(36))
            let len = infoBytes.withUnsafeBytes { $0.loadUnaligned(as: UInt32.self).littleEndian }
            let digest = Data(infoBytes.dropFirst(4))
            let signature = Data(body.dropFirst(36))
            var signed = Data("christmas-bulb/update/v1".utf8)
            signed.append(nonce)
            signed.append(infoBytes)
            nonce = Data(repeating: 0, count: 16)
            guard ownerPublicKey.isValidSignature(signature, for: signed) else {
                return refuse(.badSignature)
            }
            expectedLen = len
            expectedDigest = digest
            imageId = Data(digest.prefix(20))
            buffer = Data()
            received = 0
            phase = .receiving
            error = nil
            return nil

        case 3: // Data
            guard phase == .receiving, body.count >= 4 else { return refuse(.outOfOrder) }
            let offset = body.withUnsafeBytes { $0.loadUnaligned(as: UInt32.self).littleEndian }
            let chunk = Data(body.dropFirst(4))
            guard offset == received else { return refuse(.outOfOrder) }
            dataWriteCount += 1
            buffer.append(chunk)
            received += UInt32(chunk.count)
            error = nil
            onDataWritten?(Int(received))
            if dropFirstDataAck {
                dropFirstDataAck = false
                // Bulb accepted the bytes, but the ATT write reply is lost.
                return CBATTError(.unlikelyError)
            }
            return nil

        case 4: // Install
            installCount += 1
            guard body.isEmpty, phase == .receiving else { return refuse(.outOfOrder) }
            if let refusal = installRefusal { return refuse(refusal) }
            let digest = Data(SHA256.hash(data: buffer))
            guard UInt32(buffer.count) == expectedLen, digest == expectedDigest else {
                return refuse(.corrupt)
            }
            error = nil
            if postRebootRolledBack {
                phase = .idle
                outcome = .rolledBack
            } else {
                phase = .trial
                outcome = .none
                slot ^= 1
                fwVersion = nextFwVersion
            }
            nonce = Data(repeating: 0, count: 16)
            onInstallAccepted?()
            return nil

        case 5: // Confirm
            confirmCount += 1
            guard body.count == 64 else { return refuse(.malformed) }
            guard claimed else { return refuse(.unclaimed) }
            guard phase == .trial else { return refuse(.outOfOrder) }
            if confirmBusyCount > 0 {
                confirmBusyCount -= 1
                return refuse(.busy)
            }
            if let refusal = confirmRefusal { return refuse(refusal) }
            guard nonce != Data(repeating: 0, count: 16) else { return refuse(.badSignature) }
            var signed = Data("christmas-bulb/confirm/v1".utf8)
            signed.append(nonce)
            signed.append(imageId)
            guard ownerPublicKey.isValidSignature(Data(body), for: signed) else {
                return refuse(.badSignature)
            }
            nonce = Data(repeating: 0, count: 16)
            phase = .idle
            outcome = .kept
            error = nil
            return nil

        case 6: // Cancel
            phase = .idle
            received = 0
            buffer.removeAll()
            error = nil
            return nil

        default:
            return refuse(.malformed)
        }
    }
}

@MainActor
final class FirmwareUpdateTests: XCTestCase {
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
            .appendingPathComponent("bulb-fw-tests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
    }

    override func tearDown() async throws {
        vm.bleTransport.disconnect()
        try? FileManager.default.removeItem(at: tempDir)
        XCTAssertEqual(radio.misuse, [])
    }

    // MARK: - Helpers

    private func makeImageFile(version: String = "1.2.3", bodySize: Int = 520) throws -> URL {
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

    private func makeKeyFile(_ pem: String = FakeUpdateResponder.fixtureKeyPEM) throws -> URL {
        let url = tempDir.appendingPathComponent("owner-\(UUID().uuidString).key")
        try Data(pem.utf8).write(to: url)
        return url
    }

    private func fastConfig(
        requestTimeout: Duration = .milliseconds(120),
        connectTimeout: Duration = .milliseconds(120),
        reconnectWindow: Duration = .seconds(2),
        reconnectRetry: Duration = .milliseconds(15),
        confirmTimeout: Duration? = .milliseconds(600),
        delaySleep: (@Sendable (Duration) async throws -> Void)? = nil
    ) -> FirmwareUpdate.Configuration {
        FirmwareUpdate.Configuration(
            requestTimeout: requestTimeout,
            connectTimeout: connectTimeout,
            reconnectWindow: reconnectWindow,
            reconnectRetry: reconnectRetry,
            confirmTimeout: confirmTimeout,
            delaySleep: delaySleep ?? { _ in try await Task.sleep(for: .milliseconds(5)) }
        )
    }

    private func until(_ message: String, timeout: TimeInterval = 5, file: StaticString = #filePath, line: UInt = #line, _ condition: () throws -> Bool) async throws {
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

    // MARK: - End-to-End Happy Path

    func testRebootBeforeInstallReplyVerifiesOnceOnANewLink() async throws {
        let responder = try FakeUpdateResponder()
        responder.onInstallAccepted = { [weak mantel] in mantel?.drop() }
        responder.attach(to: mantel)
        try await connectMantel()
        let update = FirmwareUpdate(configuration: fastConfig())
        var password = "fixture"
        update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: try makeImageFile(),
                     key: try makeKeyFile(), password: &password)
        try await until("Review ready") { update.awaitingApproval }
        update.approve()
        try await until("Reconnected and confirmed") { !update.running }
        XCTAssertEqual(responder.installCount, 1)
        XCTAssertEqual(responder.outcome, .kept, update.status)
        XCTAssertEqual(responder.confirmCount, 1)
    }

    func testEndToEndOwnerUpdateHappyPath() async throws {
        // Same visible name on a second bulb verifies reconnection pins peripheral UUID, not name.
        try porch.change("name Mantel")
        let responder = try FakeUpdateResponder()
        responder.confirmBusyCount = 2
        responder.attach(to: mantel)
        try await connectMantel()

        let imageURL = try makeImageFile(version: "1.2.3", bodySize: 540)
        let keyURL = try makeKeyFile()
        let update = FirmwareUpdate(configuration: fastConfig())

        var progressHistory: [Int] = []
        let sub = update.$sent.sink { progressHistory.append($0) }
        defer { sub.cancel() }

        var password = "fixture"
        update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
        XCTAssertTrue(password.isEmpty, "Passphrase must be cleared immediately")

        try await until("Review ready") { update.awaitingApproval }
        XCTAssertEqual(update.review?.current, "1.0.0")
        XCTAssertEqual(update.review?.version, "1.2.3")
        XCTAssertEqual(update.review?.downgrade, false)
        XCTAssertEqual(responder.beginCount, 0, "Must not sign or send Begin before approval")

        update.approve()
        try await until("Update finished") { !update.running }

        XCTAssertEqual(update.status, "Confirmed firmware 1.2.3. Reconnect to resume controls.")
        XCTAssertEqual(update.sent, update.review?.total)
        XCTAssertGreaterThan(responder.dataWriteCount, 1)
        XCTAssertEqual(responder.installCount, 1)
        XCTAssertEqual(responder.confirmCount, 3) // 2 Busy + 1 accepted
        XCTAssertEqual(responder.phase, .idle)
        XCTAssertEqual(responder.outcome, .kept)
        XCTAssertTrue(porch.updateWrites.isEmpty, "Must never touch the other bulb")

        // Progress must be strictly monotonic (non-decreasing) and reach total.
        for pair in zip(progressHistory, progressHistory.dropFirst()) {
            XCTAssertLessThanOrEqual(pair.0, pair.1)
        }
        XCTAssertEqual(progressHistory.last, update.review?.total)

        try await isFree(mantel)
        vm.reconnectBluetooth()
        try await until("Controls restored after reconnect") { vm.readyForCommands && vm.activeDeviceId == mantel.identifier.uuidString }
    }

    // MARK: - Common & Boundary MTUs

    func testCommonAndBoundaryMTUs() async throws {
        let imageURL = try makeImageFile(version: "1.2.3", bodySize: 420)
        let keyURL = try makeKeyFile()

        // Passing ATT MTUs: 247 (244), 185 (182), 105 (102 == BEGIN_LEN).
        for withoutResponse in [244, 182, 102] {
            mantel.maxWriteWithResponse = 512
            mantel.maxWriteWithoutResponse = withoutResponse
            mantel.updateWrites.removeAll()
            let responder = try FakeUpdateResponder()
            responder.maxData = UInt8(min(236, (withoutResponse - 6) & ~3))
            responder.attach(to: mantel)
            try await connectMantel()

            let update = FirmwareUpdate(configuration: fastConfig())
            var password = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
            try await until("Review ready for limit \(withoutResponse)") { update.awaitingApproval }
            update.approve()
            try await until("Update confirmed for limit \(withoutResponse)") { !update.running }

            XCTAssertEqual(update.status, "Confirmed firmware 1.2.3. Reconnect to resume controls.", "limit=\(withoutResponse)")
            XCTAssertTrue(
                mantel.updateWrites.allSatisfy { $0.count <= withoutResponse },
                "Every packet must fit in ATT_MTU - 3 (\(withoutResponse))"
            )
            try await isFree(mantel)
        }

        // Failing pre-send MTUs: 104 (101 == BEGIN_LEN - 1) and 23 (20).
        for withoutResponse in [101, 20] {
            mantel.maxWriteWithResponse = 512
            mantel.maxWriteWithoutResponse = withoutResponse
            mantel.updateWrites.removeAll()
            let responder = try FakeUpdateResponder()
            responder.attach(to: mantel)
            try await connectMantel()

            let update = FirmwareUpdate(configuration: fastConfig())
            var password = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
            try await until("Rejected small MTU \(withoutResponse)") { !update.running }

            XCTAssertTrue(update.status.contains("too small"), update.status)
            XCTAssertFalse(update.status.contains("uncertain"), update.status)
            XCTAssertNil(update.review, "Should fail before review")
            XCTAssertEqual(responder.beginCount, 0, "Must never sign on too-small MTU")
            XCTAssertTrue(mantel.updateWrites.isEmpty, "Must not issue Challenge on too-small MTU")
            XCTAssertTrue(vm.bleTransport.isConnected, "Controls stay connected on pre-review failure")
            vm.disconnectBLEDevice()
            try await isFree(mantel)
        }
    }

    func testSmallMTUOnReconnectSurfacesErrorWithoutSpinning() async throws {
        let imageURL = try makeImageFile(version: "1.2.3", bodySize: 320)
        let keyURL = try makeKeyFile()

        // Persistent small MTU after reboot fails quickly with packet-size error instead of spinning.
        mantel.maxWriteWithResponse = 512
        mantel.maxWriteWithoutResponse = 182
        let responder = try FakeUpdateResponder()
        responder.onInstallAccepted = { [weak mantel] in
            mantel?.maxWriteWithoutResponse = 20 // Default ATT MTU 23 after reboot
        }
        responder.attach(to: mantel)
        try await connectMantel()

        let start = ContinuousClock.now
        let update = FirmwareUpdate(configuration: fastConfig(reconnectWindow: .seconds(5), reconnectRetry: .milliseconds(15)))
        var password = "fixture"
        update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
        try await until("Review ready") { update.awaitingApproval }
        update.approve()
        try await until("Small MTU surfaced") { !update.running }

        let elapsed = ContinuousClock.now - start
        XCTAssertLessThan(elapsed, .seconds(2), "Must fail quickly instead of spinning until reconnectWindow")
        XCTAssertTrue(update.status.contains("too small"), update.status)
        XCTAssertTrue(update.status.contains("Installation is uncertain"), update.status)
        XCTAssertEqual(responder.confirmCount, 0, "Must not send Confirm on too-small MTU")
        try await isFree(mantel)

        // Transient small MTU on first reconnect recovers on second reconnect.
        mantel.maxWriteWithResponse = 512
        mantel.maxWriteWithoutResponse = 182
        let recovering = try FakeUpdateResponder()
        var reconnects = 0
        recovering.onInstallAccepted = { [weak mantel] in
            mantel?.maxWriteWithoutResponse = 20
            mantel?.before["find characteristics"] = { proceed in
                reconnects += 1
                proceed(nil)
                if reconnects == 1 {
                    mantel?.before["find characteristics"] = { proceed2 in
                        mantel?.maxWriteWithoutResponse = 182
                        proceed2(nil)
                    }
                }
            }
        }
        recovering.attach(to: mantel)
        try await connectMantel()

        let update2 = FirmwareUpdate(configuration: fastConfig())
        password = "fixture"
        update2.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
        try await until("Review ready") { update2.awaitingApproval }
        update2.approve()
        try await until("Recovered after transient small MTU") { !update2.running }

        XCTAssertEqual(update2.status, "Confirmed firmware 1.2.3. Reconnect to resume controls.")
        try await isFree(mantel)
    }

    // MARK: - Cancellation & Backgrounding Matrix

    func testCancellationAndBackgroundingMatrix() async throws {
        let imageURL = try makeImageFile(version: "1.2.3", bodySize: 540)
        let keyURL = try makeKeyFile()

        // 1. Cancel immediately during key unlock worker.
        do {
            let responder = try FakeUpdateResponder()
            responder.attach(to: mantel)
            try await connectMantel()
            let update = FirmwareUpdate(configuration: fastConfig())
            var password = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
            update.cancel()
            try await until("Worker cancel finished") { !update.running }
            XCTAssertEqual(update.status, "Update cancelled.")
            XCTAssertFalse(update.status.contains("uncertain"))
            XCTAssertEqual(responder.beginCount, 0)
            try await isFree(mantel)
        }

        // 2. approve() + immediate didDisconnect race must NOT overwrite status with "Sending firmware…".
        do {
            let responder = try FakeUpdateResponder()
            responder.attach(to: mantel)
            try await connectMantel()
            let update = FirmwareUpdate(configuration: fastConfig())
            var password = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
            try await until("Review ready") { update.awaitingApproval }
            update.approve()
            mantel.drop()
            // Wait for disconnect callback + task wind-down.
            try await until("Race settled") { !update.running }
            XCTAssertNotEqual(update.status, "Sending firmware…")
            XCTAssertFalse(update.status.contains("uncertain"))
            XCTAssertEqual(responder.beginCount, 0)
            try await isFree(mantel)
        }

        // 3. Cancel mid-transfer (sent < total): no uncertain suffix, bulb freed.
        do {
            let responder = try FakeUpdateResponder()
            responder.attach(to: mantel)
            try await connectMantel()
            let update = FirmwareUpdate(configuration: fastConfig())
            var releaseDataHold: (() -> Void)?
            responder.onDataWritten = { [weak mantel] _ in
                if releaseDataHold == nil {
                    releaseDataHold = mantel?.hold("write update")
                }
            }
            var password = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
            try await until("Review ready") { update.awaitingApproval }
            update.approve()
            try await until("Mid-transfer reached") { update.sent > 0 && releaseDataHold != nil }
            XCTAssertLessThan(update.sent, update.review?.total ?? 0)
            update.cancel()
            releaseDataHold?()
            try await until("Mid-transfer cancel finished") { !update.running }
            XCTAssertEqual(update.status, "Update cancelled.")
            XCTAssertFalse(update.status.contains("uncertain"))
            try await isFree(mantel)
        }

        // 4. Backgrounding during trial appends uncertain suffix and ignores subsequent cancel().
        do {
            let responder = try FakeUpdateResponder()
            var releaseReconnect: (() -> Void)?
            responder.onInstallAccepted = { [weak mantel] in
                releaseReconnect = mantel?.hold("connect")
            }
            responder.attach(to: mantel)
            try await connectMantel()
            let update = FirmwareUpdate(configuration: fastConfig(connectTimeout: .seconds(5)))
            var password = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
            try await until("Review ready") { update.awaitingApproval }
            update.approve()
            try await until("Reconnecting started") { update.status == "Reconnecting after restart…" && releaseReconnect != nil }
            update.cancel("Update stopped when the app left the foreground.")
            update.cancel() // Simulate onDisappear firing right after backgrounding.
            releaseReconnect?()
            try await until("Trial cancel finished") { !update.running }
            XCTAssertTrue(update.status.hasPrefix("Update stopped when the app left the foreground."), update.status)
            XCTAssertTrue(update.status.contains("Installation is uncertain"), update.status)
            try await isFree(mantel)
        }

        // 5. Cancel right as reconnectUpdate completes must NOT overwrite with "Confirming installed image…".
        do {
            let responder = try FakeUpdateResponder()
            let update = FirmwareUpdate(configuration: fastConfig())
            responder.onInstallAccepted = { [weak mantel, weak update] in
                mantel?.before["find characteristics"] = { proceed in
                    proceed(nil)
                    DispatchQueue.main.async {
                        update?.cancel("Update stopped when the app left the foreground.")
                    }
                }
            }
            responder.attach(to: mantel)
            try await connectMantel()
            var password = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
            try await until("Review ready") { update.awaitingApproval }
            update.approve()
            try await until("Post-reconnect cancel finished") { !update.running }
            XCTAssertNotEqual(update.status, "Confirming installed image…")
            XCTAssertTrue(update.status.hasPrefix("Update stopped when the app left the foreground."), update.status)
            XCTAssertTrue(update.status.contains("Installation is uncertain"), update.status)
            try await isFree(mantel)
        }
    }

    // MARK: - Post-Reboot Stall & Retry Recovery

    func testPostRebootStallRecoveryAndBoundedTimeouts() async throws {
        // Production timeout defaults cover 70s post-reboot recovery within 90s reconnect window.
        let defaults = FirmwareUpdate.Configuration()
        XCTAssertEqual(defaults.requestTimeout, .seconds(20))
        XCTAssertEqual(defaults.connectTimeout, .seconds(15))
        XCTAssertEqual(defaults.reconnectWindow, .seconds(90))
        XCTAssertEqual(defaults.reconnectRetry, .seconds(3))

        let imageURL = try makeImageFile(version: "1.2.3", bodySize: 320)
        let keyURL = try makeKeyFile()

        // 1. Stalled connect attempt + stalled GATT write during confirm both recover on retry!
        do {
            let responder = try FakeUpdateResponder()
            var releaseStalledConnect: (() -> Void)?
            var releaseStalledConfirm: (() -> Void)?
            responder.onInstallAccepted = { [weak mantel] in
                // Attempt 1: connect hangs -> bounded by connectTimeout, dropped and retried.
                releaseStalledConnect = mantel?.hold("connect")
                // Attempt 2: connects, read_status succeeds, Challenge write hangs -> bounded by requestTimeout, dropped and retried.
                mantel?.before["read update"] = { proceed in
                    proceed(nil)
                    releaseStalledConfirm = mantel?.hold("write update")
                }
            }
            responder.attach(to: mantel)
            try await connectMantel()

            let update = FirmwareUpdate(configuration: fastConfig(
                requestTimeout: .milliseconds(70),
                connectTimeout: .milliseconds(70),
                reconnectWindow: .seconds(2),
                reconnectRetry: .milliseconds(15),
                confirmTimeout: .milliseconds(500)
            ))
            var password = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
            try await until("Review ready") { update.awaitingApproval }
            update.approve()
            try await until("Recovered across stalled connect and stalled confirm write") { !update.running }

            releaseStalledConnect?()
            releaseStalledConfirm?()
            XCTAssertEqual(update.status, "Confirmed firmware 1.2.3. Reconnect to resume controls.")
            XCTAssertEqual(responder.outcome, .kept)
            try await isFree(mantel)
        }

        // 2. Permanently unreachable bulb after reboot does NOT retry indefinitely.
        do {
            let responder = try FakeUpdateResponder()
            responder.onInstallAccepted = { [weak mantel] in
                func failForever() {
                    mantel?.before["connect"] = { proceed in
                        proceed(CBError(.connectionTimeout))
                        failForever()
                    }
                }
                failForever()
            }
            responder.attach(to: mantel)
            try await connectMantel()

            let update = FirmwareUpdate(configuration: fastConfig(
                requestTimeout: .milliseconds(50),
                connectTimeout: .milliseconds(50),
                reconnectWindow: .milliseconds(120),
                reconnectRetry: .milliseconds(15),
                confirmTimeout: .milliseconds(100)
            ))
            var password = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
            try await until("Review ready") { update.awaitingApproval }
            update.approve()
            try await until("Bounded reconnect window expired") { !update.running }
            mantel.before.removeAll()

            XCTAssertTrue(update.status.contains("Could not reconnect"), update.status)
            XCTAssertTrue(update.status.contains("Installation is uncertain"), update.status)
            try await isFree(mantel)
        }

        // 3. Scaled 70s-from-reboot recovery within 90s reconnect window (1:100 scale: 700ms inside 900ms).
        do {
            let responder = try FakeUpdateResponder()
            var bootAt: ContinuousClock.Instant?
            responder.onInstallAccepted = { [weak mantel] in
                bootAt = ContinuousClock.now
                func failUntilReady() {
                    mantel?.before["connect"] = { proceed in
                        if let bootAt, ContinuousClock.now - bootAt < .milliseconds(500) {
                            proceed(CBError(.connectionTimeout))
                            failUntilReady()
                        } else {
                            proceed(nil)
                        }
                    }
                }
                failUntilReady()
            }
            responder.attach(to: mantel)
            try await connectMantel()

            let update = FirmwareUpdate(configuration: fastConfig(
                requestTimeout: .milliseconds(200),
                connectTimeout: .milliseconds(150),
                reconnectWindow: .milliseconds(900),
                reconnectRetry: .milliseconds(30),
                confirmTimeout: .milliseconds(600)
            ))
            var password = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
            try await until("Review ready") { update.awaitingApproval }
            update.approve()
            try await until("Recovered after prolonged post-reboot window") { !update.running }
            mantel.before.removeAll()

            XCTAssertEqual(update.status, "Confirmed firmware 1.2.3. Reconnect to resume controls.")
            try await isFree(mantel)
        }

        // 4. Mid-send per-request timeout aborts cleanly with clear timeout message.
        do {
            let responder = try FakeUpdateResponder()
            responder.attach(to: mantel)
            try await connectMantel()
            var releaseStalledWrite: (() -> Void)?
            responder.onDataWritten = { [weak mantel] _ in
                if releaseStalledWrite == nil {
                    releaseStalledWrite = mantel?.hold("write update")
                }
            }

            let update = FirmwareUpdate(configuration: fastConfig(requestTimeout: .milliseconds(70)))
            var password = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
            try await until("Review ready") { update.awaitingApproval }
            update.approve()
            try await until("Send timeout aborted cleanly") { !update.running }
            releaseStalledWrite?()

            XCTAssertEqual(update.status, "Bluetooth update timed out.")
            XCTAssertFalse(update.status.contains("uncertain"), update.status)
            try await isFree(mantel)
        }
    }

    // MARK: - Definitive Rollback vs Unconfirmed Trial Refusal

    func testDefinitiveRollbackDoesNotClaimUncertain() async throws {
        let imageURL = try makeImageFile(version: "1.2.3", bodySize: 320)
        let keyURL = try makeKeyFile()

        // Definitive rollback reported by bulb: no contradictory "Installation is uncertain" suffix.
        do {
            let responder = try FakeUpdateResponder()
            responder.postRebootRolledBack = true
            // Status is readable even when this connection cannot write a Confirm.
            let originalLimit = mantel.maxWriteWithoutResponse
            defer { mantel.maxWriteWithoutResponse = originalLimit }
            responder.onInstallAccepted = { [weak mantel] in
                mantel?.maxWriteWithoutResponse = 20
            }
            responder.attach(to: mantel)
            try await connectMantel()

            let update = FirmwareUpdate(configuration: fastConfig())
            var password = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
            try await until("Review ready") { update.awaitingApproval }
            update.approve()
            try await until("Rollback reported") { !update.running }

            XCTAssertTrue(update.status.contains("previous one"), update.status)
            XCTAssertFalse(update.status.contains("Installation is uncertain"), update.status)
            try await isFree(mantel)
        }

        // Post-reboot refusal (BadSignature on Confirm): trial is unconfirmed -> uncertain suffix included.
        do {
            let responder = try FakeUpdateResponder()
            responder.confirmRefusal = .badSignature
            responder.attach(to: mantel)
            try await connectMantel()

            let update = FirmwareUpdate(configuration: fastConfig())
            var password = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
            try await until("Review ready") { update.awaitingApproval }
            update.approve()
            try await until("Confirm refusal reported") { !update.running }

            XCTAssertTrue(update.status.contains("signature"), update.status)
            XCTAssertTrue(update.status.contains("Installation is uncertain"), update.status)
            try await isFree(mantel)
        }
    }

    // MARK: - Mid-Transfer ATT Refusals & Lost-Reply Recovery

    func testMidTransferRefusalsAndLostDataAckRecovery() async throws {
        let imageURL = try makeImageFile(version: "1.2.3", bodySize: 420)
        let keyURL = try makeKeyFile()

        // 1. BadSignature on Begin (wrong owner public key on bulb).
        do {
            var wrongPub = FakeUpdateResponder.fixturePublicKeyBytes
            wrongPub[0] ^= 0xff
            let responder = try FakeUpdateResponder(publicKeyBytes: wrongPub)
            responder.attach(to: mantel)
            try await connectMantel()

            let update = FirmwareUpdate(configuration: fastConfig())
            var password = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
            try await until("Review ready") { update.awaitingApproval }
            update.approve()
            try await until("BadSignature failed") { !update.running }

            XCTAssertTrue(update.status.contains("signature"), update.status)
            XCTAssertFalse(update.status.contains("uncertain"), update.status)
            try await isFree(mantel)
        }

        // 2. LowBattery refusal on Begin.
        do {
            let responder = try FakeUpdateResponder()
            responder.beginRefusal = .lowBattery
            responder.attach(to: mantel)
            try await connectMantel()

            let update = FirmwareUpdate(configuration: fastConfig())
            var password = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
            try await until("Review ready") { update.awaitingApproval }
            update.approve()
            try await until("LowBattery failed") { !update.running }

            XCTAssertTrue(update.status.contains("battery"), update.status)
            XCTAssertFalse(update.status.contains("uncertain"), update.status)
            try await isFree(mantel)
        }

        // 3. Unclaimed bulb rejected before review & signing.
        do {
            let responder = try FakeUpdateResponder()
            responder.claimed = false
            responder.attach(to: mantel)
            try await connectMantel()

            let update = FirmwareUpdate(configuration: fastConfig())
            var password = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
            try await until("Unclaimed failed") { !update.running }

            XCTAssertTrue(update.status.contains("Claim"), update.status)
            XCTAssertFalse(update.status.contains("uncertain"), update.status)
            XCTAssertNil(update.review)
            XCTAssertEqual(responder.beginCount, 0)
            vm.disconnectBLEDevice()
            try await isFree(mantel)
        }

        // 4. Explicit Corrupt refusal on Install must NOT claim "Installation is uncertain".
        do {
            let responder = try FakeUpdateResponder()
            responder.installRefusal = .corrupt
            responder.attach(to: mantel)
            try await connectMantel()

            let update = FirmwareUpdate(configuration: fastConfig())
            var password = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
            try await until("Review ready") { update.awaitingApproval }
            update.approve()
            try await until("Install Corrupt failed") { !update.running }

            XCTAssertTrue(update.status.contains("damaged"), update.status)
            XCTAssertFalse(update.status.contains("uncertain"), update.status)
            try await isFree(mantel)
        }

        // 5. One dropped Data ack recovers cleanly at status.received and confirms!
        do {
            let responder = try FakeUpdateResponder()
            responder.dropFirstDataAck = true
            responder.attach(to: mantel)
            try await connectMantel()

            let update = FirmwareUpdate(configuration: fastConfig())
            var password = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
            try await until("Review ready") { update.awaitingApproval }
            update.approve()
            try await until("Recovered from dropped Data ack") { !update.running }

            XCTAssertEqual(update.status, "Confirmed firmware 1.2.3. Reconnect to resume controls.")
            XCTAssertEqual(responder.outcome, .kept)
            try await isFree(mantel)
        }

        // 6. Mid-send packet-size drop is surfaced immediately instead of swallowed into retries.
        do {
            mantel.maxWriteWithResponse = 512
            mantel.maxWriteWithoutResponse = 182
            let responder = try FakeUpdateResponder()
            responder.onDataWritten = { [weak mantel] _ in
                mantel?.maxWriteWithoutResponse = 20
            }
            responder.attach(to: mantel)
            try await connectMantel()

            let update = FirmwareUpdate(configuration: fastConfig())
            var password = "fixture"
            update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
            try await until("Review ready") { update.awaitingApproval }
            update.approve()
            try await until("Mid-send MTU drop surfaced") { !update.running }

            XCTAssertEqual(update.status, "Bluetooth packet size too small.")
            XCTAssertFalse(update.status.contains("uncertain"), update.status)
            try await isFree(mantel)
        }
    }

    // MARK: - Strict Numeric Version Comparison & Downgrade Flow

    func testIncompleteVersionComparisonCannotReachApproval() throws {
        for json in [
            #"{"kind":"review","current":"1.2.0","version":"1.2.0-rc.1"}"#,
            #"{"kind":"review","current":"1.2.0","downgrade":false}"#,
            #"{"kind":"review","version":"1.2.0","downgrade":true}"#
        ] {
            XCTAssertThrowsError(try FirmwareAction.decode(Data(json.utf8)))
        }
        XCTAssertEqual(try FirmwareAction.decode(Data(#"{"kind":"read"}"#.utf8)).kind, "read")
    }

    func testReleaseCandidateNeedsDowngradeApproval() async throws {
        let responder = try FakeUpdateResponder()
        responder.fwVersion = (1, 2, 0)
        responder.attach(to: mantel)
        try await connectMantel()
        let image = try makeImageFile(version: "1.2.0-rc.1")
        let key = try makeKeyFile()
        let update = FirmwareUpdate(configuration: fastConfig())
        var password = "fixture"
        update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: image, key: key, password: &password)
        try await until("Release candidate review ready") { update.awaitingApproval }
        XCTAssertEqual(update.review?.downgrade, true)
        update.cancel()
        try await until("Review cancelled") { !update.running }
        XCTAssertEqual(responder.beginCount, 0)
        try await isFree(mantel)
    }

    func testNumericVersionDowngradeComparison() async throws {
        // End-to-end downgrade detection: 1.10.0 -> 1.2.0 must flag downgrade and still require approval & confirmation.
        let responder = try FakeUpdateResponder()
        responder.fwVersion = (1, 10, 0)
        responder.nextFwVersion = (1, 2, 0)
        responder.attach(to: mantel)
        try await connectMantel()

        let imageURL = try makeImageFile(version: "1.2.0", bodySize: 320)
        let keyURL = try makeKeyFile()
        let update = FirmwareUpdate(configuration: fastConfig())
        var password = "fixture"
        update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
        try await until("Downgrade review ready") { update.awaitingApproval }

        XCTAssertEqual(update.review?.current, "1.10.0")
        XCTAssertEqual(update.review?.version, "1.2.0")
        XCTAssertEqual(update.review?.downgrade, true)
        XCTAssertEqual(responder.beginCount, 0, "Must never force downgrade without approval")

        update.approve()
        try await until("Downgrade confirmed") { !update.running }
        XCTAssertEqual(update.status, "Confirmed firmware 1.2.0. Reconnect to resume controls.")
        XCTAssertEqual(responder.confirmCount, 1, "Must never bypass confirmation on downgrade")
        try await isFree(mantel)
    }

    // MARK: - State Reset & Pending Debounced Write Cleanup (Finding 7)

    func testStartResetsPriorStateAndViewModelCancelsPendingWrites() async throws {
        let responder = try FakeUpdateResponder()
        responder.attach(to: mantel)
        try await connectMantel()

        // Debounced slider write cancelled cleanly before firmware update sheet reserves radio.
        vm.setBrightness(210, debounced: true)
        vm.prepareForFirmwareUpdate()
        _ = try vm.bleTransport.reserveUpdate(mantel.identifier.uuidString)
        try await Task.sleep(for: .milliseconds(80))
        XCTAssertNil(vm.lastError, "Cancelled debounced write must not raise an error alert")
        vm.bleTransport.releaseUpdate(keepControls: true)

        // FirmwareUpdate.start resets prior review/sent/trial state cleanly even if next start fails.
        let imageURL = try makeImageFile(version: "1.2.3", bodySize: 320)
        let keyURL = try makeKeyFile()
        let update = FirmwareUpdate(configuration: fastConfig())
        var password = "fixture"
        update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
        try await until("First review ready") { update.awaitingApproval }
        update.approve()
        try await until("First update confirmed") { !update.running }
        XCTAssertNotNil(update.review)
        XCTAssertGreaterThan(update.sent, 0)

        // Start again while disconnected -> must reset prior review & sent instead of keeping stale state.
        password = "fixture"
        update.start(vm.bleTransport, id: mantel.identifier.uuidString, image: imageURL, key: keyURL, password: &password)
        XCTAssertNil(update.review)
        XCTAssertEqual(update.sent, 0)
        XCTAssertFalse(update.awaitingApproval)
        XCTAssertFalse(update.running)
        XCTAssertEqual(update.status, BulbTransportError.notConnected.localizedDescription)
    }
}
