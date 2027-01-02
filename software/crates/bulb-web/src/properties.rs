//! The app must agree with the bulb and hub it talks to, using their own types on the other end.

use bulb_client::{WsDeviceSnapshot, WsServerMessage};
use bulb_core::text_cmd::{bytes_to_hex, execute_text_on_sim};
use bulb_core::{BuiltinPattern, BulbState, Command, Rgbw, VirtualBulb, MAX_PACKET_LEN};
use bulb_testkit::newer::{newer_mode, other_command, NewerBulb};
use bulb_testkit::sim::{bulb, tick_ms};
use bulb_testkit::strategies::unchecked_command;
use bulb_testkit::text::line;
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::select;

use crate::model::*;
use crate::ui::mode_label;

/// The app connected over Bluetooth to a bulb that only exchanges GATT bytes with it.
struct Link {
    app: AppModel,
    bulb: VirtualBulb,
}

impl Link {
    fn new(bulb: VirtualBulb) -> Self {
        let mut app = AppModel::new(true);
        app.on_ble_connected("b1", bulb.state.name.as_str());
        let mut link = Self { app, bulb };
        link.notify();
        link
    }

    /// The bulb notifies its state after every write and its telemetry once a second.
    fn notify(&mut self) {
        let mut buf = [0u8; MAX_PACKET_LEN];
        for kind in ["state", "telemetry"] {
            let n = match kind {
                "state" => self.bulb.read_state_gatt(&mut buf),
                _ => self.bulb.read_telemetry_gatt(&mut buf),
            }
            .unwrap();
            let known = self
                .app
                .on_gatt_notify(TransportKind::Ble, "b1", kind, &buf[..n], 0.0);
            assert_eq!(known, Ok(true));
        }
    }

    fn deliver(&mut self, out: Option<OutAction>) {
        let Some(OutAction::BleGattWrite { device_id, bytes }) = out else {
            panic!("expected a Bluetooth write, got {out:?}");
        };
        assert_eq!(device_id, "b1");
        self.bulb
            .handle_gatt_write(&bytes)
            .expect("the app sent a packet the bulb rejects");
    }

    fn check_prediction(&self) -> Result<(), TestCaseError> {
        let (shown, actual) = (self.app.active_telemetry(), self.bulb.telemetry());
        prop_assert_eq!(self.app.active_state(), self.bulb.state);
        prop_assert_eq!(shown.is_sleeping, actual.is_sleeping);
        prop_assert_eq!(shown.clock_synced, actual.clock_synced);
        prop_assert_eq!(shown.local_minute_of_day, actual.local_minute_of_day);
        Ok(())
    }
}

#[derive(Debug, Clone)]
enum Step {
    Send(Command),
    Wait(u64),
}

