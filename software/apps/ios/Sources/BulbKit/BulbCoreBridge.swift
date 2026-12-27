import BulbFFI
import Foundation

// MARK: - Error Type

public enum BulbCoreError: Error, LocalizedError, Equatable, Sendable {
    case nullOrInvalidUtf8
    case invalidJson(String)
    case protocolError(Int32)
    case notACommand
    case simulatorAllocationFailed
    case unexpectedFrameSize(Int32)
    case rustPanic

    public var errorDescription: String? {
        switch self {
        case .nullOrInvalidUtf8:
            return "Null pointer or invalid UTF-8 crossing Rust FFI"
        case let .invalidJson(detail):
            return "Invalid JSON payload: \(detail)"
        case let .protocolError(code):
            return "BLE GATT protocol error (code \(code))"
        case .notACommand:
            return "Text input is not a BLE GATT write command"
        case .simulatorAllocationFailed:
            return "Failed to allocate Rust VirtualBulb simulator"
        case let .unexpectedFrameSize(n):
            return "Unexpected rendered frame byte length (\(n))"
        case .rustPanic:
            return "Rust FFI boundary caught panic"
        }
    }

    static func fromFfiCode(_ code: Int32) -> BulbCoreError {
        switch code {
        case BULB_ERR_NULL_OR_UTF8:
            return .nullOrInvalidUtf8
        case BULB_ERR_INVALID_JSON:
            return .invalidJson("Rust rejected JSON payload")
        case BULB_ERR_PROTOCOL:
            return .protocolError(code)
        case BULB_ERR_NOT_A_COMMAND:
            return .notACommand
        case BULB_ERR_PANIC:
            return .rustPanic
        default:
            return .protocolError(code)
        }
    }
}

struct BulbDiagnostics: Decodable, Equatable {
    let recovery: Bool
    let token: String?
    let record: String?
}

// MARK: - BulbCoreBridge

/// Thin, safe Swift bridge over the compiled Rust `BulbFFI` static XCFramework.
public enum BulbCoreBridge {
    private static let maxPacketLen = Int(BULB_MAX_PACKET_LEN)
    private static let frameByteCount = Int(BULB_FRAME_BYTES)

    // MARK: Protocol UUIDs (static strings in Rust — never freed)

    public static var serviceUUID: String {
        String(cString: bulb_service_uuid())
    }

    public static var commandUUID: String {
        String(cString: bulb_char_command_uuid())
    }

    public static var stateUUID: String {
        String(cString: bulb_char_state_uuid())
    }

    public static var telemetryUUID: String {
        String(cString: bulb_char_telemetry_uuid())
    }

    public static var frameUUID: String {
        String(cString: bulb_char_frame_uuid())
    }

    static var diagnosticsUUID: String {
        String(cString: bulb_char_diagnostics_uuid())
    }

    static func decodeDiagnostics(_ data: Data) -> BulbDiagnostics? {
        let ptr = data.withUnsafeBytes { bytes in
            bulb_decode_diagnostics_json(bytes.bindMemory(to: UInt8.self).baseAddress, bytes.count)
        }
        guard let json = takeOwnedString(ptr) else { return nil }
        return try? decodeJSON(BulbDiagnostics.self, from: json)
    }

    // MARK: Binary BLE GATT Codec

    /// Encode a `BulbCommand` into raw binary BLE GATT command bytes using Rust `bulb-core`.
    public static func encodeCommand(_ command: BulbCommand) throws -> Data {
        let jsonData = try JSONEncoder().encode(command)
        guard let jsonString = String(data: jsonData, encoding: .utf8) else {
            throw BulbCoreError.nullOrInvalidUtf8
        }

        var buffer = [UInt8](repeating: 0, count: maxPacketLen)
        let written: Int32 = jsonString.withCString { cStr in
            buffer.withUnsafeMutableBufferPointer { outBuf in
                bulb_encode_command_json(cStr, outBuf.baseAddress, outBuf.count)
            }
        }
        guard written >= 0 else {
            throw BulbCoreError.fromFfiCode(written)
        }
        return Data(buffer.prefix(Int(written)))
    }

