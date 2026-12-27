import CoreBluetooth

// CoreBluetooth's classes can't be created in a test, so `CoreBluetoothTransport` talks to these
// protocols and the tests put a fake bulb behind them. No test runs the code in this file. It must
// only pass calls on, with Apple's names and types, and leave every decision to the transport.

protocol BluetoothPeripheral: AnyObject {
    var identifier: UUID { get }
    var name: String? { get }
    var state: CBPeripheralState { get }
    var services: [CBService]? { get }

    func discoverServices(_ serviceUUIDs: [CBUUID]?)
    func discoverCharacteristics(_ characteristicUUIDs: [CBUUID]?, for service: CBService)
    func readValue(for characteristic: CBCharacteristic)
    func setNotifyValue(_ enabled: Bool, for characteristic: CBCharacteristic)
    func maximumWriteValueLength(for type: CBCharacteristicWriteType) -> Int
    func writeValue(_ data: Data, for characteristic: CBCharacteristic, type: CBCharacteristicWriteType)
}

extension CBPeripheral: BluetoothPeripheral {}

protocol BluetoothCentral: AnyObject {
    var state: CBManagerState { get }

    func scanForPeripherals(withServices serviceUUIDs: [CBUUID]?, options: [String: Any]?)
    func stopScan()
    func retrievePeripherals(withIdentifiers identifiers: [UUID]) -> [any BluetoothPeripheral]
    func connect(_ peripheral: any BluetoothPeripheral)
    func cancelPeripheralConnection(_ peripheral: any BluetoothPeripheral)
}

/// `CBCentralManagerDelegate` and `CBPeripheralDelegate`, for any `BluetoothPeripheral`.
@MainActor
protocol BluetoothCentralDelegate: AnyObject {
    func centralDidUpdateState()
    func didDiscover(_ peripheral: any BluetoothPeripheral, rssi: Int)
    func didConnect(_ peripheral: any BluetoothPeripheral)
    func didFailToConnect(_ peripheral: any BluetoothPeripheral, error: Error?)
    func didDisconnect(_ peripheral: any BluetoothPeripheral, error: Error?)
    func didModifyServices(_ peripheral: any BluetoothPeripheral, invalidatedServices: [CBService])
    func didDiscoverServices(_ peripheral: any BluetoothPeripheral, error: Error?)
    func didDiscoverCharacteristics(_ peripheral: any BluetoothPeripheral, for service: CBService, error: Error?)
    func didUpdateNotificationState(_ peripheral: any BluetoothPeripheral, for characteristic: CBCharacteristic, error: Error?)
    func didUpdateValue(_ peripheral: any BluetoothPeripheral, for characteristic: CBCharacteristic, error: Error?)
    func didWriteValue(_ peripheral: any BluetoothPeripheral, for characteristic: CBCharacteristic, error: Error?)
}

/// The iPhone's own Bluetooth.
final class SystemBluetoothCentral: NSObject, BluetoothCentral {
    private weak var delegate: (any BluetoothCentralDelegate)?
    private var manager: CBCentralManager!

    init(delegate: any BluetoothCentralDelegate) {
        self.delegate = delegate
        super.init()
        // `forward` relies on the main queue.
        manager = CBCentralManager(delegate: self, queue: .main, options: [CBCentralManagerOptionShowPowerAlertKey: false])
    }

    var state: CBManagerState { manager.state }

    func scanForPeripherals(withServices serviceUUIDs: [CBUUID]?, options: [String: Any]?) {
        manager.scanForPeripherals(withServices: serviceUUIDs, options: options)
    }

    func stopScan() {
        manager.stopScan()
    }

    func retrievePeripherals(withIdentifiers identifiers: [UUID]) -> [any BluetoothPeripheral] {
        manager.retrievePeripherals(withIdentifiers: identifiers)
    }

    func connect(_ peripheral: any BluetoothPeripheral) {
        let peripheral = peripheral as! CBPeripheral
        peripheral.delegate = self
        manager.connect(peripheral, options: nil)
    }

    func cancelPeripheralConnection(_ peripheral: any BluetoothPeripheral) {
        manager.cancelPeripheralConnection(peripheral as! CBPeripheral)
    }

    private func forward(_ event: @MainActor (any BluetoothCentralDelegate) -> Void) {
        MainActor.assumeIsolated {
            if let delegate { event(delegate) }
        }
    }
}

extension SystemBluetoothCentral: CBCentralManagerDelegate {
    func centralManagerDidUpdateState(_ central: CBCentralManager) {
        forward { $0.centralDidUpdateState() }
    }

    func centralManager(
        _ central: CBCentralManager,
        didDiscover peripheral: CBPeripheral,
        advertisementData: [String: Any],
        rssi RSSI: NSNumber
    ) {
        forward { $0.didDiscover(peripheral, rssi: RSSI.intValue) }
    }

    func centralManager(_ central: CBCentralManager, didConnect peripheral: CBPeripheral) {
        forward { $0.didConnect(peripheral) }
    }

    func centralManager(_ central: CBCentralManager, didFailToConnect peripheral: CBPeripheral, error: Error?) {
        forward { $0.didFailToConnect(peripheral, error: error) }
    }

    func centralManager(_ central: CBCentralManager, didDisconnectPeripheral peripheral: CBPeripheral, error: Error?) {
        forward { $0.didDisconnect(peripheral, error: error) }
    }
}

extension SystemBluetoothCentral: CBPeripheralDelegate {
    func peripheral(_ peripheral: CBPeripheral, didModifyServices invalidatedServices: [CBService]) {
        forward { $0.didModifyServices(peripheral, invalidatedServices: invalidatedServices) }
    }

    func peripheral(_ peripheral: CBPeripheral, didDiscoverServices error: Error?) {
        forward { $0.didDiscoverServices(peripheral, error: error) }
    }

    func peripheral(_ peripheral: CBPeripheral, didDiscoverCharacteristicsFor service: CBService, error: Error?) {
        forward { $0.didDiscoverCharacteristics(peripheral, for: service, error: error) }
    }

    func peripheral(_ peripheral: CBPeripheral, didUpdateNotificationStateFor characteristic: CBCharacteristic, error: Error?) {
        forward { $0.didUpdateNotificationState(peripheral, for: characteristic, error: error) }
    }

    func peripheral(_ peripheral: CBPeripheral, didUpdateValueFor characteristic: CBCharacteristic, error: Error?) {
        forward { $0.didUpdateValue(peripheral, for: characteristic, error: error) }
    }

    func peripheral(_ peripheral: CBPeripheral, didWriteValueFor characteristic: CBCharacteristic, error: Error?) {
        forward { $0.didWriteValue(peripheral, for: characteristic, error: error) }
    }
}