proptest! {
    #![proptest_config(bulb_testkit::config())]

    /// Controls update before the bulb answers. A wrong guess flickers when the answer arrives.
    #[test]
    fn optimistic_updates_match_what_the_bulb_then_reports(
        bulb in bulb(),
        steps in vec(prop_oneof![
            3 => unchecked_command().prop_map(Step::Send),
            1 => tick_ms().prop_map(Step::Wait),
        ], 1..12),
        tab in select(vec![ActiveTab::White, ActiveTab::Color, ActiveTab::Patterns, ActiveTab::Custom]),
    ) {
        let mut link = Link::new(bulb);
        for step in steps {
            match step {
                Step::Send(cmd) => {
                    // Slots saved before this session are unknown until the bulb reports them.
                    let guessable = !matches!(cmd, Command::RecallPreset { slot }
                        if link.app.active_device().presets().get(slot as usize).is_some_and(|p| !p.occupied));
                    let Ok((_, out)) = link.app.dispatch_command(cmd, 0.0) else { continue };
                    // Telemetry doesn't say whether a countdown is the timer or a fade.
                    let fading = link.bulb.fade_remaining_ms > 0;
                    link.deliver(out);
                    if guessable {
                        link.check_prediction()
                            .map_err(|e| TestCaseError::fail(format!("after {cmd:?}: {e}")))?;
                        if !fading {
                            prop_assert_eq!(
                                link.app.active_telemetry().sleep_remaining_secs,
                                link.bulb.telemetry().sleep_remaining_secs,
                                "countdown after {:?}", cmd
                            );
                        }
                        // The echo of the user's own change must not switch the tab they're on.
                        link.app.active_tab = tab;
                        link.notify();
                        prop_assert_eq!(link.app.active_tab, tab);
                    }
                }
                Step::Wait(ms) => link.bulb.tick(ms),
            }
            link.notify();
            link.check_prediction()?;
        }
    }

    #[test]
    fn terminal_commands_match_the_simulator(mut bulb in bulb(), line in line(), preview in any::<bool>()) {
        prop_assume!(!matches!(line.command, Command::RecallPreset { .. }));
        bulb.state = line.state;
        let text = if preview { format!("ble {}", line.text) } else { line.text };
        let mut link = Link::new(bulb.clone());
        let (result, out) = link.app.execute_text_cmd(&text, 0.0).unwrap();
        prop_assert_eq!(out.is_some(), !preview);
        if out.is_some() {
            link.deliver(out);
        }
        let expected = execute_text_on_sim(&mut bulb, &text).unwrap();
        prop_assert_eq!(result.gatt_hex, expected.gatt_hex);
        prop_assert_eq!(result.state, expected.state);
        prop_assert_eq!(link.bulb, bulb);
    }

    /// The hub serializes `bulb-client` types. The app parses them with its own.
    #[test]
    fn hub_messages_reach_the_right_bulb(bulb in bulb(), line in line()) {
        let mut app = AppModel::new(false);
        app.on_ws_status(WsStatus::Connected);
        let listing = WsServerMessage::Devices {
            devices: vec![WsDeviceSnapshot::from_virtual_bulb("sim-9", &bulb)],
        };
        prop_assert_eq!(app.on_ws_devices_json(&serde_json::to_string(&listing).unwrap(), 0.0), Ok(1));
        prop_assert_eq!(&app.active_id, "ws:sim-9");
        prop_assert_eq!(app.active_state(), bulb.state);
        prop_assert_eq!(app.active_telemetry(), bulb.telemetry());

        let mut bulb = bulb;
        bulb.state = line.state;
        let result = execute_text_on_sim(&mut bulb, &line.text).unwrap();
        let reply = WsServerMessage::TextResult { device_id: "sim-9".into(), result };
        app.on_ws_text_result_json(&serde_json::to_string(&reply).unwrap(), 0.0);
        prop_assert_eq!(app.active_state(), bulb.state);
        prop_assert_eq!(app.active_telemetry(), bulb.telemetry());

        // Presets aren't in any of these messages, so only the hub can list them.
        let (device_id, line) = ("sim-9".into(), "presets".to_string());
        let (_, out) = app.execute_text_cmd(&line, 0.0).unwrap();
        prop_assert_eq!(out, Some(OutAction::WsTextCmd { device_id, line }));
    }

    #[test]
    fn hex_and_times_roundtrip(bytes in vec(any::<u8>(), 0..64), minute in 0..1440u16, text in ".{0,12}") {
        prop_assert_eq!(hex_to_bytes(&bytes_to_hex(&bytes)), Some(bytes));
        prop_assert_eq!(parse_hhmm(&format_hhmm(minute)), Some(minute));
        let _ = (hex_to_bytes(&text), parse_hhmm(&text));
    }

    /// Kelvin isn't transmitted, so the slider position is recovered from the tint.
    #[test]
    fn the_temperature_slider_reopens_on_the_same_tint(step in 0..=94u16, w in any::<u8>()) {
        let color = Rgbw { w, ..Rgbw::from_kelvin(1800 + step * 50) };
        prop_assume!(color != Rgbw::BLACK);
        let shown = Rgbw::from_kelvin(white_temperature(color).expect("a slider color is a white"));
        prop_assert_eq!((shown.r, shown.g, shown.b), (color.r, color.g, color.b));
    }
}

/// What the app shows for a bulb that plays something newer than the app.
fn check_newer(app: &AppModel, bulb: &NewerBulb) -> Result<(), TestCaseError> {
    let shown = app.active_state();
    prop_assert_eq!(mode_label(shown.mode), "Newer pattern");
    let mode = bulb.bulb.state.mode;
    prop_assert_eq!(BulbState { mode, ..shown }, bulb.bulb.state);
    // No color, step or pattern setting is offered for it.
    prop_assert_eq!(
        app.picker_target()
            .filter(|_| app.active_tab == ActiveTab::Patterns),
        None
    );
    prop_assert!(!app.playing_custom());
    Ok(())
}

