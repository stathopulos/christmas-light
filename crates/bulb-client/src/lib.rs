//! `bulb-client` — Shared async Rust client, transports, and controller for the Rechargeable RGB Christmas Bulb.
//!
//! Provides:
//! - [`BulbTransport`]: async low-level BLE GATT transport trait
//! - [`SimTransport`]: local [`bulb_core::VirtualBulb`] transport with real binary GATT roundtrip and multi-bulb JSON persistence
//! - [`BtleplugTransport`]: real BLE GATT transport via `btleplug` (feature `ble`, enabled by default)
//! - [`WsSimTransport`]: WebSocket client connecting to a running `bulb sim-server` hub
//! - [`BulbController`]: high-level typed wrapper with auto wall-clock sync and shared text command execution

#[cfg(feature = "ble")]
pub mod ble;
pub mod controller;
pub mod error;
pub mod hex;
pub mod sim;
pub mod transport;
pub mod ws;

#[cfg(feature = "ble")]
pub use ble::{connect_ble, scan_ble, BtleplugTransport};
pub use controller::BulbController;
pub use error::BulbError;
pub use hex::{decode_hex, encode_hex};
pub use sim::{list_sim_devices, SimStoreEntry, SimStoreFile, SimTransport};
pub use transport::{BulbDeviceInfo, BulbTransport, TransportKind};
pub use ws::{
    list_ws_devices, normalize_ws_url, WsClientMessage, WsDeviceSnapshot, WsServerMessage,
    WsSimTransport,
};

#[cfg(test)]
mod tests {
    use super::*;
    use bulb_core::{
        decode_frame, decode_state, decode_telemetry, encode_command, BuiltinPattern, Command,
        LightMode, Rgbw, MAX_PACKET_LEN,
    };
    use tempfile::tempdir;

