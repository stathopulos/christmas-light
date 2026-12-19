import SwiftUI

/// Tab 4: Sleep countdown timer, fade-out slider, Sleep Now/Wake button, Daily Schedule,
/// 8 Preset slots (tap=recall, long-press=save), Identify, Power limit, and Rename.
public struct SleepDeviceTabView: View {
    @ObservedObject var viewModel: BulbViewModel
    @State private var nameDraft: String = ""
    @State private var savedSlotFlash: Int?

    private let timerPresets: [(label: String, mins: UInt16)] = [
        ("Off", 0),
        ("15m", 15),
        ("30m", 30),
        ("1h", 60),
        ("2h", 120),
        ("4h", 240),
    ]

    public init(viewModel: BulbViewModel) {
        self.viewModel = viewModel
    }

    public var body: some View {
        VStack(spacing: 16) {
            sleepTimerCard
            BulbDivider()
            dailyScheduleCard
            BulbDivider()
            presetsCard
            BulbDivider()
            deviceSettingsCard
        }
        .onAppear {
            nameDraft = viewModel.state.name
        }
        .onChange(of: viewModel.state.name) { _, updated in
            if nameDraft != updated {
                nameDraft = updated
            }
        }
    }

    // MARK: - Countdown Timer & Sleep Now / Wake

