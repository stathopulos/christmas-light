//! Live BLE GATT (or WebSocket dry-run) protocol test suite using `bulb-client`.

use std::time::{Duration, Instant};

use bulb_client::{connect_ble, BulbController, BulbTransport, WsSimTransport};
use bulb_core::{BuiltinPattern, Command, LightMode, Rgbw};
use serde_json::json;

use crate::report::{TestCaseResult, TestReport};

/// Run automated GATT protocol checks over real BLE (`btleplug`) or a WS firmware bridge.
pub async fn run_ble_tests(
    device: Option<&str>,
    ws_url: Option<&str>,
    timeout_secs: u64,
) -> Result<TestReport, String> {
    let (transport, target_label): (Box<dyn BulbTransport>, String) = if let Some(url) = ws_url {
        let t = WsSimTransport::connect(url, device)
            .await
            .map_err(|e| format!("WS connect failed: {e}"))?;
        let label = format!("ws:{url} ({})", t.info().name);
        (Box::new(t), label)
    } else {
        let t = connect_ble(device, Duration::from_secs(timeout_secs))
            .await
            .map_err(|e| format!("BLE connect failed: {e}"))?;
        let label = format!("ble:{} ({})", t.info().name, t.info().id);
        (Box::new(t), label)
    };

    let ctrl = BulbController::connect(transport)
        .await
        .map_err(|e| format!("initial SyncClock failed: {e}"))?;

    // Save initial state so the bulb is restored cleanly after test finishes
    let orig_state = ctrl
        .read_state()
        .await
        .map_err(|e| format!("initial state read failed: {e}"))?;
    if orig_state.mode == LightMode::Unknown {
        return Err("this tool can't restore the bulb's newer pattern, so pick another one".into());
    }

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
        ctrl.set_brightness(215).await?;
        ctrl.set_solid_color(test_color).await?;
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
        ctrl.set_builtin_pattern(BuiltinPattern::Fire, BuiltinPattern::Fire.default_params())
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
    let res = async {
        ctrl.send_command(&Command::SetPowerLimit { limit_ma: 300 })
            .await?;
        let st = ctrl.read_state().await?;
        ctrl.identify().await?;
        ctrl.send_command(&Command::SetPowerLimit {
            limit_ma: orig_state.power_limit_ma,
        })
        .await?;
        Ok::<_, bulb_client::BulbError>(st)
    }
    .await;
    match res {
        Ok(st) if st.power_limit_ma == 300 => cases.push(TestCaseResult {
            id: "GATT-04".into(),
            name: "SetPowerLimit & Identify".into(),
            passed: true,
            duration_ms: t0.elapsed().as_millis() as u64,
            detail: "power_limit_ma=300 applied, identify sent, original limit restored".into(),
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

    // Restore original brightness & mode cleanly
    let _ = ctrl.set_brightness(orig_state.brightness).await;
    match orig_state.mode {
        LightMode::Solid { color } => {
            let _ = ctrl.set_solid_color(color).await;
        }
        LightMode::Builtin { pattern, params } => {
            let _ = ctrl.set_builtin_pattern(pattern, params).await;
        }
        LightMode::Custom { custom } => {
            let _ = ctrl
                .send_command(&Command::SetCustomPattern { custom })
                .await;
        }
        LightMode::Unknown => {}
    }
    let _ = ctrl.set_power(orig_state.power).await;

    Ok(TestReport::from_cases(
        "BLE GATT Tests",
        target_label,
        cases,
    ))
}
