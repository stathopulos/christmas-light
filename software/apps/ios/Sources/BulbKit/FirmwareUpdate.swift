import BulbFFI
import Darwin
import Foundation
import SwiftUI
import UniformTypeIdentifiers
#if os(iOS)
import UIKit
#endif

struct FirmwareFailure: LocalizedError {
    let errorDescription: String?
    let uncertain: Bool?
    init(_ reason: String, uncertain: Bool? = nil) {
        errorDescription = reason
        self.uncertain = uncertain
    }
}

struct FirmwareAction: Decodable {
    let kind: String
    let bytes: [UInt8]?
    let current, version, message: String?
    let total, sent, milliseconds: Int?
    let downgrade, uncertain: Bool?

    var isDowngrade: Bool {
        if let downgrade { return downgrade }
        guard let current, let version,
              let cur = FirmwareUpdate.parseNumericVersion(current),
              let next = FirmwareUpdate.parseNumericVersion(version) else {
            return false
        }
        return next < cur
    }
}

final class FileCoordinatorBox: @unchecked Sendable {
    let coordinator = NSFileCoordinator()
    private let lock = NSLock()
    private var cancelled = false

    // Foundation runs the accessor outside the Swift task, including during chunked reads.
    func checkCancellation() throws {
        if lock.withLock({ cancelled }) { throw CancellationError() }
    }

    func cancel() {
        lock.withLock { cancelled = true }
        coordinator.cancel()
    }
}

struct FirmwareFileHooks: Sendable {
    var startAccessing: @Sendable (URL) -> Bool = { $0.startAccessingSecurityScopedResource() }
    var stopAccessing: @Sendable (URL) -> Void = { $0.stopAccessingSecurityScopedResource() }
    var coordinateRead: @Sendable (URL, FileCoordinatorBox, @escaping @Sendable (URL) throws -> Data) async throws -> Data = { url, box, accessor in
        let intent = NSFileAccessIntent.readingIntent(with: url, options: [])
        let queue = OperationQueue()
        queue.qualityOfService = .userInitiated
        return try await withCheckedThrowingContinuation { continuation in
            box.coordinator.coordinate(with: [intent], queue: queue) { error in
                // Read inside the accessor while Foundation guarantees access.
                continuation.resume(with: Result {
                    if let error { throw error }
                    try box.checkCancellation()
                    return try accessor(intent.url)
                })
            }
            // Cancellation may have raced registration of the intent.
            if Task.isCancelled { box.cancel() }
        }
    }
}

enum FirmwareFileAccess {
    static let maxImageBytes = 8 * 1024 * 1024
    static let maxKeyBytes = 64 * 1024

    /// Raw `.key` files are frequently typed as Keynote packages in iOS Files, while `.bin` and
    /// `.json` can map to archive/text types. Include all matching types without allowing folders.
    static var allowedContentTypes: [UTType] {
        var types: [UTType] = [.data, .json]
        for ext in ["bin", "key", "json"] {
            types.append(contentsOf: UTType.types(tag: ext, tagClass: .filenameExtension, conformingTo: nil))
            if let type = UTType(filenameExtension: ext) {
                types.append(type)
            }
        }
        for identifier in ["com.apple.iwork.keynote.key", "com.apple.iwork.keynote.sffkey"] {
            if let type = UTType(identifier) {
                types.append(type)
            }
        }
        var seen = Set<UTType>()
        return types.filter { seen.insert($0).inserted }
    }

