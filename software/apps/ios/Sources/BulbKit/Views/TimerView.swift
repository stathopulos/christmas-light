import SwiftUI

struct TimerView: View {
    @ObservedObject var viewModel: BulbViewModel
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        let sleep = viewModel.state.sleep
        let schedule = sleep.schedule
        let remaining = viewModel.telemetry.sleepRemainingSecs
        HStack {
            Text("Sleep after")
            Spacer()
            if remaining > 0 {
                Text(BulbViewModel.formatCountdown(remaining))
                    .monospacedDigit()
                    .foregroundStyle(BulbTheme.accent)
            }
        }
        Options(values: [0, 15, 30, 60, 120, 240], selection: sleep.timerMins, title: { mins in
            if mins == 0 { return "Off" }
            return mins < 60 ? "\(mins)m" : "\(mins / 60)h"
        }) { viewModel.setSleepTimer(minutes: $0) }

        BulbSlider("Fade out", value: Double(sleep.fadeOutSecs), in: 0...600, step: 5,
                   readout: sleep.fadeOutSecs == 0 ? "Off" : "\(sleep.fadeOutSecs) s") {
            viewModel.setFadeOutSecs(UInt16($0))
        }
        let asleep = viewModel.telemetry.isSleeping
        Button {
            if asleep { viewModel.wake() } else { viewModel.sleepNow() }
            dismiss()
        } label: {
            Label(asleep ? "Wake bulb" : "Sleep now", systemImage: asleep ? "sun.max" : "moon")
                .frame(maxWidth: .infinity)
        }
        .buttonStyle(ControlButtonStyle())

        Divider()
        WakeControls(viewModel: viewModel, sleep: sleep, ready: viewModel.readyForCommands)

        Divider()
        Toggle("Daily schedule", isOn: Binding(
            get: { schedule.enabled },
            set: { enabled in
                if enabled { viewModel.syncClockNow() }
                viewModel.setSchedule(enabled: enabled, onMinute: schedule.onMinute, offMinute: schedule.offMinute)
            }
        ))
        if schedule.enabled {
            if viewModel.scheduleNeedsClock {
                Label("The daily schedule is paused until the bulb knows the time.", systemImage: "clock.badge.exclamationmark")
                    .font(.callout)
                Button("Set time from this device") { viewModel.syncClockNow() }
                    .disabled(!viewModel.readyForCommands)
            }
            time("Turn on", minute: schedule.onMinute) {
                viewModel.setSchedule(enabled: true, onMinute: $0, offMinute: schedule.offMinute)
            }
            time("Turn off", minute: schedule.offMinute) {
                viewModel.setSchedule(enabled: true, onMinute: schedule.onMinute, offMinute: $0)
            }
        }
    }

    // Keep telemetry updates from rebuilding an open menu or confirmation alert.
    private struct WakeControls: View {
        let viewModel: BulbViewModel
        let sleep: SleepConfig
        let ready: Bool
        @State private var confirmation: BulbViewModel.WakeConfirmation?

        var body: some View {
            VStack(alignment: .leading, spacing: 8) {
                Toggle("Button wake", isOn: Binding(
                    get: { viewModel.state.sleep.wakeOnButton },
                    set: { confirmation = viewModel.requestWakeEdit(.button($0)) }
                ))
                let current = sleep.bleWakeIntervalSecs
                HStack {
                    Text("Bluetooth wake").accessibilityHidden(true)
                    Spacer()
                    Picker("", selection: Binding(
                        get: { viewModel.state.sleep.bleWakeIntervalSecs },
                        set: { confirmation = viewModel.requestWakeEdit(.bluetooth($0)) }
                    )) {
                        if !TimerView.intervals.contains(current) {
                            Text(TimerView.intervalTitle(current)).tag(current).disabled(true)
                        }
                        ForEach(TimerView.intervals, id: \.self) { seconds in
                            Text(TimerView.intervalTitle(seconds)).tag(seconds)
                        }
                    }
                    .labelsHidden()
                    .pickerStyle(.menu)
                    .accessibilityLabel("Bluetooth wake")
                    .accessibilityValue(TimerView.intervalTitle(current))
                }
                Group {
                    if sleep.bleWakeIntervalSecs == 0 {
                        Text(sleep.wakeOnButton
                             ? "A sleeping bulb is hidden from apps. Press its button to wake it."
                             : "Both wake options are off. Use a schedule or the USB console to wake the bulb.")
                    } else if sleep.bleWakeIntervalSecs > 600 {
                        Text("Set to \(sleep.bleWakeIntervalSecs) seconds. The bulb limits the wait between Bluetooth windows to 10 minutes.")
                    } else {
                        Text("During sleep, the bulb is visible for 5 seconds at a time. Longer waits save battery.")
                    }
                    if sleep.timerMins > 0 {
                        Text("Changing sleep settings restarts the timer.")
                    }
                }
                .font(.footnote)
                .foregroundStyle(.secondary)
            }
            .disabled(!ready)
            .alert(item: $confirmation) { request in
                Alert(
                    title: Text("Turn off the last wake method?"),
                    message: Text("The button and apps won’t wake the sleeping bulb. Use a schedule or the USB console to wake it."),
                    primaryButton: .destructive(Text("Turn Off")) { viewModel.confirmWakeEdit(request) },
                    secondaryButton: .cancel()
                )
            }
        }
    }

    static let intervals: [UInt16] = [5, 30, 60, 300, 600, 0]

    static func intervalTitle(_ seconds: UInt16) -> String {
        switch seconds {
        case 0: "Off"
        case 1: "1 second"
        case 30: "30 sec (default)"
        case 60: "1 minute"
        case 601...: "10 min (capped)"
        case let value where value % 60 == 0: "\(value / 60) minutes"
        default: "\(seconds) seconds"
        }
    }

    private func time(_ label: String, minute: UInt16, update: @escaping (UInt16) -> Void) -> some View {
        DatePicker(label, selection: Binding(
            get: { BulbViewModel.date(fromMinuteOfDay: minute) },
            set: { update(BulbViewModel.minuteOfDay(from: $0)) }
        ), displayedComponents: .hourAndMinute)
    }
}
