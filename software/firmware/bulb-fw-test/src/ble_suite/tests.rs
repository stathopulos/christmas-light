use super::*;
use async_trait::async_trait;
use bulb_client::{BulbDeviceInfo, BulbError, TransportKind};
use bulb_core::{decode_command, CustomPattern, VirtualBulb};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Device {
    bulb: VirtualBulb,
    borrowed: bool,
    wrong_id: bool,
    block_frame: bool,
    block_restore: bool,
    blocked: bool,
    writes: Vec<Command>,
    fail_read_after_limit: bool,
    lose_identify_ack: bool,
    fail_writes: Vec<Command>,
    ignore: Option<Command>,
    no_telemetry: bool,
    fail_verification: bool,
    small_mtu: bool,
    disconnect_error: bool,
    disconnects: usize,
    identify_at: Option<tokio::time::Instant>,
}

impl Device {
    fn verification_fails(&self) -> bool {
        self.fail_verification
            && self
                .writes
                .iter()
                .any(|c| matches!(c, Command::SetPower { .. }))
    }
}

struct Link(Arc<Mutex<Device>>);

fn failure() -> BulbError {
    BulbError::Transport("injected".into())
}

#[async_trait]
impl BulbTransport for Link {
    fn owns_ble_connection(&self) -> bool {
        !self.0.lock().unwrap().borrowed
    }

    async fn gatt_blocked(&self) -> bool {
        self.0.lock().unwrap().blocked
    }

    fn info(&self) -> BulbDeviceInfo {
        BulbDeviceInfo {
            id: if self.0.lock().unwrap().wrong_id {
                "2"
            } else {
                "1"
            }
            .into(),
            name: "test".into(),
            rssi: None,
            kind: TransportKind::Ble,
        }
    }

    async fn write_gatt_command(&self, payload: &[u8]) -> Result<(), BulbError> {
        let mut dev = self.0.lock().unwrap();
        if dev.blocked {
            return Err(failure());
        }
        let cmd = decode_command(payload)?;
        dev.writes.push(cmd);
        if let Some(start) = dev.identify_at {
            assert!(start.elapsed() >= Duration::from_millis(1680));
        }
        if (dev.small_mtu && payload.len() > 20) || dev.fail_writes.contains(&cmd) {
            return Err(failure());
        }
        if dev.ignore != Some(cmd) {
            dev.bulb.apply_command(cmd);
        }
        if dev.block_restore && matches!(cmd, Command::SetPower { .. }) {
            dev.blocked = true;
            return Err(failure());
        }
        if cmd == Command::Identify {
            dev.identify_at = Some(tokio::time::Instant::now());
            if dev.lose_identify_ack {
                return Err(failure());
            }
        }
        Ok(())
    }

    async fn read_gatt_state(&self) -> Result<Vec<u8>, BulbError> {
        let mut dev = self.0.lock().unwrap();
        if dev.blocked || dev.verification_fails() {
            return Err(failure());
        }
        if dev.fail_read_after_limit
            && matches!(dev.writes.last(), Some(Command::SetPowerLimit { .. }))
        {
            dev.fail_read_after_limit = false;
            return Err(failure());
        }
        let mut buf = [0; MAX_PACKET_LEN];
        let n = dev.bulb.read_state_gatt(&mut buf)?;
        Ok(buf[..n].to_vec())
    }

    async fn read_gatt_telemetry(&self) -> Result<Vec<u8>, BulbError> {
        let dev = self.0.lock().unwrap();
        if dev.blocked || dev.no_telemetry || dev.verification_fails() {
            return Err(failure());
        }
        let mut buf = [0; MAX_PACKET_LEN];
        let n = dev.bulb.read_telemetry_gatt(&mut buf)?;
        Ok(buf[..n].to_vec())
    }

    async fn read_gatt_frame(&self) -> Result<Vec<u8>, BulbError> {
        let mut buf = [0; MAX_PACKET_LEN];
        let mut dev = self.0.lock().unwrap();
        if dev.block_frame {
            dev.blocked = true;
            return Err(failure());
        }
        let n = dev.bulb.read_frame_gatt(&mut buf)?;
        Ok(buf[..n].to_vec())
    }

    async fn disconnect(&self) -> Result<(), BulbError> {
        let mut dev = self.0.lock().unwrap();
        dev.disconnects += 1;
        if dev.disconnect_error {
            Err(failure())
        } else {
            Ok(())
        }
    }
}

async fn run(device: Device) -> (Result<TestReport, String>, Device) {
    let shared = Arc::new(Mutex::new(device));
    let ctrl = BulbController::from_transport(Box::new(Link(shared.clone())));
    let result = run_connected(ctrl, "mock".into(), async |_| {
        panic!("unexpected reconnect")
    })
    .await;
    let device = Arc::into_inner(shared).unwrap().into_inner().unwrap();
    assert_eq!(device.disconnects, 1);
    (result, device)
}