proptest! {
    #![proptest_config(bulb_testkit::config())]

    #[test]
    fn a_newer_mode_stays_until_another_is_chosen(
        bulb in bulb(), mode in newer_mode(), commands in vec(other_command(), 0..6), over_hub in any::<bool>(),
    ) {
        let mut bulb = NewerBulb::new(bulb, mode);
        let mut app = AppModel::new(true);
        let transport = if over_hub {
            app.on_ws_status(WsStatus::Connected);
            // The hub sends JSON first, for all of its bulbs, and packets from then on.
            let mut state = serde_json::to_value(bulb.bulb.state).unwrap();
            state["mode"] = serde_json::from_str(&bulb.mode.as_ref().unwrap().json).unwrap();
            let telemetry = bulb.bulb.telemetry();
            let listing = serde_json::json!({
                "type": "devices",
                "devices": [
                    { "id": "b1", "name": "Newer", "state": state, "telemetry": telemetry },
                    { "id": "b2", "name": "Other", "state": BulbState::default(), "telemetry": telemetry },
                ],
            });
            prop_assert_eq!(app.on_ws_devices_json(&listing.to_string(), 0.0), Ok(2));
            check_newer(&app, &bulb)?;
            TransportKind::Ws
        } else {
            app.on_ble_connected("b1", "Newer");
            TransportKind::Ble
        };
        let notify = |app: &mut AppModel, bulb: &NewerBulb| {
            let known = app.on_gatt_notify(transport, "b1", "state", &bulb.read_state(), 0.0);
            assert_eq!(known, Ok(true));
        };
        notify(&mut app, &bulb);
        check_newer(&app, &bulb)?;
        prop_assert_eq!(app.active_tab, ActiveTab::Patterns);

        // The packet has the bytes of the mode and the listing doesn't. That isn't a change.
        app.active_tab = ActiveTab::Color;
        notify(&mut app, &bulb);
        prop_assert_eq!(app.active_tab, ActiveTab::Color);

        for command in commands {
            let packet = match app.dispatch_command(command, 0.0).unwrap().1 {
                Some(OutAction::BleGattWrite { bytes, .. }) => bytes,
                Some(OutAction::WsGattWrite { hex, .. }) => hex_to_bytes(&hex).unwrap(),
                out => panic!("nothing sent: {out:?}"),
            };
            prop_assert_eq!(bulb_core::decode_command(&packet), Ok(command));
            prop_assert_eq!(mode_label(app.active_state().mode), "Newer pattern", "after {:?}", command);
            if let Command::SavePreset { slot } = command {
                let slot = app.active_device().presets()[slot as usize];
                prop_assert!(slot.occupied);
                prop_assert_eq!(mode_label(slot.mode), "Newer pattern");
            }
            bulb.write(&packet).unwrap();
            notify(&mut app, &bulb);
            check_newer(&app, &bulb)?;
        }

        let pattern = BuiltinPattern::Fire;
        let params = app.active_pattern_params(pattern);
        prop_assert_eq!(params, pattern.default_params());
        app.dispatch_command(Command::SetBuiltinPattern { pattern, params }, 0.0).unwrap();
        // An echo from before the choice must not undo it.
        notify(&mut app, &bulb);
        prop_assert_eq!(mode_label(app.active_state().mode), "Fire");
    }
}

#[derive(Debug, Clone)]
enum Event {
    BleConnected(u8),
    BleDisconnected(u8),
    WsStatus(WsStatus),
    WsListing(Vec<u8>),
    Select(prop::sample::Index),
    Send(Command),
}

fn event() -> impl Strategy<Value = Event> {
    let status = select(vec![
        WsStatus::Disconnected,
        WsStatus::Connecting,
        WsStatus::Connected,
        WsStatus::Error,
    ]);
    prop_oneof![
        (0..3u8).prop_map(Event::BleConnected),
        (0..3u8).prop_map(Event::BleDisconnected),
        status.prop_map(Event::WsStatus),
        vec(0..4u8, 0..4).prop_map(Event::WsListing),
        any::<prop::sample::Index>().prop_map(Event::Select),
        unchecked_command().prop_map(Event::Send),
    ]
}

proptest! {
    #![proptest_config(bulb_testkit::config())]

    /// Bulbs come and go while the user taps. A command must only reach the bulb on screen.
    #[test]
    fn commands_always_go_to_the_selected_bulb(events in vec(event(), 0..40)) {
        let mut app = AppModel::new(true);
        for event in events {
            match event {
                Event::BleConnected(id) => { app.on_ble_connected(&format!("b{id}"), "Mantel"); }
                Event::BleDisconnected(id) => app.on_ble_disconnected(&format!("b{id}")),
                Event::WsStatus(status) => app.on_ws_status(status),
                // The JavaScript bridge drops messages unless the socket is open.
                Event::WsListing(_) if app.ws_status != WsStatus::Connected => {}
                Event::WsListing(ids) => {
                    let devices = ids.iter().map(|id| {
                        WsDeviceSnapshot::from_virtual_bulb(format!("s{id}"), &VirtualBulb::default())
                    });
                    let listing = WsServerMessage::Devices { devices: devices.collect() };
                    app.on_ws_devices_json(&serde_json::to_string(&listing).unwrap(), 0.0).unwrap();
                }
                Event::Select(index) => {
                    let id = index.get(&app.devices).id.clone();
                    prop_assert!(app.select_device(&id));
                    prop_assert_eq!(&app.active_id, &id);
                }
                Event::Send(cmd) => {
                    let (id, transport) = {
                        let bulb = app.active_device();
                        (bulb.remote_id.clone(), bulb.transport())
                    };
                    let Ok((hex, out)) = app.dispatch_command(cmd, 0.0) else { continue };
                    let expected = match transport {
                        TransportKind::Sim => None,
                        TransportKind::Ble => Some(OutAction::BleGattWrite {
                            device_id: id,
                            bytes: hex_to_bytes(&hex).unwrap(),
                        }),
                        TransportKind::Ws => Some(OutAction::WsGattWrite { device_id: id, hex }),
                    };
                    prop_assert_eq!(out, expected);
                }
            }
            let mut ids: Vec<_> = app.devices.iter().map(|d| d.id.as_str()).collect();
            prop_assert!(ids.contains(&app.active_id.as_str()), "selected bulb is gone");
            prop_assert!(ids.starts_with(&["local-1", "local-2"]));
            ids.sort_unstable();
            ids.dedup();
            prop_assert_eq!(ids.len(), app.devices.len(), "a bulb is listed twice");
        }
    }
}