    #[tokio::test]
    async fn watch_ticks_keep_other_clients_changes_and_ids_win_over_names() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bulbs.json");
        let open = |id| SimTransport::open(Some(path.clone()), Some(id)).unwrap();
        let watch = open("sim-1");
        let other = BulbController::from_transport(Box::new(open("sim-1")));
        other.set_power(false).await.unwrap();
        other.exec_text("name sim-2").await.unwrap();
        watch.exec_sim_text("sim tick 150ms").await.unwrap();
        assert!(
            !decode_state(&watch.read_gatt_state().await.unwrap())
                .unwrap()
                .power
        );
        assert!(
            !decode_state(&open("sim-1").read_gatt_state().await.unwrap())
                .unwrap()
                .power
        );
        assert_eq!(open("sim-2").info().name, "Tree Top");
    }

    #[tokio::test]
    async fn sim_transport_gatt_binary_roundtrip() {
        let transport = SimTransport::in_memory("Porch Left");
        assert_eq!(transport.info().name, "Porch Left");
        assert_eq!(transport.info().kind, TransportKind::Sim);

        // Encode a real binary GATT command and write raw bytes.
        let mut buf = [0u8; MAX_PACKET_LEN];
        let n = encode_command(
            &Command::SetBuiltinPattern {
                pattern: BuiltinPattern::Aurora,
                params: BuiltinPattern::Aurora.default_params(),
            },
            &mut buf,
        )
        .unwrap();
        transport.write_gatt_command(&buf[..n]).await.unwrap();

        let state_bytes = transport.read_gatt_state().await.unwrap();
        let state = decode_state(&state_bytes).unwrap();
        assert_eq!(state.name.as_str(), "Porch Left");
        assert!(matches!(
            state.mode,
            LightMode::Builtin {
                pattern: BuiltinPattern::Aurora,
                ..
            }
        ));

        let telemetry_bytes = transport.read_gatt_telemetry().await.unwrap();
        let telemetry = decode_telemetry(&telemetry_bytes).unwrap();
        assert_eq!(telemetry.battery_mv, 4050);
        assert!(!telemetry.is_sleeping);

        let frame_bytes = transport.read_gatt_frame().await.unwrap();
        assert_eq!(frame_bytes.len(), 36);
        let frame = decode_frame(&frame_bytes).unwrap();
        assert!(frame
            .iter()
            .any(|px| px.r > 0 || px.g > 0 || px.b > 0 || px.w > 0));
    }

    #[tokio::test]
    async fn sim_transport_multi_bulb_persistence_save_and_reload() {
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("bulbs.json");

        // Open default "Porch Left", change color & brightness.
        {
            let transport =
                SimTransport::open(Some(state_path.clone()), Some("Porch Left")).unwrap();
            let ctrl = BulbController::connect(Box::new(transport)).await.unwrap();
            ctrl.set_solid_color(Rgbw::new(255, 64, 16, 8))
                .await
                .unwrap();
            ctrl.set_brightness(140).await.unwrap();
        }

        // Open second bulb "Tree Top" in the same JSON store and set pattern.
        {
            let transport = SimTransport::open(Some(state_path.clone()), Some("Tree Top")).unwrap();
            let ctrl = BulbController::connect(Box::new(transport)).await.unwrap();
            ctrl.exec_text("pattern snowfall speed=180").await.unwrap();
        }

        // Create a brand new named third bulb in the same store.
        {
            let transport = SimTransport::open(Some(state_path.clone()), Some("Mantel")).unwrap();
            let ctrl = BulbController::connect(Box::new(transport)).await.unwrap();
            ctrl.exec_text("color gold").await.unwrap();
        }

        // Verify all 3 bulbs are listed.
        let devices = list_sim_devices(Some(&state_path)).unwrap();
        assert_eq!(devices.len(), 3);
        let names: Vec<&str> = devices.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["Porch Left", "Tree Top", "Mantel"]);

        // Re-open "Porch Left" and verify persisted color & brightness survived reload.
        let reloaded = SimTransport::open(Some(state_path.clone()), Some("Porch Left")).unwrap();
        let ctrl = BulbController::from_transport(Box::new(reloaded));
        let st = ctrl.read_state().await.unwrap();
        assert_eq!(st.brightness, 140);
        assert_eq!(
            st.mode,
            LightMode::Solid {
                color: Rgbw::new(255, 64, 16, 8)
            }
        );

        // Re-open "Tree Top" by id and verify its pattern survived independently.
        let reloaded_tree = SimTransport::open(Some(state_path), Some("sim-2")).unwrap();
        let ctrl_tree = BulbController::from_transport(Box::new(reloaded_tree));
        let st_tree = ctrl_tree.read_state().await.unwrap();
        assert!(matches!(
            st_tree.mode,
            LightMode::Builtin {
                pattern: BuiltinPattern::Snowfall,
                params,
            } if params.speed == 180
        ));
    }

    #[tokio::test]
    async fn controller_connect_syncs_clock_and_exec_text() {
        let transport = SimTransport::in_memory("Office");
        let ctrl = BulbController::connect(Box::new(transport)).await.unwrap();

        let tel = ctrl.read_telemetry().await.unwrap();
        assert!(tel.clock_synced, "connect() must auto-sync wall clock");

        // Pattern command
        let r1 = ctrl
            .exec_text("pattern fire speed=175 intensity=230")
            .await
            .unwrap();
        assert!(r1.ok);
        assert!(r1.gatt_hex.is_some());
        assert!(matches!(
            r1.state.mode,
            LightMode::Builtin {
                pattern: BuiltinPattern::Fire,
                params,
            } if params.speed == 175 && params.intensity == 230
        ));

        // Sleep timer + sim tick through fade-out into deep sleep
        let r2 = ctrl.exec_text("sleep timer 1m fade=10").await.unwrap();
        assert_eq!(r2.state.sleep.timer_mins, 1);
        assert_eq!(r2.telemetry.sleep_remaining_secs, 60);

        let r3 = ctrl.exec_text("sim tick 75s").await.unwrap();
        assert!(r3.telemetry.is_sleeping);
        assert!(!r3.state.power);

        // Physical button wakes bulb back up
        let r4 = ctrl.exec_text("sim button").await.unwrap();
        assert!(!r4.telemetry.is_sleeping);
        assert!(r4.state.power);

        // BLE inspect does not mutate bulb state
        let before = ctrl.read_state().await.unwrap();
        let r5 = ctrl.exec_text("ble color #112233").await.unwrap();
        assert!(r5.message.contains("gatt (6 bytes)"));
        assert!(r5.gatt_hex.as_deref().unwrap().starts_with("010311223300"));
        assert_eq!(ctrl.read_state().await.unwrap(), before);

        // Presets inspection works on SimTransport
        let r6 = ctrl.exec_text("presets").await.unwrap();
        assert!(r6.message.contains("presets:"));
        assert!(r6.message.contains("[1]"));
    }

    #[test]
    fn hex_and_ws_url_helpers() {
        let bytes = [0x01, 0x03, 0xff, 0x00, 0x0a, 0xbc];
        let encoded = encode_hex(&bytes);
        assert_eq!(encoded, "0103ff000abc");
        assert_eq!(decode_hex(&encoded).unwrap(), bytes);
        assert_eq!(decode_hex("0x01 03 FF 00 0A BC").unwrap(), bytes);
        assert!(decode_hex("abc").is_err());

        assert_eq!(
            normalize_ws_url("http://127.0.0.1:9753"),
            "ws://127.0.0.1:9753/ws"
        );
        assert_eq!(
            normalize_ws_url("ws://127.0.0.1:9753/ws"),
            "ws://127.0.0.1:9753/ws"
        );
        assert_eq!(
            normalize_ws_url("https://example.com:8443/"),
            "wss://example.com:8443/ws"
        );
    }
}
