//! Every client path must leave the bulb exactly as `bulb_core::text_cmd` and the simulator would.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bulb_client::controller::{execute_text_on_sim_ext, parse_client_text_command};
use bulb_client::*;
use bulb_core::text_cmd::{execute_text_on_sim, parse_text_command, TextResult};
use bulb_core::{
    decode_state, decode_telemetry, BuiltinPattern, Command, LightMode, ProtocolError, VirtualBulb,
    MAX_PACKET_LEN,
};
use bulb_testkit::sim::{apply, bulb, ops, Op};
use bulb_testkit::strategies::unchecked_command;
use bulb_testkit::text::line;
use proptest::collection::vec;
use proptest::prelude::*;

/// A bulb that is reachable only through its GATT characteristics, like real hardware.
struct GattOnly(Arc<Mutex<VirtualBulb>>);

impl GattOnly {
    fn read(
        &self,
        f: impl Fn(&VirtualBulb, &mut [u8]) -> Result<usize, ProtocolError>,
    ) -> Result<Vec<u8>, BulbError> {
        let mut buf = [0u8; MAX_PACKET_LEN];
        let n = f(&self.0.lock().unwrap(), &mut buf)?;
        Ok(buf[..n].to_vec())
    }
}

#[async_trait]
impl BulbTransport for GattOnly {
    fn info(&self) -> BulbDeviceInfo {
        BulbDeviceInfo {
            id: "ble-1".into(),
            name: self.0.lock().unwrap().state.name.to_string(),
            rssi: None,
            kind: TransportKind::Ble,
        }
    }

    async fn write_gatt_command(&self, payload: &[u8]) -> Result<(), BulbError> {
        let written = self.0.lock().unwrap().handle_gatt_write(payload);
        written.expect("the client sent a packet the bulb rejects");
        Ok(())
    }

    async fn read_gatt_state(&self) -> Result<Vec<u8>, BulbError> {
        self.read(VirtualBulb::read_state_gatt)
    }

    async fn read_gatt_telemetry(&self) -> Result<Vec<u8>, BulbError> {
        self.read(VirtualBulb::read_telemetry_gatt)
    }

    async fn read_gatt_frame(&self) -> Result<Vec<u8>, BulbError> {
        self.read(VirtualBulb::read_frame_gatt)
    }
}

fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(future)
}

/// Everything in a result except the message, whose wording may differ by transport.
fn fields(r: &TextResult) -> impl PartialEq + std::fmt::Debug {
    (r.ok, r.gatt_hex.clone(), r.state, r.telemetry, r.frame)
}

proptest! {
    #![proptest_config(bulb_testkit::config())]

    /// `BulbController` interprets text itself over BLE but hands it to the simulator otherwise.
    #[test]
    fn text_means_the_same_on_a_simulator_and_over_ble(
        mut bulb in bulb(), line in line(), preview in any::<bool>(), quoted in any::<bool>(),
    ) {
        bulb.state = line.state;
        let text = if preview { line.preview(quoted) } else { line.text };
        let over_ble = Arc::new(Mutex::new(bulb.clone()));
        let on_sim = Arc::new(Mutex::new(bulb.clone()));
        let ble = BulbController::from_transport(Box::new(GattOnly(over_ble.clone())));
        let sim = BulbController::from_transport(Box::new(
            SimTransport::from_shared("sim-1", on_sim.clone(), None),
        ));

        let expected = fields(&execute_text_on_sim(&mut bulb, &text).unwrap());
        prop_assert_eq!(&fields(&block_on(ble.exec_text(&text)).unwrap()), &expected);
        prop_assert_eq!(&fields(&block_on(sim.exec_text(&text)).unwrap()), &expected);
        prop_assert_eq!(&*over_ble.lock().unwrap(), &bulb);
        prop_assert_eq!(&*on_sim.lock().unwrap(), &bulb);
    }

    /// The client adds commands to the shared grammar but must not change existing ones.
    #[test]
    fn client_grammar_extends_the_shared_one(
        line in line(), preview in any::<bool>(), quoted in any::<bool>(),
    ) {
        let text = if preview { line.preview(quoted) } else { line.text };
        prop_assert_eq!(
            parse_client_text_command(&text, &line.state),
            parse_text_command(&text, &line.state)
        );
    }

    #[test]
    fn arbitrary_client_text_never_panics(mut bulb in bulb(), text in "(ble |sleep |clock )?.{0,24}") {
        let _ = execute_text_on_sim_ext(&mut bulb, &text);
    }

    /// A command that can't be encoded must fail in the client, not on the bulb.
    #[test]
    fn typed_commands_reach_the_bulb_or_report_an_error(bulb in bulb(), cmd in unchecked_command()) {
        let shared = Arc::new(Mutex::new(bulb.clone()));
        let ctrl = BulbController::from_transport(Box::new(GattOnly(shared.clone())));
        match block_on(ctrl.send_command(&cmd)) {
            Ok(hex) => {
                let mut expected = bulb;
                expected.handle_gatt_write(&decode_hex(&hex).unwrap()).unwrap();
                prop_assert_eq!(&*shared.lock().unwrap(), &expected);
            }
            Err(e) => {
                prop_assert!(matches!(e, BulbError::Protocol(_)), "{}", e);
                prop_assert_eq!(&*shared.lock().unwrap(), &bulb);
            }
        }
    }

    #[test]
    fn hex_roundtrips(bytes in vec(any::<u8>(), 0..64), text in ".{0,16}") {
        prop_assert_eq!(&decode_hex(&encode_hex(&bytes)).unwrap(), &bytes);
        let spaced: Vec<_> = bytes.iter().map(|b| format!("{b:02X}")).collect();
        prop_assert_eq!(&decode_hex(&format!("0x{}", spaced.join(" "))).unwrap(), &bytes);
        let _ = decode_hex(&text);
    }

    /// The hub sends each snapshot as JSON fields and as GATT bytes. Clients may read either.
    #[test]
    fn hub_snapshots_carry_one_state_in_both_forms(bulb in bulb()) {
        let sent = WsServerMessage::Devices {
            devices: vec![WsDeviceSnapshot::from_virtual_bulb("sim-1", &bulb)],
        };
        let json = serde_json::to_string(&sent).unwrap();
        let WsServerMessage::Devices { devices } = serde_json::from_str(&json).unwrap() else {
            panic!("message type changed in transit");
        };
        let snapshot = &devices[0];
        let bytes = |hex: &Option<String>| decode_hex(hex.as_deref().unwrap()).unwrap();
        prop_assert_eq!(snapshot.state, bulb.state);
        prop_assert_eq!(decode_state(&bytes(&snapshot.state_hex)).unwrap(), bulb.state);
        prop_assert_eq!(snapshot.telemetry, bulb.telemetry());
        prop_assert_eq!(decode_telemetry(&bytes(&snapshot.telemetry_hex)).unwrap(), bulb.telemetry());
        prop_assert_eq!(&snapshot.name, bulb.state.name.as_str());
    }

    #[test]
    fn normalized_urls_stay_put(
        url in "((http|ws)s?://)?[a-z0-9.]{1,12}(:[0-9]{1,5})?(/[a-z]{0,4}){0,2}",
    ) {
        let once = normalize_ws_url(&url);
        prop_assert!(once.starts_with("ws://") || once.starts_with("wss://"));
        prop_assert_eq!(normalize_ws_url(&once), once);
    }
}

