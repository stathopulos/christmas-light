import SwiftUI

/// Root screen of the Rechargeable RGB Christmas Bulb iOS app.
/// Minimal text, SF-Symbol driven, subtly ambient-tinted dark winter interface.
public struct BulbRootView: View {
    @StateObject private var viewModel: BulbViewModel

    public init(viewModel: BulbViewModel? = nil) {
        if let viewModel {
            _viewModel = StateObject(wrappedValue: viewModel)
        } else {
            _viewModel = StateObject(wrappedValue: BulbViewModel())
        }
    }

    public var body: some View {
        ZStack {
            ambientBackground

            VStack(spacing: 0) {
                topBar
                    .padding(.horizontal, 16)
                    .padding(.vertical, 10)

                BulbDivider(inset: 16)

                ScrollView(showsIndicators: false) {
                    VStack(spacing: 0) {
                        BulbHeroCanvas(viewModel: viewModel)
                            .padding(.horizontal, 16)
                            .padding(.top, 10)
                            .padding(.bottom, 14)

                        BulbDivider(inset: 16)

                        tabBar
                            .padding(.horizontal, 16)

                        BulbDivider(inset: 16)

                        activeTabContent
                            .padding(.horizontal, 16)
                            .padding(.top, 16)
                            .padding(.bottom, 28)
                    }
                }
            }
        }
        .preferredColorScheme(.dark)
        .sheet(isPresented: $viewModel.showConsoleSheet) {
            TextConsoleSheet(viewModel: viewModel)
                .presentationDetents([.medium, .large])
                .presentationDragIndicator(.visible)
        }
    }

    // MARK: - Ambient Winter Background

    private var ambientBackground: some View {
        BulbTheme.surface
            .ignoresSafeArea()
    }

    // MARK: - Top Bar (Device Menu, Battery %, Console >_, Power)

    private var topBar: some View {
        HStack(spacing: 8) {
            // Bulb Selector & Transport Menu Pill
            Menu {
                Section("Virtual Bulbs") {
                    ForEach(viewModel.simDevices) { dev in
                        Button {
                            viewModel.selectSimDevice(dev.id)
                        } label: {
                            Label(
                                dev.name,
                                systemImage: (viewModel.activeTransportKind == .simulator && viewModel.activeDeviceId == dev.id)
                                    ? "checkmark"
                                    : "cpu"
                            )
                        }
                    }
                }

                Section("Bluetooth LE") {
                    Button {
                        if viewModel.isScanningBLE {
                            viewModel.stopBLEScan()
                        } else {
                            viewModel.startBLEScan()
                        }
                    } label: {
                        Label(
                            viewModel.isScanningBLE ? "Stop Scan" : "Scan BLE",
                            systemImage: "antenna.radiowaves.left.and.right"
                        )
                    }

                    ForEach(viewModel.bleDevices) { dev in
                        Button {
                            viewModel.connectBLEDevice(dev.id)
                        } label: {
                            Label(
                                dev.rssi.map { "\(dev.name) (\($0) dBm)" } ?? dev.name,
                                systemImage: (viewModel.activeTransportKind == .ble && viewModel.activeDeviceId == dev.id)
                                    ? "checkmark"
                                    : "lightbulb.fill"
                            )
                        }
                    }

                    if case let .unavailable(reason) = viewModel.bleStatus {
                        Text(reason)
                    }
                }

                Section("WS Sim Hub") {
                    if viewModel.wsStatus == .connected {
                        ForEach(viewModel.wsDevices) { dev in
                            Button {
                                viewModel.selectWSDevice(dev.id)
                            } label: {
                                Label(
                                    dev.name,
                                    systemImage: (viewModel.activeTransportKind == .wsHub && viewModel.activeDeviceId == dev.id)
                                        ? "checkmark"
                                        : "network"
                                )
                            }
                        }
                        Button(role: .destructive) {
                            viewModel.disconnectWSHub()
                        } label: {
                            Label("Disconnect Hub", systemImage: "xmark.circle")
                        }
                    } else {
                        Button {
                            viewModel.connectWSHub()
                        } label: {
                            Label("Connect 127.0.0.1:9753", systemImage: "network")
                        }
                    }
                }
            } label: {
                HStack(spacing: 6) {
                    Image(systemName: viewModel.activeTransportKind.symbolName)
                        .font(.system(size: 11, weight: .semibold))
                        .foregroundStyle(transportAccent)

                    Text(viewModel.activeDeviceLabel)
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(.white)
                        .lineLimit(1)

                    Image(systemName: "chevron.down")
                        .font(.system(size: 10, weight: .bold))
                        .foregroundStyle(.white.opacity(0.55))
                }
                .padding(.horizontal, 4)
                .padding(.vertical, 6)
            }

            Spacer()

            // Top Bar inline controls (uniform 32pt height & center alignment)
            HStack(spacing: 5) {
                Image(systemName: viewModel.telemetry.batterySymbolName)
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(batteryColor)
                Text("\(viewModel.telemetry.batteryPct)%")
                    .font(.system(size: 12, weight: .semibold, design: .monospaced))
                    .foregroundStyle(.white.opacity(0.75))
            }
            .frame(height: 32)
            .padding(.horizontal, 4)

            // Compact `>_` Console Button
            Button {
                BulbHaptics.tap()
                viewModel.showConsoleSheet = true
            } label: {
                Image(systemName: "terminal")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(.white.opacity(0.72))
                    .frame(width: 32, height: 32)
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Text Command Console")

            // Circular Power Button
            let powerOn = viewModel.state.power && !viewModel.telemetry.isSleeping
            Button {
                BulbHaptics.medium()
                viewModel.togglePower()
            } label: {
                Image(systemName: viewModel.telemetry.isSleeping ? "moon.zzz.fill" : "power")
                    .font(.system(size: 14, weight: .bold))
                    .foregroundStyle(powerOn ? .black : .white.opacity(0.75))
                    .frame(width: 32, height: 32)
                    .background(
                        RoundedRectangle(cornerRadius: 5, style: .continuous).fill(
                            powerOn
                                ? viewModel.currentPrimaryColor.previewColor
                                : BulbTheme.surfaceSubtle
                        )
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: 5, style: .continuous).strokeBorder(
                            powerOn ? Color.clear : BulbTheme.border,
                            lineWidth: 1
                        )
                    )
            }
            .buttonStyle(.plain)
            .accessibilityLabel(powerOn ? "Power Off" : "Power On")
        }
    }