#[tokio::test(start_paused = true)]
async fn restores_long_custom_sleeping_and_off_preset_without_raising_cap() {
    for sleeping in [true, false] {
        let mut dev = Device::default();
        dev.bulb.state.power_limit_ma = if sleeping { 120 } else { MIN_POWER_LIMIT_MA };
        dev.bulb.apply_command(Command::SetCustomPattern {
            custom: CustomPattern::default(),
        });
        if sleeping {
            dev.bulb
                .apply_command(Command::SleepNow { fade_out_secs: 0 });
        } else {
            dev.bulb.apply_command(Command::SavePreset { slot: 1 });
            dev.bulb
                .apply_command(Command::SetBrightness { brightness: 42 });
            dev.bulb.apply_command(Command::SetPower { on: false });
            dev.small_mtu = true;
        }
        let before = dev.bulb.state;
        let (report, dev) = run(dev).await;
        let report = report.unwrap();
        assert!(report.passed, "{report:?}");
        assert_eq!(dev.bulb.state, before);
        assert_eq!(dev.bulb.is_sleeping, sleeping);
        assert!(dev.writes.contains(&Command::Identify));
        assert!(dev.writes.iter().all(|c| !matches!(c, Command::SetPowerLimit { limit_ma } if *limit_ma > before.power_limit_ma)));
    }
}

#[tokio::test(start_paused = true)]
async fn turns_off_before_restoring_a_higher_limit() {
    let mut dev = Device::default();
    dev.bulb.state.power_limit_ma = MAX_POWER_LIMIT_MA;
    dev.bulb.apply_command(Command::SetPower { on: false });
    let (report, dev) = run(dev).await;
    assert!(report.unwrap().passed);
    assert!(dev.writes.ends_with(&[
        Command::SetPower { on: false },
        Command::SetPowerLimit {
            limit_ma: MAX_POWER_LIMIT_MA,
        },
    ]));
}

#[tokio::test(start_paused = true)]
async fn failed_limit_read_or_identify_still_restores_everything() {
    for lose_identify_ack in [true, false] {
        let mut dev = Device {
            lose_identify_ack,
            fail_read_after_limit: !lose_identify_ack,
            ..Device::default()
        };
        dev.bulb
            .apply_command(Command::SleepNow { fade_out_secs: 0 });
        let before = dev.bulb.state;
        let (report, dev) = run(dev).await;
        let report = report.unwrap();
        assert_eq!(report.failed_cases, 1);
        assert!(!report.cases[3].passed);
        assert!(report.cases[4].passed);
        assert_eq!(dev.bulb.state, before);
        assert!(dev.bulb.is_sleeping);
    }
}

#[tokio::test(start_paused = true)]
async fn cleanup_collects_failures_and_keeps_going() {
    let mut dev = Device {
        disconnect_error: true,
        ..Device::default()
    };
    dev.bulb
        .apply_command(Command::SleepNow { fade_out_secs: 0 });
    dev.fail_writes = vec![
        Command::SetBrightness {
            brightness: dev.bulb.state.brightness,
        },
        Command::SetPowerLimit {
            limit_ma: dev.bulb.state.power_limit_ma,
        },
        Command::SetPower { on: false },
    ];
    let (report, dev) = run(dev).await;
    let report = report.unwrap();
    assert!(!report.passed);
    let detail = &report.cases[4].detail;
    for reason in [
        "restore brightness",
        "restore power limit",
        "restore power:",
        "state mismatch",
        "disconnect failed",
    ] {
        assert!(detail.contains(reason), "{detail}");
    }
    assert!(dev.bulb.is_sleeping);
}

#[tokio::test(start_paused = true)]
async fn acknowledged_but_ignored_restores_fail_verification() {
    let mut dev = Device::default();
    let sleep = Command::SleepNow { fade_out_secs: 0 };
    dev.bulb.apply_command(sleep);
    dev.ignore = Some(sleep);
    let (report, dev) = run(dev).await;
    assert!(!dev.bulb.state.power);
    let report = report.unwrap();
    assert!(!report.passed);
    assert!(report.cases[4].detail.contains("sleep mismatch"));
}

#[tokio::test(start_paused = true)]
async fn preflight_rejects_unrestorable_snapshots_without_changing_settings() {
    let mut long = Device {
        small_mtu: true,
        ..Device::default()
    };
    long.bulb.apply_command(Command::SetCustomPattern {
        custom: CustomPattern::default(),
    });
    let mut fading = Device::default();
    fading
        .bulb
        .apply_command(Command::SleepNow { fade_out_secs: 10 });
    let mut capped = Device::default();
    capped.bulb.state.power_limit_ma = MAX_POWER_LIMIT_MA + 1;
    let missing = Device {
        no_telemetry: true,
        disconnect_error: true,
        ..Device::default()
    };
    for (dev, reason) in [
        (long, "restore write"),
        (fading, "timer or fade"),
        (capped, "power limit"),
        (missing, "disconnect failed"),
    ] {
        let before = dev.bulb.clone();
        let (result, dev) = run(dev).await;
        assert!(result.unwrap_err().contains(reason));
        assert_eq!(dev.bulb, before);
        assert!(dev.writes.iter().all(|c| *c == Command::RequestState));
    }
}

