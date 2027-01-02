import SwiftUI

struct TextConsoleSheet: View {
    @ObservedObject var viewModel: BulbViewModel
    @State private var input = ""

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text(viewModel.activeDeviceLabel)
                .foregroundStyle(BulbTheme.muted)
            let sleep = viewModel.state.sleep
            let interval = sleep.bleWakeIntervalSecs
            Text("Fade \(sleep.fadeOutSecs)s · Button wake \(sleep.wakeOnButton ? "on" : "off") · BLE wake \(interval == 0 ? "off" : "\(interval)s")")
                .font(.footnote)
                .foregroundStyle(BulbTheme.muted)
            ScrollViewReader { scroll in
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 16) {
                        ForEach(viewModel.consoleHistory) { entry in
                            VStack(alignment: .leading, spacing: 6) {
                                Text("> \(entry.command)").foregroundStyle(BulbTheme.accent)
                                Text(entry.reply.message).foregroundStyle(entry.reply.ok ? Color.white : .orange)
                                if let hex = entry.reply.gattHex {
                                    Text(hex).foregroundStyle(BulbTheme.muted)
                                }
                            }
                            .id(entry.id)
                        }
                    }
                    .font(.system(.footnote, design: .monospaced))
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
                .onChange(of: viewModel.consoleHistory.last?.id, initial: true) { _, id in
                    if let id { scroll.scrollTo(id, anchor: .bottom) }
                }
            }
            if viewModel.activeTransportKind == .ble {
                Text("Try “pattern fire”, “sleep fade 45s”, “sleep button on” or “sleep blewake 30s”.")
                    .font(.callout)
                    .foregroundStyle(BulbTheme.muted)
            } else {
                HStack {
                    ForEach(["status", "frame", "help"], id: \.self) { command in
                        Button(command) { send(command) }
                            .buttonStyle(ControlButtonStyle())
                    }
                }
            }
            HStack {
                TextField("Command", text: $input)
                    .textFieldStyle(.plain)
                    .autocorrectionDisabled()
                    #if os(iOS)
                    .textInputAutocapitalization(.never)
                    .submitLabel(.send)
                    #endif
                    .onSubmit { send(input) }
                    .padding(12)
                    .background(BulbTheme.raised, in: RoundedRectangle(cornerRadius: 12))
                Button("Send") { send(input) }
                    .buttonStyle(ControlButtonStyle())
                    .disabled(input.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
        }
        .padding(20)
        .disabled(!viewModel.readyForCommands)
        .background(BulbTheme.surface.ignoresSafeArea())
        .navigationTitle("Command console")
    }

    private func send(_ command: String) {
        let trimmed = command.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        if command == input { input = "" }
        Task { await viewModel.runTextCommand(trimmed) }
    }
}
