//! Rust-WASM Web BLE + Virtual Bulb web application entry point.

#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

mod bridge;
mod canvas;
#[cfg(test)]
mod formats;
mod icons;
mod model;
#[cfg(test)]
mod properties;
mod ui;
mod view;

#[cfg(target_arch = "wasm32")]
fn main() {
    use wasm_bindgen::JsValue;

    std::panic::set_hook(Box::new(|info| {
        web_sys::console::error_1(&JsValue::from_str(&format!("bulb-web panic: {info}")));
    }));

    let Some(window) = web_sys::window() else {
        return;
    };
    let Some(document) = window.document() else {
        return;
    };

    if let Err(err) = ui::AppController::mount(window, document) {
        web_sys::console::error_1(&err);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    println!(
        "bulb-web is a WebAssembly app. Build with: (cd crates/bulb-web && trunk build --release)"
    );
}