    /// Decode raw BLE GATT State characteristic bytes into `BulbState`.
    public static func decodeState(_ data: Data) throws -> BulbState {
        guard !data.isEmpty else {
            throw BulbCoreError.protocolError(BULB_ERR_PROTOCOL)
        }
        let ptr: UnsafeMutablePointer<CChar>? = data.withUnsafeBytes { rawBuf in
            guard let base = rawBuf.bindMemory(to: UInt8.self).baseAddress else {
                return nil
            }
            return bulb_decode_state_json(base, rawBuf.count)
        }
        guard let jsonString = takeOwnedString(ptr) else {
            throw BulbCoreError.protocolError(BULB_ERR_PROTOCOL)
        }
        return try decodeJSON(BulbState.self, from: jsonString)
    }

    /// Decode raw BLE GATT Telemetry characteristic bytes into `DeviceTelemetry`.
    public static func decodeTelemetry(_ data: Data) throws -> DeviceTelemetry {
        guard !data.isEmpty else {
            throw BulbCoreError.protocolError(BULB_ERR_PROTOCOL)
        }
        let ptr: UnsafeMutablePointer<CChar>? = data.withUnsafeBytes { rawBuf in
            guard let base = rawBuf.bindMemory(to: UInt8.self).baseAddress else {
                return nil
            }
            return bulb_decode_telemetry_json(base, rawBuf.count)
        }
        guard let jsonString = takeOwnedString(ptr) else {
            throw BulbCoreError.protocolError(BULB_ERR_PROTOCOL)
        }
        return try decodeJSON(DeviceTelemetry.self, from: jsonString)
    }

    /// Parse a `bulb_core::text_cmd` line into raw BLE GATT command bytes, or `nil` if non-command / error.
    public static func parseTextCommandToGatt(_ line: String, state: BulbState? = nil) -> Data? {
        let stateJson: String?
        if let state {
            if let data = try? JSONEncoder().encode(state) {
                stateJson = String(data: data, encoding: .utf8)
            } else {
                stateJson = nil
            }
        } else {
            stateJson = nil
        }

        var buffer = [UInt8](repeating: 0, count: maxPacketLen)
        let written: Int32 = line.withCString { linePtr in
            buffer.withUnsafeMutableBufferPointer { outBuf in
                if let stateJson {
                    return stateJson.withCString { statePtr in
                        bulb_parse_text_cmd_to_gatt(linePtr, statePtr, outBuf.baseAddress, outBuf.count)
                    }
                } else {
                    return bulb_parse_text_cmd_to_gatt(linePtr, nil, outBuf.baseAddress, outBuf.count)
                }
            }
        }
        guard written >= 0 else {
            return nil
        }
        return Data(buffer.prefix(Int(written)))
    }

    /// What `snapshot` becomes once the bulb has handled `command`, according to Rust.
    static func apply(_ command: BulbCommand, to snapshot: BulbSnapshot, nowMs: UInt64) throws -> BulbSnapshot {
        try apply(packet: encodeCommand(command), to: snapshot, nowMs: nowMs)
    }

    static func apply(packet data: Data, to snapshot: BulbSnapshot, nowMs: UInt64) throws -> BulbSnapshot {
        let packet = [UInt8](data)
        let json = String(decoding: try JSONEncoder().encode(snapshot), as: UTF8.self)
        guard let result = takeOwnedString(bulb_snapshot_apply_json(json, nowMs, packet, packet.count)) else {
            throw BulbCoreError.protocolError(BULB_ERR_PROTOCOL)
        }
        return try decodeJSON(BulbSnapshot.self, from: result)
    }

    // MARK: 60fps Pattern Engine & Color Utilities

    /// Render a 9-LED frame from `BulbState` at `timeMs` in daisy-chain wire order (`0..8` = LED9..LED1).
    public static func renderFrame(
        state: BulbState,
        timeMs: UInt64,
        identify: Bool = false,
        fadeScale: UInt8 = 255
    ) throws -> [Rgbw] {
        let jsonData = try JSONEncoder().encode(state)
        guard let jsonString = String(data: jsonData, encoding: .utf8) else {
            throw BulbCoreError.nullOrInvalidUtf8
        }

        var raw = [UInt8](repeating: 0, count: frameByteCount)
        let written: Int32 = jsonString.withCString { cStr in
            raw.withUnsafeMutableBufferPointer { outBuf in
                bulb_render_frame_json(cStr, timeMs, identify, fadeScale, outBuf.baseAddress)
            }
        }
        guard written == Int32(frameByteCount) else {
            if written < 0 {
                throw BulbCoreError.fromFfiCode(written)
            }
            throw BulbCoreError.unexpectedFrameSize(written)
        }
        return unpackFrameBytes(raw)
    }

