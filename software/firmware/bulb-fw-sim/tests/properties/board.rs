//! The complete firmware on a simulated board, driven the way a person and their apps would.

use bulb_core::text_cmd::execute_text_on_sim;
use bulb_core::{
    estimate_led_current_ma, BulbState, Command, LightMode, Rgbw, VirtualBulb, LED_COUNT,
};
use bulb_fw_core::{BoardHal, BoostOverride, BoostRailState, ResetReason, SAVE_DEBOUNCE_MS};
use bulb_fw_sim::VirtualBoard;
use bulb_testkit::strategies::*;
use bulb_testkit::text::line;
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::select;

#[derive(Debug, Clone)]
enum Event {
    Command(Command),
    Noise(Vec<u8>),
    Console(&'static str),
    Hold(u64),
    Wait(u64),
    Battery(u16),
    Usb(bool),
    BleConnected(bool),
    AdcFails,
    LedTransferFails,
    Reboot(ResetReason),
}

fn event() -> impl Strategy<Value = Event> {
    let console = select(vec![
        "hw boost on",
        "hw boost off",
        "hw boost auto",
        "hw led red",
        "hw led walk",
        "hw led raw 3 255 255 255 255",
        "hw led resume",
        "hw sleep deep 5",
        "hw sleep light 5",
        "hw flash save",
        "diag selfcheck",
        "toggle",
    ]);
    let reason = select(vec![
        ResetReason::PowerOn,
        ResetReason::Software,
        ResetReason::DeepSleepWakeTimer,
        ResetReason::Watchdog,
        ResetReason::Brownout,
    ]);
    prop_oneof![
        8 => command().prop_map(Event::Command),
        1 => vec(any::<u8>(), 0..70).prop_map(Event::Noise),
        2 => console.prop_map(Event::Console),
        2 => prop_oneof![4 => 40..3_500u64, 1 => 8_100..8_500u64].prop_map(Event::Hold),
        3 => prop_oneof![4 => 1..2_000u64, 2 => 5_000..8_000u64, 1 => 300_000..340_000u64]
            .prop_map(Event::Wait),
        // Below or well above the default 3.2 V cutoff.
        2 => prop_oneof![3_000..=3_150u16, 3_500..=4_250u16].prop_map(Event::Battery),
        1 => any::<bool>().prop_map(Event::Usb),
        1 => any::<bool>().prop_map(Event::BleConnected),
        1 => Just(Event::AdcFails),
        1 => Just(Event::LedTransferFails),
        1 => reason.prop_map(Event::Reboot),
    ]
}

fn run(mut board: VirtualBoard, event: Event) -> VirtualBoard {
    match event {
        Event::Command(cmd) => {
            board.send_ble_command(&cmd).unwrap();
        }
        Event::Noise(bytes) => {
            let _ = board.write_gatt_raw(&bytes);
        }
        Event::Console(line) => {
            board.console_cmd(line);
        }
        Event::Hold(ms) => {
            board.app.hal_mut().button_pressed = true;
            board.advance(ms, 25);
            board.app.hal_mut().button_pressed = false;
            board.advance(60, 10);
        }
        Event::Wait(ms) => {
            board.advance(ms, 25);
        }
        Event::Battery(mv) => board.app.hal_mut().set_battery_ocv_mv(mv),
        Event::Usb(on) => {
            board.app.hal_mut().usb_vbus_present = on;
            board.app.hal_mut().usb_host_attached = on;
        }
        Event::BleConnected(true) => {
            board.connect_ble();
        }
        Event::BleConnected(false) => board.disconnect_ble(),
        Event::AdcFails => board.app.hal_mut().inject_adc_error = true,
        Event::LedTransferFails => board.app.hal_mut().inject_led_tx_error = true,
        Event::Reboot(reason) => board = board.reboot(reason),
    }
    board
}

fn check_board(board: &VirtualBoard) -> Result<(), TestCaseError> {
    let app = &board.app;
    let hal = app.hal();
    // The board model records any LED, boost or timing rule the firmware breaks.
    prop_assert_eq!(&hal.violations, &vec![]);
    prop_assert_eq!(hal.flash_ref().nor_violations(), 0);

    let leds = hal.physical_leds();
    prop_assert!(estimate_led_current_ma(&leds) <= app.state().power_limit_ma);
    // The rail stays up for 2 ms after the LEDs go dark.
    let unlit = matches!(
        app.boost_rail_state(),
        BoostRailState::Off | BoostRailState::ShuttingDown { .. }
    ) && leds == [Rgbw::BLACK; LED_COUNT];
    let automatic =
        app.boost_override() == BoostOverride::Auto && app.test_led_override().is_none();
    if app.battery_reading().low_battery_cutoff {
        prop_assert!(app.is_sleeping());
        prop_assert!(unlit, "a depleted battery still powers the LEDs");
    }
    if app.is_sleeping() && automatic {
        prop_assert!(unlit, "the LED rail drains the battery during sleep");
    }
    if board.is_light_sleeping() {
        prop_assert!(!hal.boost_enabled() && !hal.wake_lock_held());
        prop_assert!(!app.ble_stats().connected, "hung up on a client");
    }

    // Clients read what the board is really doing.
    prop_assert_eq!(board.read_ble_state().unwrap(), *app.state());
    prop_assert_eq!(
        board.read_ble_telemetry().unwrap().is_sleeping,
        app.is_sleeping()
    );
    if app.boost_override() == BoostOverride::Auto {
        prop_assert_eq!(board.read_ble_frame().unwrap(), leds);
    }
    Ok(())
}

/// Commands that put a default bulb into `state`, apart from its name and power.
fn setup(state: &BulbState) -> Vec<Command> {
    let mode = match state.mode {
        LightMode::Solid { color } => Command::SetSolidColor { color },
        LightMode::Builtin { pattern, params } => Command::SetBuiltinPattern { pattern, params },
        LightMode::Custom { custom } => Command::SetCustomPattern { custom },
        LightMode::Unknown => unreachable!("no command sets it"),
    };
    vec![mode, Command::SetSleepConfig { sleep: state.sleep }]
}

proptest! {
    #![proptest_config(bulb_testkit::slow_config())]

    #[test]
    fn hardware_rules_hold_whatever_happens(events in vec(event(), 1..20)) {
        let mut board = VirtualBoard::new();
        for event in events {
            let what = format!("{event:?}");
            board = run(board, event);
            board.advance(40, 4);
            check_board(&board).map_err(|e| TestCaseError::fail(format!("after {what}: {e}")))?;
        }
    }

    /// Li-ion cells are damaged by deep discharge, so no command may bring the bulb back.
    #[test]
    fn a_depleted_bulb_shuts_down_and_stays_off(
        before in vec(command(), 0..4), mv in 3_000..=3_100u16, after in vec(command(), 1..8),
    ) {
        let mut board = VirtualBoard::new();
        for cmd in &before {
            board.send_ble_command(cmd).unwrap();
        }
        let mut sleep = board.app.state().sleep;
        sleep.low_battery_mv = 3_300;
        for cmd in [Command::SetSleepConfig { sleep }, Command::Wake] {
            board.send_ble_command(&cmd).unwrap();
        }
        board.advance(100, 4);
        board.app.hal_mut().set_battery_ocv_mv(mv);
        board.advance(45_000, 250);
        prop_assert!(board.app.battery_reading().low_battery_cutoff);
        check_board(&board)?;

        for cmd in after {
            // Choosing a new cutoff voltage deliberately starts over.
            if matches!(cmd, Command::SetSleepConfig { .. }) {
                continue;
            }
            board.send_ble_command(&cmd).unwrap();
            prop_assert!(!board.read_ble_state().unwrap().power, "{:?} woke it", cmd);
            board.advance(40, 4);
            check_board(&board)?;
        }
    }

    /// The apps preview with `VirtualBulb`, so the firmware must not add rules of its own.
    #[test]
    fn firmware_and_simulator_stay_in_step(
        // Some long enough for a bulb that is off to rest. The apps must not notice.
        steps in vec((command(), prop_oneof![9 => 0..20_000u64, 1 => 300_000..400_000u64]), 1..12),
    ) {
        let mut board = VirtualBoard::new();
        let mut sim = VirtualBulb::default();
        for (mut cmd, ms) in steps {
            // Each has its own battery model, so keep both far from the cutoff.
            if let Command::SetSleepConfig { sleep } = &mut cmd {
                sleep.low_battery_mv = sleep.low_battery_mv.min(3000);
            }
            board.send_ble_command(&cmd).unwrap();
            board.advance(ms, 50);
            // The firmware catches up with the time when it wakes from light sleep.
            if board.is_light_sleeping() {
                board.step_now();
            }
            sim.apply_command(cmd);
            sim.tick(ms);

            let (fw, expected) = (board.app.telemetry(), sim.telemetry());
            prop_assert_eq!(board.app.state(), &sim.state, "after {:?} and {} ms", cmd, ms);
            prop_assert_eq!(board.app.presets(), &sim.presets);
            prop_assert_eq!(fw.is_sleeping, expected.is_sleeping);
            prop_assert_eq!(fw.sleep_remaining_secs, expected.sleep_remaining_secs);
            prop_assert_eq!(fw.uptime_secs, expected.uptime_secs);
            prop_assert_eq!(fw.clock_synced, expected.clock_synced);
            prop_assert_eq!(fw.local_minute_of_day, expected.local_minute_of_day);
        }
    }

    #[test]
    fn the_usb_console_understands_the_same_text(line in line()) {
        let mut board = VirtualBoard::new();
        let mut sim = VirtualBulb::default();
        for cmd in setup(&line.state) {
            board.send_ble_command(&cmd).unwrap();
            sim.apply_command(cmd);
        }
        let (ok, response) = board.console_cmd(&line.text);
        prop_assert!(ok, "{}", response);
        execute_text_on_sim(&mut sim, &line.text).unwrap();
        prop_assert_eq!(board.app.state(), &sim.state);
        prop_assert_eq!(board.app.is_sleeping(), sim.is_sleeping);

        let preview = format!("ble {}", line.text);
        let (_, response) = board.console_cmd(&preview);
        prop_assert_eq!(response.trim_end(), execute_text_on_sim(&mut sim, &preview).unwrap().message);
    }

    #[test]
    fn settings_survive_a_power_cycle(commands in vec(command(), 1..12)) {
        let mut board = VirtualBoard::new();
        // Booting saves once by itself. Let that finish so only the commands cause the next save.
        board.advance(SAVE_DEBOUNCE_MS + 100, 50);
        for cmd in &commands {
            board.send_ble_command(cmd).unwrap();
        }
        board.advance(SAVE_DEBOUNCE_MS + 100, 50);
        let (before, presets) = (*board.app.state(), *board.app.presets());
        let board = board.reboot(ResetReason::PowerOn);
        // A timer may have switched it off since the save. Only commands are written to flash.
        let after = BulbState { power: before.power, ..*board.app.state() };
        prop_assert_eq!(after, before);
        prop_assert_eq!(board.app.presets(), &presets);
    }
}

/// Shrunk from `hardware_rules_hold_whatever_happens`. Restarting a fade published a brighter
/// frame than the LEDs went on to show, and the next one looked unchanged so it wasn't sent.
#[test]
fn restarting_a_fade_publishes_the_frame_on_the_leds() {
    let mut board = VirtualBoard::new();
    for fade_out_secs in [8, 10] {
        board
            .send_ble_command(&Command::SleepNow { fade_out_secs })
            .unwrap();
        board.advance(40, 4);
        check_board(&board).unwrap();
    }
}
