import SwiftUI
#if os(iOS)
import UIKit
#else
import AppKit
#endif

struct BulbSheet: View {
    @ObservedObject var viewModel: BulbViewModel
    let selection: BulbRootView.Sheet
    @Environment(\.dismiss) private var dismiss
    @Environment(\.dynamicTypeSize) private var typeSize

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    if let error = viewModel.lastError {
                        Text(error).font(.callout).foregroundStyle(.orange)
                    }
                    switch selection {
                    case .bulbs: BulbPicker(viewModel: viewModel)
                    case .diagnostics: DiagnosticsView(viewModel: viewModel)
                    case .settings: SettingsView(viewModel: viewModel)
                    case .timer: TimerView(viewModel: viewModel)
                    case .presets: PresetsView(viewModel: viewModel)
                    }
                }
                .padding(.horizontal, 24)
                .padding(.vertical, 16)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            .scrollBounceBehavior(.basedOnSize)
            .background(BulbTheme.surface.ignoresSafeArea())
            .navigationTitle(title)
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Close", systemImage: "xmark") { dismiss() }
                        .labelStyle(.iconOnly)
                }
            }
        }
        .tint(BulbTheme.accent)
        .preferredColorScheme(.dark)
        .presentationDetents(typeSize.isAccessibilitySize ? [.large] : [.height(height), .large])
        .onDisappear { viewModel.lastError = nil }
    }

    private var height: CGFloat {
        switch selection {
        case .bulbs: return 420
        case .diagnostics: return 460
        case .settings: return 580
        case .timer: return viewModel.state.sleep.schedule.enabled ? 664 : 564
        case .presets: return 350
        }
    }

    private var title: String {
        switch selection {
        case .bulbs: return "Bulbs"
        case .diagnostics: return "Bulb diagnostics"
        case .settings: return "Bulb settings"
        case .timer: return "Sleep timer"
        case .presets: return "Presets"
        }
    }
}

struct BluetoothWakeHint: View {
    var body: some View {
        Text("Disconnect other apps first. A sleeping bulb can take 35 seconds to appear by default, or up to 10 minutes with longer intervals. If Bluetooth wake is off, use the button (if enabled) or the USB console.")
            .font(.subheadline)
            .foregroundStyle(BulbTheme.muted)
    }
}

private struct BulbPicker: View {
    @ObservedObject var viewModel: BulbViewModel
    @Environment(\.dismiss) private var dismiss
    @State private var hubExpanded = false
    @State private var startedConnection: BulbDeviceKind?