    /// Blend an RGBW pixel into normalized sRGB `(0...1)` preview components via Rust.
    public static func rgbwToPreviewColor(_ color: Rgbw) -> (r: Double, g: Double, b: Double) {
        var rgb = [UInt8](repeating: 0, count: 3)
        rgb.withUnsafeMutableBufferPointer { buf in
            bulb_rgbw_to_srgb_preview(color.r, color.g, color.b, color.w, buf.baseAddress)
        }
        return (
            r: Double(rgb[0]) / 255.0,
            g: Double(rgb[1]) / 255.0,
            b: Double(rgb[2]) / 255.0
        )
    }

    static func pickerRGB(_ color: Rgbw) -> (r: Double, g: Double, b: Double) {
        let packed = bulb_picker_preview(color.r, color.g, color.b, color.w)
        return (Double(packed >> 16) / 255, Double(packed >> 8 & 255) / 255, Double(packed & 255) / 255)
    }

    static func pickerHSV(_ color: Rgbw) -> PickerHSV {
        let packed = bulb_rgb_to_hsv(color.r, color.g, color.b)
        return PickerHSV(h: UInt16(packed >> 16), s: UInt8(packed >> 8 & 255), v: UInt8(packed & 255))
    }

    static func pickerColor(_ hsv: PickerHSV, white: UInt8) -> Rgbw {
        let packed = bulb_hsv_to_rgb(hsv.h, hsv.s, hsv.v)
        return Rgbw(r: UInt8(packed >> 16), g: UInt8(packed >> 8 & 255), b: UInt8(packed & 255), w: white)
    }

    /// Convert a color temperature in Kelvin (`1800...6500`) to `Rgbw` via Rust.
    public static func kelvinToRgbw(_ kelvin: UInt16) -> Rgbw {
        var raw = [UInt8](repeating: 0, count: 4)
        raw.withUnsafeMutableBufferPointer { buf in
            bulb_kelvin_to_rgbw(kelvin, buf.baseAddress)
        }
        return Rgbw(r: raw[0], g: raw[1], b: raw[2], w: raw[3])
    }

    /// Fetch the curated festive palette swatches directly from Rust `PALETTE_SWATCHES`.
    public static func paletteSwatches() -> [Rgbw] {
        guard let json = takeOwnedString(bulb_palette_swatches_json()),
              let decoded = try? decodeJSON([Rgbw].self, from: json), decoded.count == 18
        else {
            return Array(repeating: .warmWhite, count: 18)
        }
        return decoded
    }

    /// Fetch `BuiltinPattern::default_params()` directly from Rust.
    public static func defaultPatternParams(for pattern: BuiltinPattern) -> PatternParams {
        guard let json = takeOwnedString(bulb_default_pattern_params_json(pattern.patternID)),
              let decoded = try? decodeJSON(PatternParams.self, from: json)
        else {
            return PatternParams(speed: 128, intensity: 180, primary: .warmWhite, secondary: .black)
        }
        return decoded
    }

    // MARK: Hex Utilities

    public static func dataToHex(_ data: Data) -> String {
        data.map { String(format: "%02x", $0) }.joined()
    }

    public static func hexToData(_ hex: String) -> Data? {
        let cleaned = hex.trimmingCharacters(in: .whitespacesAndNewlines)
            .replacingOccurrences(of: "0x", with: "")
            .replacingOccurrences(of: " ", with: "")
        guard cleaned.count % 2 == 0 else { return nil }
        var bytes = [UInt8]()
        bytes.reserveCapacity(cleaned.count / 2)
        var idx = cleaned.startIndex
        while idx < cleaned.endIndex {
            let next = cleaned.index(idx, offsetBy: 2)
            guard let byte = UInt8(cleaned[idx..<next], radix: 16) else {
                return nil
            }
            bytes.append(byte)
            idx = next
        }
        return Data(bytes)
    }

    // MARK: Internal Helpers

    fileprivate static func takeOwnedString(_ ptr: UnsafeMutablePointer<CChar>?) -> String? {
        guard let ptr else { return nil }
        defer { bulb_string_free(ptr) }
        return String(cString: ptr)
    }

