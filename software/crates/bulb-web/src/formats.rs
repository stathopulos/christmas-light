//! Messages from earlier hubs. See `bulb-testkit/fixtures/README.md`.

use bulb_testkit::fixtures::{values, with_new_fields, Report};
use serde_json::{json, Value};

use crate::model::*;

/// The app has its own types for hub messages, all of whose fields are optional.
#[test]
fn the_app_understands_an_earlier_hub() {
    let mut report = Report::default();
    let mut app = AppModel::new(false);
    let mut check = |app: &AppModel, name: &str, id: &Value, old: &Value| {
        let key = format!("ws:{}", id.as_str().unwrap());
        match app.devices.iter().find(|d| d.id == key) {
            Some(bulb) => {
                report.compare(name, &old["state"], &json!(bulb.state()));
                report.compare(name, &old["telemetry"], &json!(bulb.telemetry()));
            }
            None => report.fail(name, format!("{key} isn't listed")),
        }
    };
    for (name, message) in values("hub.json", "from_hub") {
        for text in [message.to_string(), with_new_fields(&message)] {
            match message["type"].as_str() {
                Some("devices") => {
                    app.on_ws_devices_json(&text, 0.0).unwrap();
                    for bulb in message["devices"].as_array().unwrap() {
                        check(&app, &name, &bulb["id"], bulb);
                    }
                }
                Some("text_result") => {
                    let key = format!("ws:{}", message["device_id"].as_str().unwrap());
                    assert!(app.select_device(&key), "{name}: {key} isn't listed");
                    app.console_lines.clear();
                    app.on_ws_text_result_json(&text, 0.0);
                    assert_eq!(
                        app.console_lines.join("\n"),
                        message["result"]["message"].as_str().unwrap(),
                        "{name}"
                    );
                    check(&app, &name, &message["device_id"], &message["result"]);
                }
                Some("error") => {
                    app.on_ws_text_result_json(&text, 0.0);
                    let shown = app.console_lines.last().unwrap();
                    assert_eq!(*shown, message["message"].as_str().unwrap(), "{name}");
                }
                // `ble_bridge.js` reads the rest.
                _ => {}
            }
        }
    }
    report.finish();
}
