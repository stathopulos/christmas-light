import SwiftUI

/// Compact modal sheet for executing shared `bulb_core::text_cmd` lines directly against the active bulb
/// and inspecting the resulting state + binary BLE GATT hex packet.
public struct TextConsoleSheet: View {
    @ObservedObject var viewModel: BulbViewModel
    @Environment(\.dismiss) private var dismiss
    @State private var inputText: String = ""

    private let quickCommands: [String] = [
        "status",
        "pattern fire",
        "sleep timer 30m",
        "ble color warm",
        "sim battery 3180",
        "frame",
        "help",
    ]

    public init(viewModel: BulbViewModel) {
        self.viewModel = viewModel
    }

    public var body: some View {
        NavigationStack {
            VStack(spacing: 12) {
                // Quick command chips
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 8) {
                        ForEach(quickCommands, id: \.self) { cmd in
                            Button {
                                BulbHaptics.tap()
                                submit(cmd)
                            } label: {
                                Text(cmd)
                                    .font(.system(size: 11, weight: .semibold, design: .monospaced))
                                    .foregroundStyle(.white.opacity(0.9))
                                    .padding(.horizontal, 10)
                                    .padding(.vertical, 6)
                                    .background(BulbTheme.surfaceSubtle, in: RoundedRectangle(cornerRadius: 4, style: .continuous))
                            }
                            .buttonStyle(.plain)
                        }
                    }
                    .padding(.horizontal, 16)
                }

                // Scrollable monospace output log
                ScrollViewReader { proxy in
                    ScrollView {
                        LazyVStack(alignment: .leading, spacing: 10) {
                            if viewModel.consoleHistory.isEmpty {
                                Text("bulb_core::text_cmd")
                                    .font(.system(size: 12, design: .monospaced))
                                    .foregroundStyle(.white.opacity(0.35))
                                    .frame(maxWidth: .infinity, alignment: .center)
                                    .padding(.top, 40)
                            } else {
                                ForEach(viewModel.consoleHistory) { entry in
                                    VStack(alignment: .leading, spacing: 4) {
                                        HStack(spacing: 6) {
                                            Text(">")
                                                .foregroundStyle(.green)
                                            Text(entry.command)
                                                .foregroundStyle(.white)
                                        }
                                        .font(.system(size: 12, weight: .bold, design: .monospaced))

                                        Text(entry.message)
                                            .font(.system(size: 11, design: .monospaced))
                                            .foregroundStyle(entry.ok ? .white.opacity(0.82) : .red.opacity(0.92))
                                            .textSelection(.enabled)

                                        if let hex = entry.gattHex {
                                            HStack(spacing: 6) {
                                                Image(systemName: "antenna.radiowaves.left.and.right")
                                                    .font(.system(size: 10))
                                                    .foregroundStyle(.cyan)
                                                Text(hex)
                                                    .font(.system(size: 10, weight: .medium, design: .monospaced))
                                                    .foregroundStyle(.cyan.opacity(0.92))
                                                    .textSelection(.enabled)
                                            }
                                            .padding(.horizontal, 8)
                                            .padding(.vertical, 4)
                                            .background(Color.cyan.opacity(0.10), in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                                        }
                                    }
                                    .padding(10)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                                    .background(BulbTheme.surfaceSubtle, in: RoundedRectangle(cornerRadius: 4, style: .continuous))
                                    .id(entry.id)
                                }
                            }
                        }
                        .padding(.horizontal, 16)
                    }
                    .onChange(of: viewModel.consoleHistory.count) { _, _ in
                        if let last = viewModel.consoleHistory.last {
                            withAnimation {
                                proxy.scrollTo(last.id, anchor: .bottom)
                            }
                        }
                    }
                }

                // Command input bar
                HStack(spacing: 8) {
                    Text(">_")
                        .font(.system(size: 13, weight: .bold, design: .monospaced))
                        .foregroundStyle(.green)

                    TextField("pattern aurora", text: $inputText)
                        .font(.system(size: 13, design: .monospaced))
                        .foregroundStyle(.white)
                        .autocorrectionDisabled()
                        #if os(iOS)
                        .textInputAutocapitalization(.never)
                        #endif
                        .submitLabel(.send)
                        .onSubmit {
                            submit(inputText)
                            inputText = ""
                        }

                    Button {
                        submit(inputText)
                        inputText = ""
                    } label: {
                        Image(systemName: "arrow.up.circle.fill")
                            .font(.system(size: 24))
                            .foregroundStyle(inputText.trimmingCharacters(in: .whitespaces).isEmpty ? .gray : .white)
                    }
                    .buttonStyle(.plain)
                    .disabled(inputText.trimmingCharacters(in: .whitespaces).isEmpty)
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 10)
                .background(
                    RoundedRectangle(cornerRadius: 4, style: .continuous)
                        .fill(BulbTheme.surfaceSubtle)
                        .overlay(
                            RoundedRectangle(cornerRadius: 4, style: .continuous)
                                .strokeBorder(BulbTheme.border, lineWidth: 1)
                        )
                )
                .padding(.horizontal, 16)
                .padding(.bottom, 12)
            }
            .padding(.top, 8)
            .background(BulbTheme.surface.ignoresSafeArea())
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    HStack(spacing: 6) {
                        Image(systemName: "terminal.fill")
                            .foregroundStyle(.green)
                        Text(viewModel.activeDeviceLabel)
                            .font(.system(size: 13, weight: .semibold, design: .monospaced))
                            .foregroundStyle(.white.opacity(0.85))
                    }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button {
                        dismiss()
                    } label: {
                        Image(systemName: "xmark.circle.fill")
                            .foregroundStyle(.white.opacity(0.6))
                    }
                }
            }
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
        }
        .preferredColorScheme(.dark)
    }

    private func submit(_ cmd: String) {
        let trimmed = cmd.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        Task {
            await viewModel.runTextCommand(trimmed)
        }
    }
}