    static func read(_ url: URL, limit: Int, hooks: FirmwareFileHooks = FirmwareFileHooks()) async throws -> Data {
        guard url.isFileURL else {
            throw FirmwareFailure("Selected item is not a local file.")
        }
        guard limit > 0 else {
            throw FirmwareFailure("Selected file is empty or too large.")
        }
        let box = FileCoordinatorBox()
        let worker = Task.detached(priority: .userInitiated) {
            try Task.checkCancellation()
            let scoped = hooks.startAccessing(url)
            defer { if scoped { hooks.stopAccessing(url) } }
            try rejectNonRegularLocalItemIfPresent(at: url)
            try Task.checkCancellation()
            do {
                let data = try await hooks.coordinateRead(url, box) { coordinatedURL in
                    try readRegularFile(at: coordinatedURL, limit: limit, box: box)
                }
                try Task.checkCancellation()
                return data
            } catch {
                try Task.checkCancellation()
                if error is FirmwareFailure || error is CancellationError { throw error }
                let nsError = error as NSError
                if nsError.domain == NSCocoaErrorDomain, nsError.code == NSUserCancelledError {
                    throw CancellationError()
                }
                throw FirmwareFailure("Could not open selected file: \(error.localizedDescription)")
            }
        }
        return try await withTaskCancellationHandler {
            try await worker.value
        } onCancel: {
            worker.cancel()
            box.cancel()
        }
    }

    /// Reject already-materialized local directories, packages, and special files (such as FIFOs or
    /// device nodes) before invoking `NSFileCoordinator`, because `NSFileCoordinator` can block
    /// indefinitely on a named pipe. Unmaterialized provider placeholders (`ENOENT`) proceed to
    /// coordinated access and are validated again inside `readRegularFile`.
    private static func rejectNonRegularLocalItemIfPresent(at url: URL) throws {
        let values = try? url.resourceValues(forKeys: [.isDirectoryKey, .isPackageKey])
        if values?.isPackage == true {
            throw FirmwareFailure("Selected item is a package, not a regular file.")
        }
        if values?.isDirectory == true {
            throw FirmwareFailure("Selected item is a folder, not a regular file.")
        }
        var st = stat()
        let rc = url.withUnsafeFileSystemRepresentation { path -> Int32 in
            guard let path else { return -1 }
            return stat(path, &st)
        }
        if rc == 0 {
            let fileType = st.st_mode & S_IFMT
            if fileType == S_IFDIR {
                throw FirmwareFailure("Selected item is a folder, not a regular file.")
            }
            if fileType != S_IFREG {
                throw FirmwareFailure("Selected item is not a regular file.")
            }
        }
    }

    private static func readRegularFile(at url: URL, limit: Int, box: FileCoordinatorBox) throws -> Data {
        guard url.isFileURL else {
            throw FirmwareFailure("Selected item is not a local file.")
        }
        let values = try? url.resourceValues(forKeys: [.isDirectoryKey, .isPackageKey])
        if values?.isPackage == true {
            throw FirmwareFailure("Selected item is a package, not a regular file.")
        }
        if values?.isDirectory == true {
            throw FirmwareFailure("Selected item is a folder, not a regular file.")
        }
        let resolvedValues = try? url.resolvingSymlinksInPath().resourceValues(forKeys: [.isDirectoryKey, .isPackageKey])
        if resolvedValues?.isPackage == true {
            throw FirmwareFailure("Selected item is a package, not a regular file.")
        }
        if resolvedValues?.isDirectory == true {
            throw FirmwareFailure("Selected item is a folder, not a regular file.")
        }

        let fd = url.withUnsafeFileSystemRepresentation { path -> Int32 in
            guard let path else {
                errno = EINVAL
                return -1
            }
            return Darwin.open(path, O_RDONLY | O_NONBLOCK | O_CLOEXEC)
        }
        guard fd >= 0 else {
            switch errno {
            case EISDIR:
                throw FirmwareFailure("Selected item is a folder, not a regular file.")
            case EOPNOTSUPP, ENXIO:
                throw FirmwareFailure("Selected item is not a regular file.")
            default:
                throw FirmwareFailure("Could not open selected file.")
            }
        }
        defer { Darwin.close(fd) }

        var st = stat()
        guard Darwin.fstat(fd, &st) == 0 else {
            throw FirmwareFailure("Could not inspect selected file.")
        }
        let fileType = st.st_mode & S_IFMT
        guard fileType == S_IFREG else {
            if fileType == S_IFDIR {
                throw FirmwareFailure("Selected item is a folder, not a regular file.")
            }
            throw FirmwareFailure("Selected item is not a regular file.")
        }
        if st.st_size <= 0 || st.st_size > Int64(limit) {
            throw FirmwareFailure("Selected file is empty or too large.")
        }

        let maxRead = limit + 1
        var data = Data()
        data.reserveCapacity(min(Int(st.st_size), limit))
        var chunk = [UInt8](repeating: 0, count: min(65_536, maxRead))
        while data.count < maxRead {
            try box.checkCancellation()
            let remaining = maxRead - data.count
            let toRead = min(chunk.count, remaining)
            let count = chunk.withUnsafeMutableBytes { buf -> Int in
                guard let base = buf.baseAddress else { return -1 }
                return Darwin.read(fd, base, toRead)
            }
            if count < 0 {
                if errno == EINTR { continue }
                throw FirmwareFailure("Could not read selected file.")
            }
            if count == 0 { break }
            data.append(contentsOf: chunk[0..<count])
        }
        guard !data.isEmpty, data.count <= limit else {
            throw FirmwareFailure("Selected file is empty or too large.")
        }
        return data
    }
}

