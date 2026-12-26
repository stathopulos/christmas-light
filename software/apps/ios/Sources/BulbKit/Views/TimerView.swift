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

    private func time(_ label: String, minute: UInt16, update: @escaping (UInt16) -> Void) -> some View {
        DatePicker(label, selection: Binding(
            get: { BulbViewModel.date(fromMinuteOfDay: minute) },
            set: { update(BulbViewModel.minuteOfDay(from: $0)) }
        ), displayedComponents: .hourAndMinute)
    }
}
