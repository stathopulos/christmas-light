import SwiftUI

public struct BulbRootView: View {
    struct FirmwareSheetTarget: Identifiable, Equatable {
        let id = UUID()
        let deviceID: String
    }

    @StateObject private var viewModel: BulbViewModel
    @State private var firmwareTarget: FirmwareSheetTarget?
    @State private var sheet: Sheet?
    @Environment(\.dynamicTypeSize) private var typeSize

    enum Sheet: String, Identifiable {
        case bulbs, settings, presets, timer, diagnostics
        var id: Self { self }
    }

    public init(viewModel: BulbViewModel? = nil) {
        _viewModel = StateObject(wrappedValue: viewModel ?? BulbViewModel())
    }

    public var body: some View {
        GeometryReader { geo in
            let wide = geo.size.width >= 760 && !typeSize.isAccessibilitySize
            let compact = geo.size.height < 710
            let inset: CGFloat = wide ? 44 : (compact ? 16 : 24)
            VStack(spacing: 0) {
                header
                    .padding(.horizontal, inset)
                    .padding(.top, wide ? max(24, geo.size.height / 2 - 328) : 10)
                    .padding(.bottom, wide ? 36 : 6)

                // Only the controls scroll. The bulb holds still and stays in sight
                // while its colors, steps or LEDs are edited.
                if wide {
                    HStack(alignment: .top, spacing: 64) {
                        VStack(spacing: 20) {
                            BulbHeroCanvas(viewModel: viewModel).frame(maxHeight: 420)
                            if viewModel.readyForCommands { shortcuts }
                        }
                        .frame(maxWidth: .infinity)
                        ScrollView {
                            controls(shortcutsBelow: false).padding(.bottom, 24)
                        }
                        .scrollBounceBehavior(.basedOnSize)
                    }
                    .padding(.horizontal, inset)
                } else {
                    let hero = BulbHeroCanvas(viewModel: viewModel)
                        .frame(height: max(132, min(286, geo.size.height - (compact ? 514 : 540))))
                    // Large text and short windows need the room, so there the bulb scrolls too.
                    let pinned = !typeSize.isAccessibilitySize && geo.size.height >= 520
                    if pinned { hero.padding(.horizontal, inset) }
                    ScrollView {
                        VStack(spacing: compact ? 8 : 16) {
                            if !pinned { hero }
                            controls(compact: compact)
                        }
                        .frame(maxWidth: 450)
                        .padding(.horizontal, inset)
                        // A scrolling bulb needs room for its glow above it.
                        .padding(.top, pinned ? (compact ? 8 : 16) : 28)
                        .padding(.bottom, compact ? 8 : 16)
                        .frame(maxWidth: .infinity)
                    }
                    .scrollBounceBehavior(.basedOnSize)
                    .overlay(alignment: .top) {
                        if pinned {
                            LinearGradient(colors: [BulbTheme.surface, BulbTheme.surface.opacity(0)],
                                           startPoint: .top, endPoint: .bottom)
                                .frame(height: compact ? 8 : 16)
                                .allowsHitTesting(false)
                        }
                    }
                }
            }
            .frame(maxWidth: 960)
            .frame(maxWidth: .infinity)
        }
        .background(BulbTheme.surface.ignoresSafeArea())
        .preferredColorScheme(.dark)
        .sheet(item: $firmwareTarget) { target in
            FirmwareView(viewModel: viewModel, deviceID: target.deviceID)
        }
        .sheet(item: $sheet) { selection in
            BulbSheet(viewModel: viewModel, selection: selection)
                .presentationDragIndicator(.visible)
        }
        .onChange(of: viewModel.activeDeviceId) { _, _ in
            if sheet != .bulbs || !viewModel.isConnectingRemote { sheet = nil }
        }
        .onChange(of: viewModel.activeTransportKind) { _, _ in
            if sheet != .bulbs || !viewModel.isConnectingRemote { sheet = nil }
        }
        .onChange(of: viewModel.readyForCommands) { _, ready in
            if (ready && sheet == .bulbs && !viewModel.isConnectingRemote)
                || (!ready && sheet != .bulbs) {
                sheet = nil
            }
        }
        .alert("Bulb unavailable", isPresented: Binding(
            get: { Self.shouldShowUnavailableAlert(sheet: sheet, firmwareTarget: firmwareTarget, lastError: viewModel.lastError) },
            set: { if !$0 { viewModel.lastError = nil } }
        )) {
            Button("OK", role: .cancel) {}
        } message: {
            Text(viewModel.lastError ?? "")
        }
    }

