//! Live BLE GATT (or WebSocket dry-run) protocol test suite using `bulb-client`.

use std::ops::AsyncFnOnce;
use std::time::{Duration, Instant};

use bulb_client::{
    connect_ble, connect_ble_by_id, BtleplugTransport, BulbController, BulbTransport,
    TransportKind, WsSimTransport,
};
use bulb_core::hardware::{MAX_POWER_LIMIT_MA, MIN_POWER_LIMIT_MA};
use bulb_core::{
    encode_command, BuiltinPattern, BulbState, Command, LightMode, Rgbw, MAX_PACKET_LEN,
};
use serde_json::json;

use crate::report::{TestCaseResult, TestReport};

/// Run automated GATT protocol checks over real BLE (`btleplug`) or a WS firmware bridge.
pub async fn run_ble_tests(
    device: Option<&str>,
    ws_url: Option<&str>,
    timeout_secs: u64,
) -> Result<TestReport, String> {
    if let Some(url) = ws_url {
        let t = WsSimTransport::connect(url, device)
            .await
            .map_err(|e| format!("WS connect failed: {e}"))?;
        let label = format!("ws:{url} ({})", t.info().name);
        return run_connected(
            BulbController::from_transport(Box::new(t)),
            label,
            async |_| Err("cannot reconnect a WebSocket test over Bluetooth".into()),
        )
        .await;
    }
    let timeout = Duration::from_secs(timeout_secs);
    run_live(connect_ble(device, timeout).await, timeout).await
}

pub async fn run_ble_tests_by_id(id: &str, timeout_secs: u64) -> Result<TestReport, String> {
    let timeout = Duration::from_secs(timeout_secs);
    run_live(connect_ble_by_id(id, timeout).await, timeout).await
}

async fn run_live(
    connection: Result<BtleplugTransport, bulb_client::BulbError>,
    timeout: Duration,
) -> Result<TestReport, String> {
    let t = connection.map_err(|e| format!("BLE connect failed: {e}"))?;
    let label = format!("ble:{} ({})", t.info().name, t.info().id);
    run_connected(
        BulbController::from_transport(Box::new(t)),
        label,
        async |id| reconnect(id, timeout).await,
    )
    .await
}

struct Snapshot {
    state: BulbState,
    sleeping: bool,
    mode_command: Command,
}

async fn preflight(ctrl: &BulbController) -> Result<Snapshot, String> {
    let state = ctrl
        .read_state()
        .await
        .map_err(|e| format!("initial state read failed: {e}"))?;
    let telemetry = ctrl
        .read_telemetry()
        .await
        .map_err(|e| format!("initial telemetry read failed: {e}"))?;
    if telemetry.sleep_remaining_secs != 0 || (state.power && state.sleep.timer_mins != 0) {
        return Err("cannot restore a sleep timer or fade on an active bulb".into());
    }
    if telemetry.is_sleeping && state.power {
        return Err("inconsistent power and sleep readings, retry when stable".into());
    }
    if !(MIN_POWER_LIMIT_MA..=MAX_POWER_LIMIT_MA).contains(&state.power_limit_ma) {
        return Err(format!(
            "cannot restore power limit {} mA",
            state.power_limit_ma
        ));
    }
    let mode_command = match (state.mode, state.active_preset) {
        (LightMode::Unknown, _) => return Err("cannot restore an unknown pattern".into()),
        (_, Some(slot)) => Command::RecallPreset { slot },
        (LightMode::Solid { color }, _) => Command::SetSolidColor { color },
        (LightMode::Builtin { pattern, params }, _) => {
            Command::SetBuiltinPattern { pattern, params }
        }
        (LightMode::Custom { custom }, _) => Command::SetCustomPattern { custom },
    };

    // The backend may report the default MTU even on a larger link. Probe with
    // RequestState (the decoder ignores trailing bytes), never replay a mode
    // here: even setting the same mode wakes the bulb and resets its timer.
    let mut packet = [0; MAX_PACKET_LEN];
    let len = encode_command(&mode_command, &mut packet)
        .map_err(|e| format!("cannot encode original mode: {e:?}"))?;
    if len > 20 {
        packet.fill(0);
        encode_command(&Command::RequestState, &mut packet)
            .map_err(|e| format!("cannot encode probe: {e:?}"))?;
        ctrl.transport()
            .write_gatt_command(&packet[..len])
            .await
            .map_err(|e| format!("cannot verify {len}-byte restore write: {e}"))?;
    }
    ctrl.sync_clock_now()
        .await
        .map_err(|e| format!("initial SyncClock failed: {e}"))?;
    Ok(Snapshot {
        state,
        sleeping: telemetry.is_sleeping,
        mode_command,
    })
}

