//! JSON from earlier versions. See `bulb-testkit/fixtures/README.md`.

use bulb_client::sim::SimStoreFile;
use bulb_client::{WsClientMessage, WsServerMessage};
use bulb_testkit::fixtures::{files, values, with_new_fields, Report};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

/// Read `old`, and write it back for a program that is still on the earlier version.
fn check<T: Serialize>(
    report: &mut Report,
    name: &str,
    old: &Value,
    read: impl Fn(&str) -> Result<T, String>,
) {
    let read = |text: &str| read(text).map(|message| json!(message));
    match read(&old.to_string()) {
        Err(e) => report.fail(name, format!("is refused: {e}")),
        Ok(now) => {
            report.compare(name, old, &now);
            // This version has to read later messages when it is the earlier one.
            if read(&with_new_fields(old)) != Ok(now) {
                report.fail(name, "is misread when a later version adds to it");
            }
        }
    }
}

fn check_messages<T: Serialize + DeserializeOwned>(senders: &[&str]) {
    let mut report = Report::default();
    for sender in senders {
        for (name, old) in values("hub.json", sender) {
            check(&mut report, &name, &old, |text| {
                serde_json::from_str::<T>(text).map_err(|e| e.to_string())
            });
        }
    }
    report.finish();
}

#[test]
fn the_hub_understands_earlier_apps() {
    check_messages::<WsClientMessage>(&["from_cli", "from_web", "from_iphone"]);
}

#[test]
fn the_cli_understands_an_earlier_hub() {
    check_messages::<WsServerMessage>(&["from_hub"]);
}

#[test]
fn saved_simulators_survive_an_update() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bulbs.json");
    let mut report = Report::default();
    for (name, old) in files("state-file.json") {
        check(&mut report, &name, &old, |text| {
            std::fs::write(&path, text).unwrap();
            SimStoreFile::load_or_default(&path).map_err(|e| e.to_string())
        });
    }
    report.finish();
}

#[tokio::test]
async fn a_running_simulator_refuses_to_replace_an_unreadable_store() {
    use bulb_client::{BulbTransport, SimTransport};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bulbs.json");
    let running = SimTransport::open(Some(path.clone()), None).unwrap();
    let mut newer = json!(SimStoreFile::default_bulbs());
    newer["version"] = json!(2);
    let mut duplicate = json!(SimStoreFile::default_bulbs());
    duplicate["bulbs"][1]["id"] = json!("SIM-1");
    let bad_sequence = |len: u8, preset: bool| {
        let mut store = json!(SimStoreFile::default_bulbs());
        let bulb = &mut store["bulbs"][1]["bulb"];
        let mode = if preset {
            &mut bulb["presets"][7]["mode"]
        } else {
            &mut bulb["state"]["mode"]
        };
        *mode = json!(bulb_core::LightMode::Custom {
            custom: bulb_core::CustomPattern::default(),
        });
        mode["custom"]["len"] = json!(len);
        store.to_string()
    };
    for raw in [
        String::new(),
        json!({"version":1,"bulbs":[]}).to_string(),
        newer.to_string(),
        duplicate.to_string(),
        bad_sequence(0, false),
        bad_sequence(9, true),
    ] {
        std::fs::write(&path, &raw).unwrap();
        assert!(SimTransport::open(Some(path.clone()), None).is_err());
        assert!(running.exec_sim_text("off").await.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
    }
}