    // MARK: - 4-Icon Underline Tab Strip

    private var tabBar: some View {
        HStack(spacing: 0) {
            ForEach(BulbTab.allCases) { tab in
                let selected = viewModel.selectedTab == tab
                Button {
                    BulbHaptics.tap()
                    withAnimation(.easeInOut(duration: 0.16)) {
                        viewModel.selectedTab = tab
                    }
                } label: {
                    VStack(spacing: 4) {
                        Image(systemName: tab.symbolName)
                            .font(.system(size: 16, weight: .semibold))
                        Text(tab.title)
                            .font(.system(size: 10, weight: selected ? .semibold : .medium))
                    }
                    .foregroundStyle(selected ? .white : .white.opacity(0.55))
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 10)
                    .overlay(alignment: .bottom) {
                        Rectangle()
                            .fill(selected ? Color.white : Color.clear)
                            .frame(height: 2)
                    }
                }
                .buttonStyle(.plain)
            }
        }
    }

    // MARK: - Active Tab Content

    @ViewBuilder
    private var activeTabContent: some View {
        switch viewModel.selectedTab {
        case .color:
            ColorTabView(viewModel: viewModel)
        case .patterns:
            PatternsTabView(viewModel: viewModel)
        case .builder:
            BuilderTabView(viewModel: viewModel)
        case .sleep:
            SleepDeviceTabView(viewModel: viewModel)
        }
    }

    // MARK: - Helpers

    private var transportAccent: Color {
        switch viewModel.activeTransportKind {
        case .simulator: return .cyan
        case .ble: return .blue
        case .wsHub: return .green
        }
    }

    private var batteryColor: Color {
        if viewModel.telemetry.charging {
            return .green
        }
        if viewModel.telemetry.batteryPct <= 15 {
            return .red
        }
        if viewModel.telemetry.batteryPct <= 35 {
            return .orange
        }
        return .green
    }
}