    fileprivate static func decodeJSON<T: Decodable>(_ type: T.Type, from json: String) throws -> T {
        guard let data = json.data(using: .utf8) else {
            throw BulbCoreError.nullOrInvalidUtf8
        }
        do {
            return try JSONDecoder().decode(type, from: data)
        } catch {
            throw BulbCoreError.invalidJson(error.localizedDescription)
        }
    }

    fileprivate static func unpackFrameBytes(_ raw: [UInt8]) -> [Rgbw] {
        var pixels = [Rgbw]()
        pixels.reserveCapacity(BulbHardware.ledCount)
        for i in 0..<BulbHardware.ledCount {
            let base = i * 4
            pixels.append(Rgbw(r: raw[base], g: raw[base + 1], b: raw[base + 2], w: raw[base + 3]))
        }
        return pixels
    }
}

// MARK: - BulbSnapshot

/// A bulb as the app knows it: its last reports, and the fade and identify flash that reports leave
/// out. Times are on the preview clock, and zero when there is no fade or flash.
struct BulbSnapshot: Codable, Equatable, Sendable {
    var state = BulbState()
    var telemetry = DeviceTelemetry()
    var presets = Array(repeating: PresetSlot(), count: BulbHardware.presetCount)
    var fadeUntilMs: UInt64 = 0
    var fadeTotalMs: UInt64 = 0
    var identifyUntilMs: UInt64 = 0

    private enum CodingKeys: String, CodingKey {
        case state, telemetry, presets
        case fadeUntilMs = "fade_until_ms"
        case fadeTotalMs = "fade_total_ms"
        case identifyUntilMs = "identify_until_ms"
    }

    /// Like `VirtualBulb::current_fade_scale`.
    func fadeScale(atMs ms: UInt64) -> UInt8 {
        if telemetry.isSleeping { return 0 }
        guard fadeTotalMs > 0 else { return 255 }
        let remaining = fadeUntilMs > ms ? fadeUntilMs - ms : 0
        return UInt8(min(remaining * 255 / fadeTotalMs, 255))
    }

    mutating func clearFade() {
        fadeUntilMs = 0
        fadeTotalMs = 0
    }
}

// MARK: - RustVirtualBulb (Opaque Handle Wrapper)

/// Safe, thread-safe Swift wrapper around Rust's opaque `BulbSim` (`bulb_core::VirtualBulb`).
public final class RustVirtualBulb: @unchecked Sendable {
    private let lock = NSLock()
    private let pointer: OpaquePointer

    public init(name: String? = nil) {
        let rawPtr: OpaquePointer?
        if let name, !name.isEmpty {
            rawPtr = name.withCString { bulb_sim_new($0) }
        } else {
            rawPtr = bulb_sim_new(nil)
        }
        guard let rawPtr else {
            fatalError("bulb_sim_new returned NULL")
        }
        self.pointer = rawPtr
    }

    deinit {
        bulb_sim_free(pointer)
    }

    /// Write raw binary BLE GATT Command characteristic bytes to this virtual bulb.
    public func writeGatt(_ data: Data) throws {
        lock.lock()
        defer { lock.unlock() }
        let code: Int32 = data.withUnsafeBytes { rawBuf in
            guard let base = rawBuf.bindMemory(to: UInt8.self).baseAddress else {
                return BULB_ERR_NULL_OR_UTF8
            }
            return bulb_sim_write_gatt(pointer, base, rawBuf.count)
        }
        guard code == 0 else {
            throw BulbCoreError.fromFfiCode(code)
        }
    }

    /// Read raw binary BLE GATT State characteristic bytes from this virtual bulb.
    public func readStateGatt() throws -> Data {
        lock.lock()
        defer { lock.unlock() }
        var buffer = [UInt8](repeating: 0, count: Int(BULB_MAX_PACKET_LEN))
        let written: Int32 = buffer.withUnsafeMutableBufferPointer { outBuf in
            bulb_sim_read_state_gatt(pointer, outBuf.baseAddress, outBuf.count)
        }
        guard written >= 0 else {
            throw BulbCoreError.fromFfiCode(written)
        }
        return Data(buffer.prefix(Int(written)))
    }