    var body: some View {
        VStack(spacing: 8) {
            ForEach(viewModel.simDevices) { device in
                row(device, detail: "Simulator") {
                    viewModel.selectSimDevice(device.id)
                    dismiss()
                }
            }
            if viewModel.wsStatus == .connected {
                ForEach(viewModel.wsDevices) { device in
                    row(device, detail: "Simulator hub") {
                        startedConnection = .wsHub
                        viewModel.selectWSDevice(device.id)
                    }
                }
            }
            ForEach(viewModel.bleDevices) { device in
                row(device, detail: device.rssi.map { "Bluetooth · \($0) dBm" } ?? "Bluetooth") {
                    startedConnection = .ble
                    viewModel.connectBLEDevice(device.id)
                }
            }
        }

        if case let .unavailable(reason) = viewModel.bleStatus {
            Text(reason).font(.subheadline).foregroundStyle(BulbTheme.muted)
        }
        if viewModel.bleTransport.isConnected {
            Button("Disconnect Bluetooth", role: .destructive) {
                viewModel.disconnectBLEDevice()
            }
        }
        Button {
            switch viewModel.bleStatus {
            case .connecting: viewModel.cancelConnection(for: .ble)
            case .scanning: viewModel.stopBLEScan()
            default: viewModel.startBLEScan()
            }
        } label: {
            Label(scanLabel, systemImage: "antenna.radiowaves.left.and.right")
                .frame(maxWidth: .infinity)
        }
        .buttonStyle(ControlButtonStyle())
        .onDisappear {
            // Looking at other bulbs must not cancel a reconnect started on the main screen.
            if let startedConnection { viewModel.cancelConnection(for: startedConnection) }
            if viewModel.isScanningBLE { viewModel.stopBLEScan() }
        }
        if viewModel.isScanningBLE || viewModel.bleTransport.waitingForPeripheral {
            BluetoothWakeHint()
        }

        Divider()
        DisclosureGroup("Simulator hub", isExpanded: $hubExpanded) {
            VStack(spacing: 12) {
                TextField("WebSocket address", text: $viewModel.wsURLString)
                    .textFieldStyle(.plain)
                    .autocorrectionDisabled()
                    #if os(iOS)
                    .keyboardType(.URL)
                    .textInputAutocapitalization(.never)
                    #endif
                    .padding(12)
                    .background(BulbTheme.raised, in: RoundedRectangle(cornerRadius: 12))
                    .disabled(viewModel.wsStatus == .connected || viewModel.wsStatus == .connecting)
                Button {
                    switch viewModel.wsStatus {
                    case .connected: viewModel.disconnectWSHub()
                    case .connecting: viewModel.cancelConnection(for: .wsHub)
                    default:
                        startedConnection = .wsHub
                        viewModel.connectWSHub()
                    }
                } label: {
                    Text(hubAction).frame(maxWidth: .infinity)
                }
                .buttonStyle(ControlButtonStyle())
                .disabled(viewModel.wsStatus != .connected && viewModel.wsStatus != .connecting && !validAddress)
            }
            .padding(.top, 12)
        }
        .onAppear { hubExpanded = viewModel.wsStatus == .connected }
    }

    private var validAddress: Bool {
        guard let url = URL(string: viewModel.wsURLString), let scheme = url.scheme?.lowercased() else { return false }
        return ["ws", "wss"].contains(scheme) && url.host != nil
    }

    private var scanLabel: String {
        if viewModel.bleStatus == .connecting { return "Cancel Bluetooth connection" }
        return viewModel.isScanningBLE ? "Stop scanning" : "Find Bluetooth bulbs"
    }

    private var hubAction: String {
        switch viewModel.wsStatus {
        case .connected: return "Disconnect hub"
        case .connecting: return "Cancel connection"
        default: return "Connect"
        }
    }

    private func row(_ device: BulbDeviceDescriptor, detail: String, select: @escaping () -> Void) -> some View {
        let active = viewModel.readyForCommands && device.kind == viewModel.activeTransportKind && device.id == viewModel.activeDeviceId
        return Button {
            if active { dismiss() } else { select() }
        } label: {
            HStack {
                VStack(alignment: .leading, spacing: 3) {
                    Text(active ? viewModel.activeDeviceLabel : device.name).font(.body.weight(.medium))
                    Text(detail).font(.subheadline).foregroundStyle(BulbTheme.muted)
                }
                Spacer()
                if active { Image(systemName: "checkmark").foregroundStyle(BulbTheme.accent) }
            }
            .frame(minHeight: 54)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(active ? viewModel.activeDeviceLabel : device.name)
        .accessibilityValue(detail)
        .accessibilityAddTraits(active ? .isSelected : [])
    }
}

private struct SettingsView: View {
    @ObservedObject var viewModel: BulbViewModel
    @Environment(\.dismiss) private var dismiss
    @State private var name = ""