    private var header: some View {
        VStack(alignment: .leading, spacing: 6) {
            headerActions
            if typeSize.isAccessibilitySize { connectionStatus }
            if let info = viewModel.diagnostics, info.recovery || viewModel.hasNewCrash {
                Button { sheet = .diagnostics } label: {
                    VStack(alignment: .leading, spacing: 4) {
                        if info.recovery {
                            Label("Temporary recovery · Changes won’t be saved", systemImage: "exclamationmark.triangle")
                                .foregroundStyle(.orange)
                        }
                        if viewModel.hasNewCrash {
                            Label("Bulb crashed · View report", systemImage: "doc.text")
                        }
                    }
                    .font(.subheadline.weight(.medium))
                    .multilineTextAlignment(.leading)
                    .padding(.vertical, 4)
                }
                .tint(BulbTheme.accent)
            }
        }
    }

    private var headerActions: some View {
        HStack(spacing: 10) {
            Button { sheet = .bulbs } label: {
                VStack(alignment: .leading, spacing: 4) {
                    HStack(spacing: 8) {
                        Text(viewModel.activeDeviceLabel)
                            .font(.title.bold())
                            .lineLimit(1)
                            .minimumScaleFactor(0.6)
                        Image(systemName: "chevron.down")
                            .font(.system(size: 15, weight: .bold))
                            .foregroundStyle(BulbTheme.muted)
                    }
                    if !typeSize.isAccessibilitySize { connectionStatus }
                }
                .contentShape(Rectangle())
            }
            .accessibilityLabel(viewModel.activeDeviceLabel)
            .accessibilityValue(viewModel.transportLabel + (viewModel.readyForCommands ? ", \(viewModel.telemetry.batteryPct)% battery" : ""))
            .accessibilityHint("Choose a bulb")
            Spacer(minLength: 0)
            Button { sheet = .settings } label: {
                Image(systemName: "slider.horizontal.3")
                    .font(.system(size: 17))
                    .frame(width: 46, height: 46)
                    .background(BulbTheme.raised, in: Circle())
            }
            .accessibilityLabel("Bulb settings")
            .disabled(!viewModel.readyForCommands)

            let on = viewModel.state.power && !viewModel.telemetry.isSleeping && viewModel.readyForCommands
            Button {
                BulbHaptics.tap()
                viewModel.togglePower()
            } label: {
                Image(systemName: "power")
                    .font(.system(size: 20, weight: .semibold))
                    .foregroundStyle(on ? BulbTheme.surface : Color.white)
                    .frame(width: 46, height: 46)
                    .background(on ? Color.white : BulbTheme.raised, in: Circle())
            }
            .accessibilityLabel(viewModel.telemetry.isSleeping ? "Wake bulb" : (on ? "Turn off" : "Turn on"))
            .disabled(!viewModel.readyForCommands)
        }
        .buttonStyle(.plain)
    }

    private var connectionStatus: some View {
        HStack(spacing: 6) {
            Text(viewModel.transportLabel)
            if viewModel.readyForCommands {
                Text("·")
                Image(systemName: viewModel.telemetry.batterySymbolName)
                    .foregroundStyle(batteryTint)
                Text("\(viewModel.telemetry.batteryPct)%").monospacedDigit()
            }
        }
        .font(.subheadline)
        .foregroundStyle(BulbTheme.muted)
        .lineLimit(1)
        .minimumScaleFactor(0.6)
        .accessibilityHidden(true)
    }

    private var batteryTint: Color {
        if viewModel.telemetry.charging { return .green }
        if viewModel.telemetry.batteryPct <= 15 { return .red }
        return BulbTheme.muted
    }

