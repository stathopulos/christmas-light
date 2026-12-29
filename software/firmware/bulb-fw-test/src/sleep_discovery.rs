//! Read-only standby check. A cached peripheral alone says nothing about reachability.

use std::time::Duration;

use bulb_client::{connect_ble_by_id, BulbTransport};
use bulb_core::{decode_state, decode_telemetry, TELEMETRY_LEN};
use tokio::time::{timeout_at, Instant};

pub async fn run(device: &str, seconds: u32) -> Result<String, String> {
    let device = device.trim();
    if device.is_empty() {
        return Err("provide a nonempty BLE device ID".into());
    }
    let limit = Duration::from_secs(seconds.into());
    let start = Instant::now();
    // Spend only the remaining budget on adapter startup, discovery and setup.
    let transport = connect_ble_by_id(device, limit.saturating_sub(start.elapsed()))
        .await
        .map_err(|e| {
            let elapsed = start.elapsed();
            if elapsed >= limit {
                format!("missed {limit:?} deadline connecting to {device} after {elapsed:?}: {e}")
            } else {
                format!("BLE connection to {device} failed after {elapsed:?}: {e}")
            }
        })?;
    probe(&transport, device, start, limit).await
}

async fn probe(
    transport: &dyn BulbTransport,
    device: &str,
    start: Instant,
    limit: Duration,
) -> Result<String, String> {
    let connected = start.elapsed();
    let deadline = start + limit;
    let missed = || {
        format!(
            "missed {limit:?} deadline (connect={connected:?}, elapsed={:?})",
            start.elapsed()
        )
    };
    let result = async {
        let id = transport.info().id;
        if !id.eq_ignore_ascii_case(device) {
            return Err(format!(
                "wrong BLE device: expected {device}, connected to {id}"
            ));
        }
        if connected > limit {
            return Err(missed());
        }
        let raw = timeout_at(deadline, transport.read_gatt_state())
            .await
            .map_err(|_| format!("state read: {}", missed()))?
            .map_err(|e| format!("state read failed: {e}"))?;
        let state = decode_state(&raw).map_err(|e| format!("invalid state: {e}"))?;
        if state.power {
            return Err("bulb is powered on, expected asleep or off".into());
        }
        let raw = timeout_at(deadline, transport.read_gatt_telemetry())
            .await
            .map_err(|_| format!("telemetry read: {}", missed()))?
            .map_err(|e| format!("telemetry read failed: {e}"))?;
        // The general decoder also accepts legacy packets without charging fields.
        if raw.len() < TELEMETRY_LEN {
            return Err(format!(
                "incomplete telemetry: {} of {TELEMETRY_LEN} bytes",
                raw.len()
            ));
        }
        let telemetry = decode_telemetry(&raw).map_err(|e| format!("invalid telemetry: {e}"))?;
        let total = start.elapsed();
        if total > limit {
            return Err(missed());
        }
        Ok(format!(
            "device={id} connect_ms={} total_ms={} ble_wake_s={} state={} standby_min={}",
            connected.as_millis(),
            total.as_millis(),
            state.sleep.ble_wake_interval_secs,
            if telemetry.is_sleeping {
                "asleep"
            } else {
                "off"
            },
            match (telemetry.standby_runtime, telemetry.estimated_runtime_mins) {
                (false, _) => "unknown".to_string(),
                (true, u16::MAX) => "65535+".to_string(),
                (true, minutes) => minutes.to_string(),
            }
        ))
    }
    .await;

    // Use the trait's ownership-aware disconnect, outside the measured interval.
    match (result, transport.disconnect().await) {
        (result, Ok(())) => result,
        (Ok(detail) | Err(detail), Err(e)) => Err(format!("{detail}, disconnect failed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bulb_client::{BulbDeviceInfo, BulbError, TransportKind};
    use bulb_core::{encode_state, encode_telemetry, BulbState, DeviceTelemetry, MAX_PACKET_LEN};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Board {
        state: Vec<u8>,
        telemetry: Option<Vec<u8>>,
        disconnected: AtomicBool,
    }

    impl Board {
        fn new(power: bool, is_sleeping: bool) -> Self {
            let mut state = BulbState {
                power,
                ..Default::default()
            };
            state.sleep.ble_wake_interval_secs = 12;
            let mut bytes = vec![0; MAX_PACKET_LEN];
            let n = encode_state(&state, &mut bytes).unwrap();
            bytes.truncate(n);
            let mut telemetry = vec![0; TELEMETRY_LEN];
            encode_telemetry(
                &DeviceTelemetry {
                    is_sleeping,
                    ..Default::default()
                },
                &mut telemetry,
            )
            .unwrap();
            Self {
                state: bytes,
                telemetry: Some(telemetry),
                disconnected: AtomicBool::new(false),
            }
        }

        async fn check(&self, id: &str, seconds: u64) -> Result<String, String> {
            let start = Instant::now();
            tokio::time::advance(Duration::from_secs(2)).await;
            let result = probe(self, id, start, Duration::from_secs(seconds)).await;
            assert!(self.disconnected.swap(false, Ordering::Relaxed));
            result
        }

        async fn expect_failure(&self, id: &str, seconds: u64, reason: &str) {
            let error = self.check(id, seconds).await.unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
    }

    #[async_trait::async_trait]
    impl BulbTransport for Board {
        fn info(&self) -> BulbDeviceInfo {
            BulbDeviceInfo {
                id: "ABC".into(),
                name: "cached".into(),
                rssi: None,
                kind: TransportKind::Ble,
            }
        }
        async fn write_gatt_command(&self, _: &[u8]) -> Result<(), BulbError> {
            panic!("probe must never write")
        }
        async fn read_gatt_frame(&self) -> Result<Vec<u8>, BulbError> {
            unreachable!()
        }
        async fn read_gatt_state(&self) -> Result<Vec<u8>, BulbError> {
            Ok(self.state.clone())
        }
        async fn read_gatt_telemetry(&self) -> Result<Vec<u8>, BulbError> {
            tokio::time::sleep(Duration::from_secs(2)).await;
            self.telemetry
                .clone()
                .ok_or_else(|| BulbError::Ble("lost link".into()))
        }
        async fn disconnect(&self) -> Result<(), BulbError> {
            tokio::time::sleep(Duration::from_secs(5)).await;
            self.disconnected.store(true, Ordering::Relaxed);
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn times_both_reads_but_excludes_cleanup() {
        for (sleeping, label) in [(true, "asleep"), (false, "off")] {
            let board = Board::new(false, sleeping);
            assert_eq!(
                board.check("abc", 5).await.unwrap(),
                format!("device=ABC connect_ms=2000 total_ms=4000 ble_wake_s=12 state={label} standby_min=unknown")
            );
            for limit in [1, 3] {
                board.expect_failure("ABC", limit, "deadline").await;
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reports_only_marked_standby_estimates() {
        let mut board = Board::new(false, false);
        for (marked, minutes, expected) in [
            (false, u16::MAX, "unknown"),
            (true, 0, "0"),
            (true, 23130, "23130"),
            (true, u16::MAX, "65535+"),
        ] {
            encode_telemetry(
                &DeviceTelemetry {
                    standby_runtime: marked,
                    estimated_runtime_mins: minutes,
                    ..Default::default()
                },
                board.telemetry.as_mut().unwrap(),
            )
            .unwrap();
            let result = board.check("abc", 5).await.unwrap();
            assert!(
                result.ends_with(&format!(" standby_min={expected}")),
                "{result}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn rejects_wrong_id_lit_bulb_and_incomplete_reads() {
        let mut board = Board::new(false, true);
        board.expect_failure("cached", 5, "wrong BLE device").await;
        Board::new(true, false)
            .expect_failure("ABC", 5, "powered on")
            .await;
        board.telemetry.as_mut().unwrap().truncate(23);
        board.expect_failure("ABC", 5, "incomplete telemetry").await;
        board.telemetry = None;
        board.expect_failure("ABC", 5, "lost link").await;
        board.state.pop();
        board.expect_failure("ABC", 5, "invalid state").await;
    }
}
