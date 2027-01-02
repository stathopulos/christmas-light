//! Typed `wasm-bindgen` bindings to `ble_bridge.js` (`window.BulbBridge`).
//!
//! Includes lightweight native stubs so `cargo check` and `cargo test` run cleanly on host targets.

#[cfg(target_arch = "wasm32")]
mod imp {
    use js_sys::{Array, Object};
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen]
    extern "C" {
        #[wasm_bindgen(js_namespace = BulbBridge, js_name = isBleSupported)]
        pub fn is_ble_supported() -> bool;

        #[wasm_bindgen(js_namespace = BulbBridge, js_name = registerCallbacks)]
        pub fn register_callbacks(cbs: &Object);

        #[wasm_bindgen(js_namespace = BulbBridge, js_name = connectBle)]
        pub fn connect_ble(
            service_uuid: &str,
            cmd_uuid: &str,
            state_uuid: &str,
            telem_uuid: &str,
            frame_uuid: &str,
            diag_uuid: &str,
        );

        #[wasm_bindgen(js_namespace = BulbBridge, js_name = connectingBle)]
        pub fn connecting_ble() -> Array;

        #[wasm_bindgen(js_namespace = BulbBridge, js_name = disconnectBle)]
        pub fn disconnect_ble(id: &str);

        #[wasm_bindgen(js_namespace = BulbBridge, js_name = writeBle)]
        pub fn write_ble(id: &str, bytes: &[u8]) -> bool;

        #[wasm_bindgen(js_namespace = BulbBridge, js_name = copyText)]
        pub fn copy_text(text: &str, device_id: &str, token: &str);

        #[wasm_bindgen(js_namespace = BulbBridge, js_name = connectWs)]
        pub fn connect_ws(url: &str);

        #[wasm_bindgen(js_namespace = BulbBridge, js_name = disconnectWs)]
        pub fn disconnect_ws();

        #[wasm_bindgen(js_namespace = BulbBridge, js_name = isWsConnected)]
        pub fn is_ws_connected() -> bool;

        #[wasm_bindgen(js_namespace = BulbBridge, js_name = wsSendGattWrite)]
        pub fn ws_send_gatt_write(device_id: &str, hex: &str) -> bool;

        #[wasm_bindgen(js_namespace = BulbBridge, js_name = wsSendTextCmd)]
        pub fn ws_send_text_cmd(device_id: &str, line: &str) -> bool;
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(dead_code)]
mod imp {
    use js_sys::{Array, Object};

    pub fn is_ble_supported() -> bool {
        false
    }
    pub fn register_callbacks(_cbs: &Object) {}
    pub fn connect_ble(
        _service_uuid: &str,
        _cmd_uuid: &str,
        _state_uuid: &str,
        _telem_uuid: &str,
        _frame_uuid: &str,
        _diag_uuid: &str,
    ) {
    }
    pub fn connecting_ble() -> Array {
        Array::new()
    }
    pub fn disconnect_ble(_id: &str) {}
    pub fn write_ble(_id: &str, _bytes: &[u8]) -> bool {
        false
    }
    pub fn copy_text(_text: &str, _device_id: &str, _token: &str) {}
    pub fn connect_ws(_url: &str) {}
    pub fn disconnect_ws() {}
    pub fn is_ws_connected() -> bool {
        false
    }
    pub fn ws_send_gatt_write(_device_id: &str, _hex: &str) -> bool {
        false
    }
    pub fn ws_send_text_cmd(_device_id: &str, _line: &str) -> bool {
        false
    }
}

pub use imp::*;