// Created on a worker and handed off once to the main actor. No shared calls.
final class FirmwareSession: @unchecked Sendable {
    private let handle: OpaquePointer

    static func create(
        image: URL,
        key: URL,
        password: String,
        limit: Int,
        hooks: FirmwareFileHooks = FirmwareFileHooks()
    ) async throws -> FirmwareSession {
        let firmware = try await FirmwareFileAccess.read(image, limit: FirmwareFileAccess.maxImageBytes, hooks: hooks)
        try Task.checkCancellation()
        let owner = try await FirmwareFileAccess.read(key, limit: FirmwareFileAccess.maxKeyBytes, hooks: hooks)
        try Task.checkCancellation()
        return try await Task.detached(priority: .userInitiated) {
            try Task.checkCancellation()
            return try FirmwareSession(firmware: firmware, owner: owner, password: password, limit: limit)
        }.value
    }

    init(firmware: Data, owner: Data, password: String, limit: Int) throws {
        var secret = Array(password.utf8)
        defer { secret.resetBytes(in: secret.indices) }
        guard let session = firmware.withUnsafeBytes({ image in
            owner.withUnsafeBytes { key in
                bulb_update_start(image.bindMemory(to: UInt8.self).baseAddress, image.count,
                                  key.bindMemory(to: UInt8.self).baseAddress, key.count,
                                  secret, secret.count, limit)
            }
        }) else { throw FirmwareFailure("Could not prepare the update.") }
        handle = session
    }

    deinit { bulb_update_free(handle) }

    @MainActor func step(_ reply: Data?, success: Bool) throws -> FirmwareAction {
        let bytes = reply ?? Data()
        guard let result = bytes.withUnsafeBytes({
            bulb_update_step(handle, success, $0.bindMemory(to: UInt8.self).baseAddress, $0.count)
        }) else { throw FirmwareFailure("Firmware sender stopped.") }
        defer { bulb_string_free(result) }
        return try JSONDecoder().decode(FirmwareAction.self, from: Data(String(cString: result).utf8))
    }
}

@MainActor
final class FirmwareUpdate: ObservableObject {
    struct Configuration {
        var requestTimeout: Duration = .seconds(20)
        var connectTimeout: Duration = .seconds(15)
        var reconnectWindow: Duration = .seconds(90)
        var reconnectRetry: Duration = .seconds(3)
        var confirmTimeout: Duration? = nil
        var delaySleep: @Sendable (Duration) async throws -> Void = { try await Task.sleep(for: $0) }
    }

    static let missingUpdateGuidance =
        "This bulb's firmware does not support Bluetooth updates yet. Connect it over USB to update it first."