async fn reconnect(id: &str, timeout: Duration) -> Result<BulbController, String> {
    // Allow at least a full default advertising cycle. A longer --timeout may
    // be needed to reach the same bulb after it returns to sleep.
    let link = connect_ble_by_id(id, timeout.max(Duration::from_secs(40)))
        .await
        .map_err(|e| e.to_string())?;
    Ok(BulbController::from_transport(Box::new(link)))
}

async fn replace_blocked(
    ctrl: BulbController,
    id: &str,
    connect: impl AsyncFnOnce(&str) -> Result<BulbController, String>,
) -> Result<BulbController, String> {
    let released = ctrl.disconnect().await;
    drop(ctrl);
    released.map_err(|e| format!("blocked session disconnect failed: {e}"))?;

    let fresh = connect(id)
        .await
        .map_err(|e| format!("cleanup reconnect to {id} failed: {e}"))?;
    if !fresh.transport().owns_ble_connection() {
        return Err(format!(
            "cleanup reconnect to {id} returned a shared connection"
        ));
    }
    let actual = fresh.info();
    if actual.kind != TransportKind::Ble || actual.id != id {
        let mut error = format!(
            "cleanup reconnect expected BLE ID {id}, got {} {}",
            actual.kind, actual.id
        );
        if let Err(e) = fresh.disconnect().await {
            error.push_str(&format!("; disconnect failed: {e}"));
        }
        return Err(error);
    }
    Ok(fresh)
}

async fn cleanup(ctrl: BulbController, original: Snapshot) -> Vec<String> {
    let mut errors = restore(&ctrl, original).await;
    if let Err(e) = ctrl.disconnect().await {
        errors.push(format!("disconnect failed: {e}"));
    }
    errors
}

async fn run_connected(
    ctrl: BulbController,
    target_label: String,
    connect: impl AsyncFnOnce(&str) -> Result<BulbController, String>,
) -> Result<TestReport, String> {
    let info = ctrl.info();
    let live = info.kind == TransportKind::Ble;
    if live && !ctrl.transport().owns_ble_connection() {
        return Err("BLE test requires a fresh connection; refusing shared connection".into());
    }
    let original = match preflight(&ctrl).await {
        Ok(snapshot) => snapshot,
        Err(mut error) => {
            if let Err(e) = ctrl.disconnect().await {
                error.push_str(&format!("; disconnect failed: {e}"));
            }
            return Err(error);
        }
    };

    let mut cases = exercise(&ctrl, original.state.power_limit_ma).await;
    let start = Instant::now();
    // Decide once, before any restore writes. A timed-out write may have applied.
    let blocked = live && ctrl.transport().gatt_blocked().await;
    let session = if blocked {
        replace_blocked(ctrl, &info.id, connect).await
    } else {
        Ok(ctrl)
    };
    let errors = match session {
        Ok(ctrl) => cleanup(ctrl, original).await,
        Err(e) => vec![format!("{e}; restoration skipped")],
    };
    cases.push(TestCaseResult {
        id: "GATT-05".into(),
        name: "Restore, verify and disconnect".into(),
        passed: errors.is_empty(),
        duration_ms: start.elapsed().as_millis() as u64,
        detail: if errors.is_empty() && blocked {
            "original settings and sleep state verified on a fresh BLE link".into()
        } else if errors.is_empty() {
            "original settings and sleep state verified".into()
        } else {
            errors.join("; ")
        },
        metrics: None,
    });
    Ok(TestReport::from_cases(
        "BLE GATT Tests",
        target_label,
        cases,
    ))
}