#[tokio::test(start_paused = true)]
async fn cleanup_requires_both_readbacks_even_after_failed_mode_write() {
    let mut dev = Device {
        fail_verification: true,
        ..Device::default()
    };
    dev.fail_writes.push(Command::SetSolidColor {
        color: Rgbw::WARM_WHITE,
    });
    let (report, _) = run(dev).await;
    let report = report.unwrap();
    assert!(!report.passed);
    for reason in ["restore mode", "verify state", "verify sleep"] {
        assert!(report.cases[4].detail.contains(reason));
    }
}

#[tokio::test(start_paused = true)]
async fn refuses_shared_initial_link_before_preflight() {
    let shared = Arc::new(Mutex::new(Device {
        borrowed: true,
        ..Device::default()
    }));
    let ctrl = BulbController::from_transport(Box::new(Link(shared.clone())));
    let error = run_connected(ctrl, "mock".into(), async |_| {
        panic!("unexpected reconnect")
    })
    .await
    .unwrap_err();
    assert!(error.contains("shared"));
    let dev = shared.lock().unwrap();
    assert!(dev.writes.is_empty());
    assert_eq!(dev.disconnects, 0);
}

#[tokio::test(start_paused = true)]
async fn restore_timeout_never_triggers_reconnect() {
    let (report, dev) = run(Device {
        block_restore: true,
        ..Device::default()
    })
    .await;
    assert!(dev.blocked);
    assert!(report.unwrap().cases[4].detail.contains("restore power:"));
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Recovery {
    Success,
    WrongId,
    Shared,
    Unavailable,
    ReleaseFailure,
    DisconnectFailure,
    ReadbackFailure,
}

#[tokio::test(start_paused = true)]
async fn blocked_exercise_only_restores_through_a_fresh_owned_matching_link() {
    use Recovery::*;
    for (scenario, detail, disconnects) in [
        (Success, "verified on a fresh BLE link", 2),
        (WrongId, "expected BLE ID", 2),
        (Shared, "shared connection", 1),
        (Unavailable, "unavailable", 1),
        (ReleaseFailure, "blocked session disconnect failed", 1),
        (DisconnectFailure, "disconnect failed", 2),
        (ReadbackFailure, "verify state", 2),
    ] {
        let mut dev = Device {
            block_frame: true,
            disconnect_error: scenario == ReleaseFailure,
            ..Device::default()
        };
        dev.bulb
            .apply_command(Command::SleepNow { fade_out_secs: 0 });
        let before = dev.bulb.state;
        let shared = Arc::new(Mutex::new(dev));
        let ctrl = BulbController::from_transport(Box::new(Link(shared.clone())));
        let report = run_connected(ctrl, "mock".into(), async |id| {
            assert_eq!(id, "1");
            assert_eq!(Arc::strong_count(&shared), 1, "old controller still live");
            let mut dev = shared.lock().unwrap();
            assert_eq!(dev.disconnects, 1);
            assert!(dev.blocked);
            assert_ne!(scenario, ReleaseFailure);
            if scenario == Unavailable {
                return Err("unavailable".into());
            }
            dev.blocked = false;
            dev.wrong_id = scenario == WrongId;
            dev.borrowed = scenario == Shared;
            dev.disconnect_error = scenario == DisconnectFailure;
            dev.fail_verification = scenario == ReadbackFailure;
            Ok(BulbController::from_transport(Box::new(Link(
                shared.clone(),
            ))))
        })
        .await
        .unwrap();
        assert!(!report.passed);
        assert!(!report.cases[2].passed);
        let cleanup = &report.cases[4];
        assert_eq!(cleanup.passed, scenario == Success, "{scenario:?}");
        assert!(cleanup.detail.contains(detail), "{scenario:?}: {cleanup:?}");
        let dev = shared.lock().unwrap();
        assert_eq!(dev.disconnects, disconnects);
        // SyncClock, brightness, solid and Fire precede the blocked frame read.
        if matches!(scenario, Success | DisconnectFailure | ReadbackFailure) {
            assert_eq!(dev.bulb.state, before);
            assert!(dev.bulb.is_sleeping);
            assert_eq!(dev.writes.len(), 4 + 5);
        } else {
            assert_eq!(dev.writes.len(), 4);
        }
    }
}