    @Published private(set) var status = ""
    @Published private(set) var review: FirmwareAction?
    @Published private(set) var sent = 0
    @Published private(set) var running = false
    @Published private(set) var awaitingApproval = false
    @Published private(set) var transferStarted = false

    var showsTransferProgress: Bool {
        !awaitingApproval && ((transferStarted && running) || sent > 0)
    }

    let configuration: Configuration
    private var task: Task<Void, Never>?
    private var worker: Task<FirmwareSession, Error>?
    private var approval: CheckedContinuation<Void, Error>?
    private var deadline: ContinuousClock.Instant?
    private var trial = false
    private var cancelled = false
    private var link: CoreBluetoothTransport?
    private var reservationToken: UInt64?

    init(configuration: Configuration = Configuration()) {
        self.configuration = configuration
    }

    /// Strictly parse `x.y.z` (ignoring optional `-prerelease`/`+build` suffix), matching `bulb-cli`.
    nonisolated static func parseNumericVersion(_ version: String) -> (UInt8, UInt8, UInt8)? {
        let core = version.split(maxSplits: 1, omittingEmptySubsequences: false) {
            $0 == "-" || $0 == "+"
        }.first ?? ""
        let parts = core.split(separator: ".", omittingEmptySubsequences: false)
        guard parts.count == 3 else { return nil }
        var nums: [UInt8] = []
        nums.reserveCapacity(3)
        for part in parts {
            guard !part.isEmpty,
                  part.unicodeScalars.allSatisfy({ ("0"..."9").contains($0) }),
                  let value = UInt8(part) else {
                return nil
            }
            nums.append(value)
        }
        return (nums[0], nums[1], nums[2])
    }

    func start(_ transport: CoreBluetoothTransport, id: String, image: URL, key: URL, password: inout String) {
        guard !running else { return }
        defer { password = "" }
        review = nil
        sent = 0
        awaitingApproval = false
        transferStarted = false
        trial = false
        deadline = nil
        cancelled = false
        reservationToken = nil
        do {
            let (limit, token) = try transport.reserveUpdateSession(id)
            link = transport
            reservationToken = token
            running = true
            status = "Checking image and unlocking key…"
            let unlock = Task.detached(priority: .userInitiated) { [password] in
                try Task.checkCancellation()
                return try await FirmwareSession.create(image: image, key: key, password: password, limit: limit)
            }
            worker = unlock
            task = Task {
                defer {
                    worker = nil
                    if let token = reservationToken {
                        transport.releaseUpdate(token: token, keepControls: review == nil && !Task.isCancelled)
                        reservationToken = nil
                    }
                    link = nil
                    running = false
                    task = nil
                }
                do {
                    let session = try await unlock.value
                    try Task.checkCancellation()
                    try await drive(session, transport)
                } catch {
                    if !Task.isCancelled { status = error.localizedDescription }
                    let uncertain = (error as? FirmwareFailure)?.uncertain
                        ?? (trial || (review != nil && sent == review?.total))
                    if uncertain {
                        let separator: String
                        if status.isEmpty {
                            separator = ""
                        } else if let last = status.last, ".!?".contains(last) {
                            separator = " "
                        } else {
                            separator = ". "
                        }
                        status += "\(separator)Installation is uncertain. Reconnect to check the version. Unconfirmed trials roll back within five minutes."
                    }
                }
            }
        } catch let error as BulbTransportError where error == .characteristicMissing("Update") {
            status = Self.missingUpdateGuidance
        } catch {
            status = error.localizedDescription
        }
    }

    func cancel(_ reason: String = "Update cancelled.") {
        guard running, !cancelled else { return }
        cancelled = true
        status = reason
        worker?.cancel()
        task?.cancel()
        approval?.resume(throwing: CancellationError())
        approval = nil
        awaitingApproval = false
        if let token = reservationToken {
            link?.releaseUpdate(token: token)
            reservationToken = nil
        }
        link = nil
    }