    /// Read raw binary BLE GATT Telemetry characteristic bytes from this virtual bulb.
    public func readTelemetryGatt() throws -> Data {
        lock.lock()
        defer { lock.unlock() }
        var buffer = [UInt8](repeating: 0, count: Int(BULB_MAX_PACKET_LEN))
        let written: Int32 = buffer.withUnsafeMutableBufferPointer { outBuf in
            bulb_sim_read_telemetry_gatt(pointer, outBuf.baseAddress, outBuf.count)
        }
        guard written >= 0 else {
            throw BulbCoreError.fromFfiCode(written)
        }
        return Data(buffer.prefix(Int(written)))
    }

    /// Zero-allocation 60fps frame render directly from Rust simulator state at `timeMs`.
    public func renderFrame(timeMs: UInt64) -> [Rgbw] {
        lock.lock()
        defer { lock.unlock() }
        var raw = [UInt8](repeating: 0, count: Int(BULB_FRAME_BYTES))
        let written: Int32 = raw.withUnsafeMutableBufferPointer { outBuf in
            bulb_sim_render_frame(pointer, timeMs, outBuf.baseAddress)
        }
        guard written == Int32(BULB_FRAME_BYTES) else {
            return Array(repeating: .black, count: BulbHardware.ledCount)
        }
        return BulbCoreBridge.unpackFrameBytes(raw)
    }

    /// Advance the simulator clock, sleep timers, fade-out, schedule, and battery model.
    public func tick(deltaMs: UInt64) {
        lock.lock()
        defer { lock.unlock() }
        bulb_sim_tick(pointer, deltaMs)
    }

    /// Override simulated battery voltage in millivolts (`2400...4250`).
    public func setBatteryMv(_ mv: UInt16) {
        lock.lock()
        defer { lock.unlock() }
        bulb_sim_set_battery_mv(pointer, mv)
    }

    /// Toggle simulated USB-C BQ25302 charging state.
    public func setCharging(_ charging: Bool) {
        lock.lock()
        defer { lock.unlock() }
        bulb_sim_set_charging(pointer, charging)
    }

    /// Simulate pressing physical button SW1 (IO9).
    public func pressButton() {
        lock.lock()
        defer { lock.unlock() }
        bulb_sim_press_button(pointer)
    }

    /// Read canonical `BulbState` JSON directly from the simulator.
    public func state() throws -> BulbState {
        lock.lock()
        defer { lock.unlock() }
        guard let json = BulbCoreBridge.takeOwnedString(bulb_sim_state_json(pointer)) else {
            throw BulbCoreError.nullOrInvalidUtf8
        }
        return try BulbCoreBridge.decodeJSON(BulbState.self, from: json)
    }

    /// Read live `DeviceTelemetry` JSON directly from the simulator.
    public func telemetry() throws -> DeviceTelemetry {
        lock.lock()
        defer { lock.unlock() }
        guard let json = BulbCoreBridge.takeOwnedString(bulb_sim_telemetry_json(pointer)) else {
            throw BulbCoreError.nullOrInvalidUtf8
        }
        return try BulbCoreBridge.decodeJSON(DeviceTelemetry.self, from: json)
    }

    /// Read the 8 `PresetSlot` entries from the simulator.
    public func presets() throws -> [PresetSlot] {
        lock.lock()
        defer { lock.unlock() }
        guard let json = BulbCoreBridge.takeOwnedString(bulb_sim_presets_json(pointer)) else {
            throw BulbCoreError.nullOrInvalidUtf8
        }
        return try BulbCoreBridge.decodeJSON([PresetSlot].self, from: json)
    }

    /// Everything about the simulator at once, with times relative to `nowMs`.
    func snapshot(nowMs: UInt64) throws -> BulbSnapshot {
        lock.lock()
        defer { lock.unlock() }
        guard let json = BulbCoreBridge.takeOwnedString(bulb_sim_snapshot_json(pointer, nowMs)) else {
            throw BulbCoreError.nullOrInvalidUtf8
        }
        return try BulbCoreBridge.decodeJSON(BulbSnapshot.self, from: json)
    }

    /// Execute any shared `bulb_core::text_cmd` line against this simulator.
    public func execTextCommand(_ line: String) throws -> TextResult {
        lock.lock()
        defer { lock.unlock() }
        let ptr: UnsafeMutablePointer<CChar>? = line.withCString { cStr in
            bulb_sim_exec_text_cmd(pointer, cStr)
        }
        guard let json = BulbCoreBridge.takeOwnedString(ptr) else {
            throw BulbCoreError.nullOrInvalidUtf8
        }
        return try BulbCoreBridge.decodeJSON(TextResult.self, from: json)
    }
}
