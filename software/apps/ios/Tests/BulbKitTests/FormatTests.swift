import Foundation
import XCTest
@testable import BulbKit

/// Packets and hub messages from earlier versions, read into the app's models.
/// See `crates/bulb-testkit/fixtures/README.md`.
final class FormatTests: XCTestCase {
    func testDiagnostics() throws {
        try forEach("diagnostics.json", "uuid") { name, id in
            XCTAssertEqual(.string(BulbCoreBridge.diagnosticsUUID), id, name)
        }
        try forEach("diagnostics.json", "diagnostics") { name, packet in
            let data = try packet.bytes()
            let info = try XCTUnwrap(BulbCoreBridge.decodeDiagnostics(data))
            let expected = packet["value"]
            XCTAssertEqual(.bool(info.recovery), expected["recovery"], name)
            XCTAssertEqual(info.record.map(JSON.string) ?? .null, expected["record"], name)
            XCTAssertEqual(info.token.map(JSON.string) ?? .null, expected["event_id"], name)
            XCTAssertEqual(BulbCoreBridge.decodeDiagnostics(data + Data([255, 1])), info)
            XCTAssertNil(BulbCoreBridge.decodeDiagnostics(data.dropLast()))
        }
    }

    func testStatesAndTelemetryKeepTheirMeaning() throws {
        try forEach("bluetooth.json", "states") { name, packet in
            let state = try BulbCoreBridge.decodeState(packet.bytes())
            try check(name, packet["value"], state)
        }
        try forEach("bluetooth.json", "telemetry") { name, packet in
            let telemetry = try BulbCoreBridge.decodeTelemetry(packet.bytes())
            try check(name, packet["value"], telemetry)
        }
    }

    /// An earlier bulb reads the fields it knows from the start of the packet.
    func testCommandsStillWorkOnEarlierBulbs() throws {
        try forEach("bluetooth.json", "commands") { name, packet in
            let command = try packet["value"].decode(BulbCommand.self)
            let sent = try BulbCoreBridge.encodeCommand(command)
            let old = try packet.bytes()
            XCTAssert(sent.starts(with: old), "\(name) is now sent as \(BulbCoreBridge.dataToHex(sent))\n\(Self.advice)")
        }
    }

    func testEarlierBulbsAreFound() throws {
        let ids = [
            "service": BulbCoreBridge.serviceUUID,
            "command": BulbCoreBridge.commandUUID,
            "state": BulbCoreBridge.stateUUID,
            "telemetry": BulbCoreBridge.telemetryUUID,
            "frame": BulbCoreBridge.frameUUID,
        ]
        try forEach("bluetooth.json", "uuids") { name, id in
            try check(name, id, ids)
        }
    }