    func approve() {
        awaitingApproval = false
        approval?.resume()
        approval = nil
    }

    private static func reconnectUnavailableStatus(for reason: String) -> String {
        if reason == "Bluetooth is powered off" {
            return "Bluetooth is powered off. Turn Bluetooth on to reconnect and confirm the update."
        }
        return "\(reason). Waiting to reconnect after restart…"
    }

    private func runDelay(_ duration: Duration, until confirmDeadline: ContinuousClock.Instant?) async throws -> Bool {
        if let confirmDeadline, ContinuousClock.now >= confirmDeadline {
            return false
        }
        let delaySleep = configuration.delaySleep
        let sleepTask = Task { try await delaySleep(duration) }
        var timedOut = false
        let timer: Task<Void, Never>?
        if let confirmDeadline {
            timer = Task { @MainActor in
                do {
                    try await Task.sleep(until: confirmDeadline, clock: .continuous)
                } catch {
                    return
                }
                guard !Task.isCancelled else { return }
                timedOut = true
                sleepTask.cancel()
            }
        } else {
            timer = nil
        }
        defer {
            timer?.cancel()
            sleepTask.cancel()
        }
        do {
            try await withTaskCancellationHandler {
                try await sleepTask.value
            } onCancel: {
                sleepTask.cancel()
            }
            try Task.checkCancellation()
            return true
        } catch {
            try Task.checkCancellation()
            if timedOut { return false }
            throw error
        }
    }

