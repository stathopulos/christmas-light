//! The CLI with a bulb, or a file of simulated bulbs, that has a mode only a later version knows.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bulb_client::*;
use bulb_core::text_cmd::format_mode_brief;
use bulb_core::{BulbState, MAX_PACKET_LEN};
use bulb_testkit::newer::{newer_mode, other_line, NewerBulb};
use bulb_testkit::sim::bulb;
use proptest::collection::vec;
use proptest::prelude::*;

/// A bulb from a later version that is reachable only through its GATT characteristics.
struct NewerGatt(Arc<Mutex<NewerBulb>>);

#[async_trait]
impl BulbTransport for NewerGatt {
    fn info(&self) -> BulbDeviceInfo {
        BulbDeviceInfo {
            id: "ble-1".into(),
            name: "Newer".into(),
            rssi: None,
            kind: TransportKind::Ble,
        }
    }

    async fn write_gatt_command(&self, payload: &[u8]) -> Result<(), BulbError> {
        Ok(self.0.lock().unwrap().write(payload)?)
    }

    async fn read_gatt_state(&self) -> Result<Vec<u8>, BulbError> {
        Ok(self.0.lock().unwrap().read_state())
    }

    async fn read_gatt_telemetry(&self) -> Result<Vec<u8>, BulbError> {
        let mut buf = [0u8; MAX_PACKET_LEN];
        let n = self.0.lock().unwrap().bulb.read_telemetry_gatt(&mut buf)?;
        Ok(buf[..n].to_vec())
    }

    /// This one is optional, and then the client renders the frame itself.
    async fn read_gatt_frame(&self) -> Result<Vec<u8>, BulbError> {
        Err(BulbError::Ble("no frame characteristic".into()))
    }
}

fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
    let runtime = tokio::runtime::Builder::new_current_thread().build();
    runtime.unwrap().block_on(future)
}

proptest! {
    #![proptest_config(bulb_testkit::slow_config())]

    /// The CLI controls everything but the mode, until it is told to choose another one.
    #[test]
    fn a_newer_mode_stays_until_another_is_chosen(
        bulb in bulb(), mode in newer_mode(), lines in vec(other_line(), 1..4),
    ) {
        let newer = Arc::new(Mutex::new(NewerBulb::new(bulb, mode)));
        let ctrl = BulbController::from_transport(Box::new(NewerGatt(newer.clone())));
        for line in ["status"].into_iter().chain(lines) {
            let result = block_on(ctrl.exec_text(line)).unwrap();
            let expected = newer.lock().unwrap().bulb.state;
            let expected = BulbState { mode: result.state.mode, ..expected };
            prop_assert_eq!(result.state, expected, "after {}", line);
            prop_assert_eq!(format_mode_brief(&result.state.mode), "newer pattern", "after {}", line);
            prop_assert!(newer.lock().unwrap().mode.is_some(), "{} replaced the mode", line);
        }
        let result = block_on(ctrl.exec_text("pattern fire")).unwrap();
        prop_assert!(format_mode_brief(&result.state.mode).starts_with("fire"));
        prop_assert!(newer.lock().unwrap().mode.is_none());
    }

    /// The CLI rewrites the whole file, so it mustn't open one with a mode that it can't write back.
    #[test]
    fn a_newer_state_file_is_left_alone(mode in newer_mode(), slot in proptest::option::of(0..8usize)) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bulbs.json");
        let mut store = serde_json::to_value(SimStoreFile::default_bulbs()).unwrap();
        let bulb = &mut store["bulbs"][1]["bulb"];
        let field = match slot {
            Some(slot) => &mut bulb["presets"][slot]["mode"],
            None => &mut bulb["state"]["mode"],
        };
        *field = serde_json::from_str(&mode.json).unwrap();
        std::fs::write(&path, store.to_string()).unwrap();

        prop_assert!(SimTransport::open(Some(path.clone()), None).is_err());
        let old = SimTransport::from_shared("sim-1", Arc::default(), Some(path.clone()));
        prop_assert!(block_on(old.exec_sim_text("off")).is_err());
        prop_assert_eq!(std::fs::read_to_string(&path).unwrap(), store.to_string());
    }
}