    func testHubMessagesKeepTheirMeaning() throws {
        try forEach("hub.json", "from_hub") { name, message in
            // A later hub adds fields that this app has to ignore.
            let later = message.description.replacing("{", with: #"{"added_later":[1],"#)
            for text in [message.description, later] {
                let read = try JSONDecoder().decode(WsServerMessageWire.self, from: Data(text.utf8))
                try check(name, message, read)
            }
        }
    }

    private func check(_ name: String, _ message: JSON, _ read: WsServerMessageWire) throws {
        switch read {
        case let .devices(devices):
            for (bulb, old) in zip(devices, message["devices"].list) {
                XCTAssertEqual(.string(bulb.id), old["id"], name)
                XCTAssertEqual(.string(bulb.name), old["name"], name)
                try check(name, old["state"], bulb.state)
                try check(name, old["telemetry"], bulb.telemetry)
            }
            XCTAssertEqual(devices.count, message["devices"].list.count, name)
        case let .gattNotify(deviceId, charName, hex, _):
            XCTAssertEqual(.string(deviceId), message["device_id"], name)
            XCTAssertEqual(.string(charName), message["char"], name)
            XCTAssertEqual(.string(hex), message["hex"], name)
        case let .textResult(deviceId, result):
            XCTAssertEqual(.string(deviceId), message["device_id"], name)
            let old = message["result"] // The app doesn't read its frame.
            XCTAssertEqual(.bool(result.ok), old["ok"], name)
            XCTAssertEqual(.string(result.message), old["message"], name)
            XCTAssertEqual(result.gattHex.map(JSON.string) ?? .null, old["gatt_hex"], name)
            try check(name, old["state"], result.state)
            try check(name, old["telemetry"], result.telemetry)
        case .pong:
            XCTAssertEqual(message["type"], .string("pong"), name)
        case let .error(deviceId, text, _):
            XCTAssertEqual(deviceId.map(JSON.string) ?? .null, message["device_id"], name)
            XCTAssertEqual(.string(text), message["message"], name)
        case .unknown:
            XCTFail("\(name) isn't recognized")
        }
    }

    /// A later bulb adds fields at the end of a packet.
    func testLaterPacketsAreUnderstood() throws {
        let bulb = RustVirtualBulb()
        let added = Data([1, 2, 3])
        XCTAssertEqual(try BulbCoreBridge.decodeState(bulb.readStateGatt() + added), try bulb.state())
        XCTAssertEqual(try BulbCoreBridge.decodeTelemetry(bulb.readTelemetryGatt() + added), try bulb.telemetry())
    }

    /// A later hub may send messages that this app doesn't know. They are not errors.
    func testLaterHubMessagesAreIgnored() throws {
        let later = JSON.object(["type": .string("added_later")])
        guard case .unknown = try later.decode(WsServerMessageWire.self) else {
            return XCTFail("expected an unknown message")
        }
    }

    /// Run `body` on every entry of the list `key` in `file`, from every version that has one.
    private func forEach(_ file: String, _ key: String, _ body: (String, JSON) throws -> Void) throws {
        let versions = URL(filePath: #filePath).appending(path: "../../../../../crates/bulb-testkit/fixtures").standardized
        var count = 0
        for version in try FileManager.default.contentsOfDirectory(atPath: versions.path(percentEncoded: false)) {
            guard let data = try? Data(contentsOf: versions.appending(path: "\(version)/\(file)")) else { continue }
            for (index, value) in try JSONDecoder().decode(JSON.self, from: data)[key].list.enumerated() {
                let name = "\(version)/\(file) \(key)[\(index)]"
                do { try body(name, value) } catch { XCTFail("\(name) can't be read: \(error)\n\(Self.advice)") }
                count += 1
            }
        }
        XCTAssertGreaterThan(count, 0, "no \(key) in \(versions.path())/*/\(file)")
    }

    private static let advice = "Don't edit the fixture. See software/crates/bulb-testkit/fixtures/README.md"

    /// Everything in `old` must still be in `new`, under the same name. Later versions may add more.
    private func check(_ name: String, _ old: JSON, _ new: some Encodable) throws {
        let new = try JSONDecoder().decode(JSON.self, from: JSONEncoder().encode(new))
        let changes = old.changes(in: new)
        XCTAssert(changes.isEmpty, "\(name)\n\(changes.joined(separator: "\n"))\n\(Self.advice)")
    }
}

private enum JSON: Codable, Equatable, CustomStringConvertible {
    case null
    case bool(Bool)
    case number(UInt64)
    case string(String)
    case array([JSON])
    case object([String: JSON])

    init(from decoder: Decoder) throws {
        let value = try decoder.singleValueContainer()
        self = if value.decodeNil() {
            .null
        } else if let bool = try? value.decode(Bool.self) {
            .bool(bool)
        } else if let number = try? value.decode(UInt64.self) {
            .number(number)
        } else if let string = try? value.decode(String.self) {
            .string(string)
        } else if let array = try? value.decode([JSON].self) {
            .array(array)
        } else {
            .object(try value.decode([String: JSON].self))
        }
    }

    func encode(to encoder: Encoder) throws {
        var container = encoder.singleValueContainer()
        switch self {
        case .null: try container.encodeNil()
        case let .bool(value): try container.encode(value)
        case let .number(value): try container.encode(value)
        case let .string(value): try container.encode(value)
        case let .array(value): try container.encode(value)
        case let .object(value): try container.encode(value)
        }
    }

    subscript(key: String) -> JSON {
        if case let .object(fields) = self { fields[key] ?? .null } else { .null }
    }

    var list: [JSON] {
        if case let .array(list) = self { list } else { [] }
    }

    func decode<T: Decodable>(_ type: T.Type) throws -> T {
        try JSONDecoder().decode(type, from: JSONEncoder().encode(self))
    }

    /// The bytes of a recorded packet.
    func bytes() throws -> Data {
        try XCTUnwrap(BulbCoreBridge.hexToData(self["hex"].decode(String.self)))
    }

    func changes(in new: JSON, at path: String = "") -> [String] {
        switch (self, new) {
        case let (.object(old), .object(new)):
            old.flatMap { key, value in
                let path = path.isEmpty ? key : "\(path).\(key)"
                // Swift leaves out a property that is nil.
                guard let new = new[key] ?? (value == .null ? .null : nil) else { return ["\(path) is gone, was \(value)"] }
                return value.changes(in: new, at: path)
            }
        case let (.array(old), .array(new)) where old.count <= new.count:
            zip(old, new).enumerated().flatMap { index, pair in pair.0.changes(in: pair.1, at: "\(path).\(index)") }
        default:
            self == new ? [] : ["\(path) was \(self), now \(new)"]
        }
    }

    var description: String {
        (try? JSONEncoder().encode(self)).map { String(decoding: $0, as: UTF8.self) } ?? "?"
    }
}