    private func drive(_ session: FirmwareSession, _ transport: CoreBluetoothTransport) async throws {
        #if os(iOS)
        let previousIdleSetting = UIApplication.shared.isIdleTimerDisabled
        defer { UIApplication.shared.isIdleTimerDisabled = previousIdleSetting }
        #endif
        var reply: Data?
        var success = true
        var reconnectEnd: ContinuousClock.Instant?
        var everReconnected = false
        var sawSmallPacketInTrial = false
        while true {
            try Task.checkCancellation()
            let action = try session.step(reply, success: success)
            reply = nil
            success = true
            if let count = action.sent, sent != count { sent = count }
            switch action.kind {
            case "review":
                review = action
                status = "Check both versions before installing."
                awaitingApproval = true
                guard transport.isConnected else { throw BulbTransportError.notConnected }
                transport.onReviewDisconnect = { [weak self] in
                    self?.cancel("Bulb disconnected. Reconnect before installing.")
                }
                do {
                    defer { transport.onReviewDisconnect = nil }
                    try await withCheckedThrowingContinuation { approval = $0 }
                }
                try Task.checkCancellation()
                transferStarted = true
                #if os(iOS)
                UIApplication.shared.isIdleTimerDisabled = true
                #endif
                status = "Sending firmware…"
            case "read", "write":
                if let deadline, ContinuousClock.now >= deadline {
                    if let reconnectEnd, ContinuousClock.now >= reconnectEnd {
                        throw FirmwareFailure("Confirmation timed out.")
                    }
                    transport.disconnect()
                    success = false
                    continue
                }
                let requestLimit: ContinuousClock.Instant
                if let deadline {
                    requestLimit = min(ContinuousClock.now + configuration.requestTimeout, deadline)
                } else {
                    requestLimit = ContinuousClock.now + configuration.requestTimeout
                }
                do {
                    reply = try await transport.updateRequest(action.bytes.map { Data($0) }, until: requestLimit)
                } catch is BluetoothOperationTimedOut {
                    try Task.checkCancellation()
                    if !trial {
                        throw FirmwareFailure("Bluetooth update timed out.")
                    }
                    if let reconnectEnd, ContinuousClock.now >= reconnectEnd {
                        throw FirmwareFailure("Confirmation timed out.")
                    }
                    success = false // Drop stalled post-reboot link so Rust triggers reconnect.
                } catch let failure as FirmwareFailure {
                    try Task.checkCancellation()
                    if !trial {
                        throw failure
                    }
                    if let reconnectEnd, ContinuousClock.now >= reconnectEnd {
                        throw failure
                    }
                    if sawSmallPacketInTrial {
                        throw failure
                    }
                    sawSmallPacketInTrial = true
                    transport.disconnect()
                    success = false
                } catch {
                    try Task.checkCancellation()
                    if !trial, transport.activeDeviceId == nil { throw error }
                    success = false // Let Rust read the refusal, recover a lost reply, or reconnect.
                }
            case "reconnect":
                trial = true
                status = "Reconnecting after restart…"
                let end = reconnectEnd ?? ContinuousClock.now + configuration.reconnectWindow
                reconnectEnd = end
                deadline = nil
                var reconnectedLimit: Int?
                var lastUnavailableReason: String?
                while true {
                    transport.disconnect()
                    if case let .unavailable(reason) = transport.status {
                        lastUnavailableReason = reason
                        status = Self.reconnectUnavailableStatus(for: reason)
                    }
                    guard ContinuousClock.now < end else {
                        if let reason = lastUnavailableReason {
                            throw FirmwareFailure("\(reason). Could not reconnect to this bulb.")
                        }
                        throw FirmwareFailure(everReconnected ? "Confirmation timed out." : "Could not reconnect to this bulb.")
                    }
                    let pauseUntil = min(ContinuousClock.now + configuration.reconnectRetry, end)
                    try await Task.sleep(until: pauseUntil, clock: .continuous)
                    try Task.checkCancellation()
                    if case let .unavailable(reason) = transport.status {
                        lastUnavailableReason = reason
                        status = Self.reconnectUnavailableStatus(for: reason)
                    }
                    guard ContinuousClock.now < end else {
                        if let reason = lastUnavailableReason {
                            throw FirmwareFailure("\(reason). Could not reconnect to this bulb.")
                        }
                        throw FirmwareFailure(everReconnected ? "Confirmation timed out." : "Could not reconnect to this bulb.")
                    }
                    let attemptLimit = min(ContinuousClock.now + configuration.connectTimeout, end)
                    do {
                        reconnectedLimit = try await transport.reconnectUpdate(until: attemptLimit)
                        lastUnavailableReason = nil
                        break
                    } catch let BulbTransportError.bluetoothUnavailable(reason) {
                        try Task.checkCancellation()
                        lastUnavailableReason = reason
                        status = Self.reconnectUnavailableStatus(for: reason)
                    } catch {
                        try Task.checkCancellation()
                        if case let .unavailable(reason) = transport.status {
                            lastUnavailableReason = reason
                            status = Self.reconnectUnavailableStatus(for: reason)
                        } else {
                            lastUnavailableReason = nil
                            status = "Reconnecting after restart…"
                        }
                    }
                }
                try Task.checkCancellation()
                everReconnected = true
                status = "Confirming installed image…"
                if let limit = reconnectedLimit, limit > 0 {
                    var value = UInt32(clamping: limit).littleEndian
                    reply = withUnsafeBytes(of: &value) { Data($0) }
                }
                guard let timeout = action.milliseconds else { throw FirmwareFailure("Missing confirmation deadline.") }
                let confirmDuration = configuration.confirmTimeout ?? .milliseconds(timeout)
                deadline = ContinuousClock.now + confirmDuration
            case "delay":
                guard let delay = action.milliseconds else { throw FirmwareFailure("Missing confirmation delay.") }
                let completed = try await runDelay(.milliseconds(delay), until: deadline)
                if !completed {
                    if let reconnectEnd, ContinuousClock.now >= reconnectEnd {
                        throw FirmwareFailure("Confirmation timed out.")
                    }
                    transport.disconnect()
                }
            case "confirmed":
                status = "Confirmed firmware \(review?.version ?? ""). Reconnect to resume controls."
                return
            default:
                throw FirmwareFailure(
                    action.message ?? "Unexpected firmware sender response.",
                    uncertain: action.uncertain
                )
            }
        }
    }
}