/// The bulb's daily schedule runs on the time the app or CLI sends.
#[test]
fn the_bulb_gets_the_local_time() {
    let before = jiff::Timestamp::now().as_second().max(0) as u64;
    let Command::SyncClock {
        local_minute_of_day,
        unix_secs,
    } = BulbController::local_clock_command()
    else {
        panic!("not a clock command");
    };
    let after = jiff::Timestamp::now().as_second().max(0) as u64;
    assert!(
        (before..=after).contains(&unix_secs),
        "unix_secs {unix_secs} outside {before}..={after}"
    );
    let local = jiff::Timestamp::from_second(unix_secs as i64)
        .unwrap()
        .to_zoned_datetime(jiff::tz::TimeZone::system());
    let expected = local.hour() as u16 * 60 + local.minute() as u16;
    assert_eq!(local_minute_of_day, expected);
}

#[test]
fn each_shortcut_reaches_the_bulb() {
    let shared = Arc::new(Mutex::new(VirtualBulb::default()));
    let ctrl = BulbController::from_transport(Box::new(GattOnly(shared.clone())));
    let bulb = || shared.lock().unwrap().clone();
    let pattern = BuiltinPattern::Aurora;
    let params = pattern.default_params();
    block_on(ctrl.set_builtin_pattern(pattern, params)).unwrap();
    assert_eq!(bulb().state.mode, LightMode::Builtin { pattern, params });
    block_on(ctrl.identify()).unwrap();
    assert!(bulb().identify_remaining_ms > 0);
    block_on(ctrl.sleep_now(0)).unwrap();
    assert!(bulb().is_sleeping);
    block_on(ctrl.wake()).unwrap();
    assert!(bulb().state.power);
    // Previewing a toggle shows the packet that would switch it off, without sending it.
    let preview = block_on(ctrl.exec_text("ble toggle")).unwrap();
    assert_eq!(preview.gatt_hex.as_deref(), Some("010100"));
    for on in [false, true] {
        block_on(ctrl.exec_text("toggle")).unwrap();
        assert_eq!(bulb().state.power, on);
    }
}

proptest! {
    #![proptest_config(bulb_testkit::slow_config())]

    /// Each CLI invocation reopens the state file, so nothing may live only in memory.
    #[test]
    fn a_state_file_behaves_like_one_long_session(ops in ops()) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bulbs.json");
        let mut expected = VirtualBulb::new("Porch Left");
        for op in ops {
            let bulb = SimTransport::open(Some(path.clone()), Some("sim-1")).unwrap();
            let line = match op {
                Op::Command(cmd) => {
                    let ctrl = BulbController::from_transport(Box::new(bulb.clone()));
                    block_on(ctrl.send_command(&cmd)).unwrap();
                    None
                }
                Op::Tick(ms) => Some(format!("sim tick {ms}")),
                Op::Button => Some("sim button".to_string()),
                Op::Battery(mv) => Some(format!("sim battery {mv}")),
                Op::Charging(on) => Some(format!("sim charge {}", if on { "on" } else { "off" })),
            };
            if let Some(line) = line {
                block_on(bulb.exec_sim_text(&line)).unwrap();
            }
            apply(&mut expected, op);
        }
        let store = SimStoreFile::load_or_default(&path).unwrap();
        prop_assert_eq!(&store.bulbs[0].bulb, &expected);
        prop_assert_eq!(store.bulbs.len(), 2);
    }
}