    var body: some View {
        let telemetry = viewModel.telemetry
        if viewModel.diagnostics?.record != nil || viewModel.diagnostics?.recovery == true {
            NavigationLink {
                ScrollView {
                    DiagnosticsView(viewModel: viewModel).padding(24)
                }
                .navigationTitle("Bulb diagnostics")
            } label: {
                Label("Bulb diagnostics", systemImage: "doc.text")
            }
        }
        VStack(alignment: .leading, spacing: 8) {
            Text("Bulb name").font(.subheadline)
            HStack {
                TextField("Bulb name", text: $name)
                    .textFieldStyle(.plain)
                    .padding(12)
                    .background(BulbTheme.raised, in: RoundedRectangle(cornerRadius: 12))
                    .onSubmit { save() }
                Button("Save") { save() }
                    .buttonStyle(ControlButtonStyle())
                    .disabled(!validName)
            }
            if name.utf8.count > 24 {
                Text("Names can use up to 24 bytes.").font(.caption).foregroundStyle(.orange)
            }
        }
        .onAppear { name = viewModel.state.name }

        Button {
            viewModel.identify()
            dismiss()
        } label: {
            Label("Identify bulb", systemImage: "lightbulb").frame(maxWidth: .infinity)
        }
        .buttonStyle(ControlButtonStyle())

        Divider()
        Group {
            LabeledContent("Battery", value: String(format: "%d%% · %.2f V", telemetry.batteryPct, Double(telemetry.batteryMv) / 1000))
            LabeledContent(telemetry.batteryTime.label, value: telemetry.batteryTime.value)
            LabeledContent("Current draw", value: "\(telemetry.estimatedMa) mA")
        }
        .font(.subheadline)
        .monospacedDigit()
        .foregroundStyle(.white, BulbTheme.muted)
        BulbSlider("Current limit", value: Double(viewModel.state.powerLimitMa),
                   in: Double(BulbHardware.minPowerLimitMa)...Double(BulbHardware.maxPowerLimitMa),
                   step: 10, readout: "\(viewModel.state.powerLimitMa) mA") {
            viewModel.setPowerLimit(UInt16($0))
        }
        if viewModel.activeTransportKind == .simulator {
            Toggle("Simulate charging", isOn: Binding(
                get: { viewModel.telemetry.charging },
                set: { charging in
                    viewModel.simTransport.bulb()?.setCharging(charging)
                    viewModel.simTransport.stepTick(deltaMs: 0)
                }
            ))
        }
        NavigationLink {
            TextConsoleSheet(viewModel: viewModel)
        } label: {
            Label("Command console", systemImage: "terminal").frame(maxWidth: .infinity)
        }
        .buttonStyle(ControlButtonStyle())
    }

    private var validName: Bool {
        !name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && name.utf8.count <= 24
    }

    private func save() {
        guard validName else { return }
        viewModel.setName(name)
        dismiss()
    }
}

private struct DiagnosticsView: View {
    @ObservedObject var viewModel: BulbViewModel
    @State private var copiedToken: String?

    var body: some View {
        let deviceId = viewModel.activeDeviceId
        VStack(alignment: .leading, spacing: 16) {
            if let info = viewModel.diagnostics {
                if info.recovery {
                    Label("Temporary recovery", systemImage: "exclamationmark.triangle")
                        .font(.headline).foregroundStyle(.orange)
                    Text("The bulb is using factory defaults. Changes won’t be saved. Turn power off and back on to retry your saved settings.")
                }
                if let report = info.record, let token = info.token {
                    Text("Latest crash report").font(.headline)
                    Text("Panic text and file paths are omitted.").foregroundStyle(BulbTheme.muted)
                    Text(verbatim: report)
                        .font(.system(.footnote, design: .monospaced))
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                        .onAppear { viewModel.reportShown(deviceId: deviceId, token: token) }
                        .id(token)
                    Button {
                        #if os(iOS)
                        UIPasteboard.general.string = report
                        #else
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(report, forType: .string)
                        #endif
                        copiedToken = token
                    } label: {
                        Label(copiedToken == token ? "Copied" : "Copy report", systemImage: "doc.on.doc")
                    }
                    .buttonStyle(ControlButtonStyle())
                } else {
                    Text("No crash report stored.")
                }
            } else {
                Text("Diagnostics unavailable.")
            }
        }
    }
}