struct FirmwareView: View {
    @ObservedObject var viewModel: BulbViewModel
    let deviceID: String
    @StateObject private var update = FirmwareUpdate()
    @Environment(\.dismiss) private var dismiss
    @Environment(\.scenePhase) private var phase
    @State private var image: URL?
    @State private var key: URL?
    @State private var password = ""
    @State private var selectingKey = false
    @State private var picking = false
    @State private var fileError = ""

    private var isConnectedToTarget: Bool {
        viewModel.bleStatus == .connected
            && viewModel.bleTransport.isConnected
            && viewModel.bleTransport.activeDeviceId == deviceID
    }

    private var supportsFirmwareUpdate: Bool {
        viewModel.bleTransport.supportsFirmwareUpdate
    }

    var body: some View {
        NavigationStack {
            Form {
                Section("Bluetooth bulb") { Text(deviceID).font(.caption.monospaced()) }
                if !update.running && update.review == nil && isConnectedToTarget && supportsFirmwareUpdate {
                    Section("Choose files") {
                        Button(image?.lastPathComponent ?? "Choose trusted app.bin") {
                            selectingKey = false
                            picking = true
                        }
                        Button(key?.lastPathComponent ?? "Choose encrypted OpenSSH key from claim") {
                            selectingKey = true
                            picking = true
                        }
                        SecureField("Key passphrase", text: $password).privacySensitive()
                        if !fileError.isEmpty { Text(fileError) }
                        Button("Check firmware") {
                            if let image, let key {
                                update.start(viewModel.bleTransport, id: deviceID, image: image, key: key, password: &password)
                            }
                        }.disabled(image == nil || key == nil || password.isEmpty)
                    }
                }
                if let info = update.review, let current = info.current, let version = info.version {
                    Section("Firmware") {
                        LabeledContent("Current", value: current)
                        LabeledContent("New", value: version)
                        if update.awaitingApproval {
                            if info.isDowngrade {
                                Text("This firmware is older than the version on the bulb.")
                                    .foregroundStyle(.orange)
                                Button("Downgrade to \(version)", role: .destructive) { update.approve() }
                            } else {
                                Button("Install \(version)") { update.approve() }
                            }
                        } else if update.showsTransferProgress, let total = info.total {
                            ProgressView(value: Double(update.sent), total: Double(total))
                            Text("\(update.sent) of \(total) bytes").monospacedDigit()
                        }
                    }
                }
                Section {
                    if !update.status.isEmpty {
                        Text(update.status)
                    } else if !update.running && update.review == nil && !isConnectedToTarget {
                        Text("Bulb disconnected. Dismiss this sheet and reconnect before updating.")
                    } else if !update.running && update.review == nil && !supportsFirmwareUpdate {
                        Text(FirmwareUpdate.missingUpdateGuidance)
                    } else {
                        Text("Only install a trusted release. The key and passphrase stay on this device.")
                    }
                    if update.running {
                        Text("Keep this app open and the bulb powered until confirmed.")
                        Button("Cancel update", role: .destructive) { update.cancel() }
                    } else {
                        Button("Done") { dismiss() }
                    }
                }
            }
            .navigationTitle("Firmware update")
            .fileImporter(isPresented: $picking, allowedContentTypes: FirmwareFileAccess.allowedContentTypes) { result in
                do {
                    let url = try result.get()
                    if selectingKey { key = url } else { image = url }
                    fileError = ""
                } catch { fileError = "Could not open file. Choose it again in Files." }
            }
        }
        .interactiveDismissDisabled(update.running)
        .onChange(of: phase) { _, next in
            if next == .background {
                password = ""
                update.cancel("Update stopped when the app left the foreground.")
            }
        }
        .onDisappear { password = ""; update.cancel() }
    }
}