async fn exercise(ctrl: &BulbController, original_limit: u16) -> Vec<TestCaseResult> {
    let mut cases = Vec::new();

    // 1. Telemetry & clock sync
    let t0 = Instant::now();
    match ctrl.read_telemetry().await {
        Ok(telem) if telem.hw_rev == 1 && telem.clock_synced && telem.battery_mv >= 2400 => {
            cases.push(TestCaseResult {
                id: "GATT-01".into(),
                name: "Telemetry read & SyncClock verification".into(),
                passed: true,
                duration_ms: t0.elapsed().as_millis() as u64,
                detail: format!(
                    "fw={}.{}.{} hw_rev={} batt={}mV ({}%) clock_synced=true",
                    telem.fw_major,
                    telem.fw_minor,
                    telem.fw_patch,
                    telem.hw_rev,
                    telem.battery_mv,
                    telem.battery_pct
                ),
                metrics: Some(json!({
                    "battery_mv": telem.battery_mv,
                    "battery_pct": telem.battery_pct,
                    "hw_rev": telem.hw_rev
                })),
            });
        }
        other => cases.push(TestCaseResult {
            id: "GATT-01".into(),
            name: "Telemetry read & SyncClock verification".into(),
            passed: false,
            duration_ms: t0.elapsed().as_millis() as u64,
            detail: format!("unexpected telemetry: {other:?}"),
            metrics: None,
        }),
    }

    // 2. Solid color & brightness roundtrip
    let t0 = Instant::now();
    let test_color = Rgbw::new(180, 40, 20, 60);
    let res = async {
        ctrl.send_command(&Command::SetBrightness { brightness: 215 })
            .await?;
        ctrl.send_command(&Command::SetSolidColor { color: test_color })
            .await?;
        ctrl.read_state().await
    }
    .await;
    match res {
        Ok(st)
            if st.power
                && st.brightness == 215
                && st.mode == LightMode::Solid { color: test_color } =>
        {
            cases.push(TestCaseResult {
                id: "GATT-02".into(),
                name: "SetBrightness & SetSolidColor roundtrip".into(),
                passed: true,
                duration_ms: t0.elapsed().as_millis() as u64,
                detail: "bri=215 rgbw=(180,40,20,60) verified".into(),
                metrics: None,
            });
        }
        other => cases.push(TestCaseResult {
            id: "GATT-02".into(),
            name: "SetBrightness & SetSolidColor roundtrip".into(),
            passed: false,
            duration_ms: t0.elapsed().as_millis() as u64,
            detail: format!("mismatch: {other:?}"),
            metrics: None,
        }),
    }

    // 3. Builtin pattern roundtrip + Frame readback
    let t0 = Instant::now();
    let res = async {
        ctrl.send_command(&Command::SetBuiltinPattern {
            pattern: BuiltinPattern::Fire,
            params: BuiltinPattern::Fire.default_params(),
        })
        .await?;
        let st = ctrl.read_state().await?;
        let frame = ctrl.read_frame().await?;
        Ok::<_, bulb_client::BulbError>((st, frame))
    }
    .await;
    match res {
        Ok((st, frame))
            if matches!(
                st.mode,
                LightMode::Builtin {
                    pattern: BuiltinPattern::Fire,
                    ..
                }
            ) && frame.iter().any(|c| c.r > 0 || c.w > 0) =>
        {
            cases.push(TestCaseResult {
                id: "GATT-03".into(),
                name: "SetBuiltinPattern & 36B Frame characteristic".into(),
                passed: true,
                duration_ms: t0.elapsed().as_millis() as u64,
                detail: "pattern=fire active & live 9-LED frame decoded".into(),
                metrics: None,
            });
        }
        other => cases.push(TestCaseResult {
            id: "GATT-03".into(),
            name: "SetBuiltinPattern & 36B Frame characteristic".into(),
            passed: false,
            duration_ms: t0.elapsed().as_millis() as u64,
            detail: format!("pattern/frame error: {other:?}"),
            metrics: None,
        }),
    }

    // 4. Power limit & Identify command
    let t0 = Instant::now();
    // Exercise a different limit where possible without raising the user's cap.
    let limit_ma = (original_limit - 1).clamp(MIN_POWER_LIMIT_MA, 300);
    let res = async {
        ctrl.send_command(&Command::SetPowerLimit { limit_ma })
            .await?;
        let st = ctrl.read_state().await?;
        if st.power_limit_ma == limit_ma {
            let identify = ctrl.send_command(&Command::Identify).await;
            // The six pulses take 1.68 s. Even a lost acknowledgement can
            // mean they started. Keep the test limit until they finish.
            tokio::time::sleep(Duration::from_secs(2)).await;
            identify?;
        }
        Ok::<_, bulb_client::BulbError>(st)
    }
    .await;
    match res {
        Ok(st) if st.power_limit_ma == limit_ma => cases.push(TestCaseResult {
            id: "GATT-04".into(),
            name: "SetPowerLimit & Identify".into(),
            passed: true,
            duration_ms: t0.elapsed().as_millis() as u64,
            detail: format!("power_limit_ma={limit_ma} applied, identify sent"),
            metrics: None,
        }),
        other => cases.push(TestCaseResult {
            id: "GATT-04".into(),
            name: "SetPowerLimit & Identify".into(),
            passed: false,
            duration_ms: t0.elapsed().as_millis() as u64,
            detail: format!("failed: {other:?}"),
            metrics: None,
        }),
    }

    cases
}