    @ViewBuilder
    private func controls(compact: Bool = false, shortcutsBelow: Bool = true) -> some View {
        if viewModel.readyForCommands {
            VStack(spacing: compact ? 8 : 16) {
                BulbSlider("Brightness", level: viewModel.state.brightness, primary: true) { viewModel.setBrightness($0) }
                Options(values: BulbTab.allCases, selection: viewModel.selectedTab, title: \.title) {
                    viewModel.selectedTab = $0
                }
                Group {
                    switch viewModel.selectedTab {
                    case .white, .color: ColorTabView(viewModel: viewModel)
                    case .patterns: PatternsTabView(viewModel: viewModel)
                    case .custom: BuilderTabView(viewModel: viewModel)
                    }
                }
                .padding(.top, 6)
                if shortcutsBelow { shortcuts }
            }
            .frame(maxWidth: .infinity)
        } else {
            VStack(spacing: 12) {
                if viewModel.activeTransportKind == .ble && viewModel.bleStatus == .connecting {
                    Button("Cancel Bluetooth connection") { viewModel.cancelConnection(for: .ble) }
                        .buttonStyle(ControlButtonStyle())
                        .frame(maxWidth: .infinity)
                    if viewModel.bleTransport.waitingForPeripheral { BluetoothWakeHint() }
                } else if viewModel.canReconnectBluetooth {
                    Button("Reconnect Bluetooth") { viewModel.reconnectBluetooth() }
                        .buttonStyle(ControlButtonStyle())
                        .frame(maxWidth: .infinity)
                }
                Button("Choose a bulb") { sheet = .bulbs }
                    .buttonStyle(ControlButtonStyle())
                    .frame(maxWidth: .infinity)
            }
        }
    }

    private var shortcuts: some View {
        VStack(spacing: 8) {
            Divider()
            if viewModel.activeTransportKind == .ble {
                Button("Update firmware") {
                    viewModel.prepareForFirmwareUpdate()
                    sheet = nil
                    firmwareTarget = FirmwareSheetTarget(deviceID: viewModel.activeDeviceId)
                }
            }
            let layout = typeSize.isAccessibilitySize ? AnyLayout(VStackLayout()) : AnyLayout(HStackLayout(spacing: 12))
            layout {
                shortcut("Presets", icon: "star", sheet: .presets)
                if !typeSize.isAccessibilitySize { Divider().frame(height: 20) }
                shortcut(timerLabel, icon: "moon", sheet: .timer)
            }
        }
    }

    private var timerLabel: String {
        if viewModel.telemetry.isSleeping { return "Sleeping" }
        let seconds = viewModel.telemetry.sleepRemainingSecs
        return seconds == 0 ? "Timer" : BulbViewModel.formatCountdown(seconds)
    }

    private func shortcut(_ title: String, icon: String, sheet selection: Sheet) -> some View {
        Button { sheet = selection } label: {
            HStack(spacing: 8) {
                Image(systemName: icon)
                Text(title).monospacedDigit()
                Spacer(minLength: 0)
                Image(systemName: "chevron.right").font(.caption.bold()).foregroundStyle(BulbTheme.muted)
            }
            .font(.subheadline.weight(.medium))
            .frame(minHeight: 44)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(selection == .timer ? "Timer" : title)
        .accessibilityValue(selection == .timer && title != "Timer" ? title : "")
    }

    static func shouldShowUnavailableAlert(
        sheet: Sheet?,
        firmwareTarget: FirmwareSheetTarget?,
        lastError: String?
    ) -> Bool {
        sheet == nil && firmwareTarget == nil && lastError != nil
    }
}

extension BulbViewModel {
    var transportLabel: String {
        switch activeTransportKind {
        case .simulator: return "Simulator"
        case .ble:
            if bleTransport.isConnected { return readyForCommands ? "Bluetooth" : "Reading bulb…" }
            if bleTransport.waitingForPeripheral { return "Waiting for bulb…" }
            if bleTransport.status == .connecting { return "Reading bulb…" }
            return "Disconnected"
        case .wsHub:
            if !wsTransport.isConnected { return "Disconnected" }
            return readyForCommands ? "Simulator hub" : "Waiting for bulbs…"
        }
    }
}
