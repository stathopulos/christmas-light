//! Typed `wasm-bindgen` bindings to `ble_bridge.js` (`window.BulbBridge`).

use js_sys::{Array, Object};
use wasm_bindgen::prelude::*;

#[wasm_bindgen(js_namespace = BulbBridge)]
extern "C" {
    #[wasm_bindgen(js_name = isBleSupported)]
    pub fn is_ble_supported() -> bool;

    #[wasm_bindgen(js_name = registerCallbacks)]
    pub fn register_callbacks(callbacks: &Object);

    #[wasm_bindgen(js_name = connectBle)]
    pub fn connect_ble(
        service_uuid: &str,
        cmd_uuid: &str,
        state_uuid: &str,
        telem_uuid: &str,
        frame_uuid: &str,
        diag_uuid: &str,
    );

    #[wasm_bindgen(js_name = connectingBle)]
    pub fn connecting_ble() -> Array;

    #[wasm_bindgen(js_name = disconnectBle)]
    pub fn disconnect_ble(id: &str);

    #[wasm_bindgen(js_name = writeBle)]
    pub fn write_ble(id: &str, bytes: &[u8]) -> bool;

    #[wasm_bindgen(js_name = copyText)]
    pub fn copy_text(text: &str, device_id: &str, token: &str);

    #[wasm_bindgen(js_name = connectWs)]
    pub fn connect_ws(url: &str);

    #[wasm_bindgen(js_name = disconnectWs)]
    pub fn disconnect_ws();

    #[wasm_bindgen(js_name = wsSendGattWrite)]
    pub fn ws_send_gatt_write(device_id: &str, hex: &str);

    #[wasm_bindgen(js_name = wsSendTextCmd)]
    pub fn ws_send_text_cmd(device_id: &str, line: &str);
}