async fn restore(ctrl: &BulbController, original: Snapshot) -> Vec<String> {
    let state = original.state;
    let mut errors = Vec::new();
    // Recall can change brightness. All mode writes can wake the bulb.
    for (field, command) in [
        ("mode", original.mode_command),
        (
            "brightness",
            Command::SetBrightness {
                brightness: state.brightness,
            },
        ),
        // Turn a dark bulb back off before lifting the temporary Identify limit.
        ("power", Command::SetPower { on: state.power }),
        (
            "power limit",
            Command::SetPowerLimit {
                limit_ma: state.power_limit_ma,
            },
        ),
    ] {
        if let Err(e) = ctrl.send_command(&command).await {
            errors.push(format!("restore {field}: {e}"));
        }
    }
    if original.sleeping {
        if let Err(e) = ctrl
            .send_command(&Command::SleepNow { fade_out_secs: 0 })
            .await
        {
            errors.push(format!("restore sleep: {e}"));
        }
    }
    match ctrl.read_state().await {
        Ok(actual) if actual != state => errors.push(format!(
            "state mismatch: expected {state:?}, got {actual:?}"
        )),
        Err(e) => errors.push(format!("verify state: {e}")),
        _ => {}
    }
    match ctrl.read_telemetry().await {
        Ok(actual) if actual.is_sleeping != original.sleeping => errors.push(format!(
            "sleep mismatch: expected {}, got {}",
            original.sleeping, actual.is_sleeping
        )),
        Ok(actual) if actual.sleep_remaining_secs != 0 => errors.push(format!(
            "unexpected sleep countdown: {} s",
            actual.sleep_remaining_secs
        )),
        Err(e) => errors.push(format!("verify sleep: {e}")),
        _ => {}
    }
    errors
}

#[cfg(test)]
mod tests;