    private var sleepTimerCard: some View {
        VStack(spacing: 12) {
            HStack {
                Image(systemName: "timer")
                    .font(.system(size: 14, weight: .semibold))
                    .foregroundStyle(.indigo)

                if viewModel.telemetry.sleepRemainingSecs > 0 {
                    Text(BulbViewModel.formatCountdown(viewModel.telemetry.sleepRemainingSecs))
                        .font(.system(size: 12, weight: .bold, design: .monospaced))
                        .foregroundStyle(.white)
                        .padding(.horizontal, 8)
                        .padding(.vertical, 3)
                        .background(Color.indigo.opacity(0.45), in: RoundedRectangle(cornerRadius: 4, style: .continuous))
                }

                Spacer()

                // Tactile Sleep Now / Wake Button
                let isOffOrSleeping = viewModel.telemetry.isSleeping || !viewModel.state.power
                Button {
                    BulbHaptics.medium()
                    if isOffOrSleeping {
                        viewModel.wake()
                    } else {
                        viewModel.sleepNow()
                    }
                } label: {
                    HStack(spacing: 6) {
                        Image(systemName: isOffOrSleeping ? "sun.horizon.fill" : "moon.zzz.fill")
                            .font(.system(size: 13, weight: .semibold))
                        Text(isOffOrSleeping ? "Wake" : "Sleep")
                            .font(.system(size: 12, weight: .semibold))
                    }
                    .foregroundStyle(.white)
                    .padding(.horizontal, 12)
                    .padding(.vertical, 7)
                    .background(
                        RoundedRectangle(cornerRadius: 4, style: .continuous).fill(
                            isOffOrSleeping
                                ? Color.orange.opacity(0.75)
                                : Color(red: 0.16, green: 0.20, blue: 0.30)
                        )
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: 4, style: .continuous)
                            .strokeBorder(isOffOrSleeping ? Color.clear : Color(red: 0.26, green: 0.32, blue: 0.46), lineWidth: 1)
                    )
                }
                .buttonStyle(.plain)
            }

            // Timer Chips (Off, 15m, 30m, 1h, 2h, 4h)
            HStack(spacing: 6) {
                ForEach(timerPresets, id: \.mins) { chip in
                    let active = viewModel.state.sleep.timerMins == chip.mins
                    Button {
                        BulbHaptics.tap()
                        viewModel.setSleepTimer(minutes: chip.mins)
                    } label: {
                        Text(chip.label)
                            .font(.system(size: 12, weight: .semibold))
                            .foregroundStyle(active ? .white : .white.opacity(0.68))
                            .frame(maxWidth: .infinity)
                            .padding(.vertical, 8)
                            .background(
                                RoundedRectangle(cornerRadius: 4, style: .continuous)
                                    .fill(active ? BulbTheme.border : BulbTheme.surfaceSubtle)
                            )
                            .overlay(
                                RoundedRectangle(cornerRadius: 4, style: .continuous)
                                    .strokeBorder(active ? Color.white.opacity(0.85) : BulbTheme.border, lineWidth: 1)
                            )
                    }
                    .buttonStyle(.plain)
                }
            }

            // Fade-out Slider (0s ... 120s)
            HStack(spacing: 12) {
                Image(systemName: "moon.haze.fill")
                    .font(.system(size: 14, weight: .semibold))
                    .foregroundStyle(.white.opacity(0.65))
                    .frame(width: 22, alignment: .center)

                MatteSlider(
                    value: Binding(
                        get: { Double(min(viewModel.state.sleep.fadeOutSecs, 120)) },
                        set: { viewModel.setFadeOutSecs(UInt16($0.rounded()), debounced: true) }
                    ),
                    in: 0...120,
                    step: 5,
                    tint: Color(red: 0.56, green: 0.65, blue: 0.92)
                )

                Text("\(viewModel.state.sleep.fadeOutSecs)s")
                    .font(.system(size: 12, weight: .semibold, design: .monospaced))
                    .foregroundStyle(.white.opacity(0.72))
                    .frame(width: 46, alignment: .trailing)
            }
        }
    }

    // MARK: - Daily Schedule Card

    private var dailyScheduleCard: some View {
        let sched = viewModel.state.sleep.schedule
        return VStack(spacing: 12) {
            HStack {
                Image(systemName: "calendar.badge.clock")
                    .font(.system(size: 15, weight: .semibold))
                    .foregroundStyle(.orange)

                Spacer()

                Toggle(
                    "",
                    isOn: Binding(
                        get: { sched.enabled },
                        set: { enabled in
                            BulbHaptics.tap()
                            viewModel.setSchedule(
                                enabled: enabled,
                                onMinute: sched.onMinute,
                                offMinute: sched.offMinute
                            )
                            if enabled {
                                viewModel.syncClockNow()
                            }
                        }
                    )
                )
                .labelsHidden()
                .tint(.orange)
            }

            HStack(spacing: 12) {
                HStack(spacing: 6) {
                    Image(systemName: "sunrise.fill")
                        .font(.system(size: 14))
                        .foregroundStyle(.orange)
                    DatePicker(
                        "",
                        selection: Binding(
                            get: { BulbViewModel.date(fromMinuteOfDay: sched.onMinute) },
                            set: { date in
                                viewModel.setSchedule(
                                    enabled: sched.enabled,
                                    onMinute: BulbViewModel.minuteOfDay(from: date),
                                    offMinute: sched.offMinute
                                )
                            }
                        ),
                        displayedComponents: .hourAndMinute
                    )
                    .labelsHidden()
                    .colorScheme(.dark)
                }

                Image(systemName: "arrow.right")
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(.white.opacity(0.4))

                HStack(spacing: 6) {
                    Image(systemName: "moon.fill")
                        .font(.system(size: 13))
                        .foregroundStyle(.indigo)
                    DatePicker(
                        "",
                        selection: Binding(
                            get: { BulbViewModel.date(fromMinuteOfDay: sched.offMinute) },
                            set: { date in
                                viewModel.setSchedule(
                                    enabled: sched.enabled,
                                    onMinute: sched.onMinute,
                                    offMinute: BulbViewModel.minuteOfDay(from: date)
                                )
                            }
                        ),
                        displayedComponents: .hourAndMinute
                    )
                    .labelsHidden()
                    .colorScheme(.dark)
                }
            }
            .opacity(sched.enabled ? 1.0 : 0.45)
        }
    }

    // MARK: - 8 Preset Slots (Tap = Recall, Long-Press = Save)

    private var presetsCard: some View {
        VStack(spacing: 10) {
            HStack {
                Image(systemName: "star.fill")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(.yellow)
                Spacer()
                Image(systemName: "hand.tap.fill")
                    .font(.system(size: 11))
                    .foregroundStyle(.white.opacity(0.38))
            }

            let columns = Array(repeating: GridItem(.flexible(), spacing: 8), count: 4)
            LazyVGrid(columns: columns, spacing: 8) {
                ForEach(0..<BulbHardware.presetCount, id: \.self) { idx in
                    let slot = idx < viewModel.presets.count ? viewModel.presets[idx] : PresetSlot()
                    let isActive = viewModel.state.activePreset == UInt8(idx)
                    let justSaved = savedSlotFlash == idx

                    presetButton(index: idx, slot: slot, isActive: isActive, justSaved: justSaved)
                }
            }
        }
    }

    private func presetButton(index: Int, slot: PresetSlot, isActive: Bool, justSaved: Bool) -> some View {
        let preview = presetAccentColor(for: slot)
        return ZStack {
            RoundedRectangle(cornerRadius: 4, style: .continuous)
                .fill(slot.occupied ? preview.opacity(isActive ? 0.34 : 0.18) : BulbTheme.surfaceSubtle)
                .frame(height: 42)
                .overlay(
                    RoundedRectangle(cornerRadius: 4, style: .continuous)
                        .strokeBorder(
                            justSaved ? Color.green : (isActive ? Color.white : BulbTheme.border),
                            lineWidth: (isActive || justSaved) ? 1.5 : 1
                        )
                )

            HStack(spacing: 5) {
                if justSaved {
                    Image(systemName: "checkmark")
                        .font(.system(size: 12, weight: .bold))
                        .foregroundStyle(.green)
                } else if slot.occupied {
                    Image(systemName: presetSymbol(for: slot.mode))
                        .font(.system(size: 12, weight: .semibold))
                        .foregroundStyle(preview)
                }
                Text("\(index + 1)")
                    .font(.system(size: 13, weight: .bold, design: .monospaced))
                    .foregroundStyle(slot.occupied ? .white : .white.opacity(0.35))
            }
        }
        .contentShape(RoundedRectangle(cornerRadius: 4, style: .continuous))
        .onTapGesture {
            if slot.occupied {
                BulbHaptics.tap()
                viewModel.recallPreset(UInt8(index))
            }
        }
        .onLongPressGesture(minimumDuration: 0.45) {
            BulbHaptics.success()
            viewModel.savePreset(UInt8(index))
            savedSlotFlash = index
            Task { @MainActor in
                try? await Task.sleep(for: .milliseconds(700))
                if savedSlotFlash == index {
                    savedSlotFlash = nil
                }
            }
        }
        .accessibilityLabel("Preset \(index + 1)")
    }

    private func presetAccentColor(for slot: PresetSlot) -> Color {
        guard slot.occupied else { return .gray }
        switch slot.mode {
        case let .solid(color):
            return color.previewColor
        case let .builtin(pattern, _):
            return pattern.tileGradient.first ?? .white
        case let .custom(custom):
            switch custom {
            case let .sequence(stops, _, _, _):
                return stops.first?.color.previewColor ?? .white
            case let .paint3x3(leds, _, _):
                return leds[BulbHardware.centerLedIndex].previewColor
            }
        }
    }

    private func presetSymbol(for mode: LightMode) -> String {
        switch mode {
        case .solid: return "circle.fill"
        case let .builtin(pattern, _): return pattern.symbolName
        case let .custom(custom):
            switch custom {
            case .sequence: return "film.stack"
            case .paint3x3: return "square.grid.3x3.fill"
            }
        }
    }

    // MARK: - Device Footer (Identify, Power Limit, Rename)

    private var deviceSettingsCard: some View {
        VStack(spacing: 12) {
            // Identify + Power Limit Slider
            HStack(spacing: 12) {
                Button {
                    BulbHaptics.medium()
                    viewModel.identify()
                } label: {
                    Image(systemName: "flashlight.on.fill")
                        .font(.system(size: 14, weight: .semibold))
                        .foregroundStyle(.yellow)
                        .frame(width: 34, height: 34)
                        .background(BulbTheme.surfaceSubtle, in: RoundedRectangle(cornerRadius: 4, style: .continuous))
                        .overlay(RoundedRectangle(cornerRadius: 4, style: .continuous).strokeBorder(BulbTheme.border, lineWidth: 1))
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Identify Bulb")

                Image(systemName: "bolt.circle.fill")
                    .font(.system(size: 14, weight: .semibold))
                    .foregroundStyle(.white.opacity(0.65))
                    .frame(width: 20, alignment: .center)

                MatteSlider(
                    value: Binding(
                        get: { Double(viewModel.state.powerLimitMa) },
                        set: { viewModel.setPowerLimit(UInt16($0.rounded()), debounced: true) }
                    ),
                    in: Double(BulbHardware.minPowerLimitMa)...Double(BulbHardware.maxPowerLimitMa),
                    step: 10
                )

                Text("\(viewModel.state.powerLimitMa)mA")
                    .font(.system(size: 12, weight: .semibold, design: .monospaced))
                    .foregroundStyle(.white.opacity(0.72))
                    .frame(width: 48, alignment: .trailing)
            }

            BulbDivider()

            // Compact Rename Field
            HStack(spacing: 10) {
                Image(systemName: "pencil")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(.white.opacity(0.55))

                TextField("Name", text: $nameDraft)
                    .font(.system(size: 14, weight: .medium))
                    .foregroundStyle(.white)
                    .submitLabel(.done)
                    .onSubmit {
                        viewModel.setName(nameDraft)
                    }

                if nameDraft.trimmingCharacters(in: .whitespacesAndNewlines) != viewModel.state.name,
                   !nameDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    Button {
                        BulbHaptics.tap()
                        viewModel.setName(nameDraft)
                    } label: {
                        Image(systemName: "checkmark.circle.fill")
                            .font(.system(size: 20))
                            .foregroundStyle(.green)
                    }
                    .buttonStyle(.plain)
                }
            }
        }
    }
}
