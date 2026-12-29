//! Real BLE GATT transport using `btleplug` (CoreBluetooth on macOS, BlueZ on Linux, WinRT on Windows).

use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use btleplug::api::{
    Central, CharPropFlags, Characteristic, Manager as _, Peripheral as _, ScanFilter, WriteType,
};
use btleplug::platform::{Adapter, Manager, Peripheral};
use bulb_core::update::CHAR_UPDATE_UUID;
use bulb_core::{
    decode_state, CHAR_COMMAND_UUID, CHAR_FRAME_UUID, CHAR_STATE_UUID, CHAR_TELEMETRY_UUID,
    SERVICE_UUID,
};
use tokio::time::Instant;
use uuid::Uuid;

use crate::error::BulbError;
use crate::transport::{BulbDeviceInfo, BulbTransport, TransportKind};
use crate::update::UpdateTransport;

const BLE_POLL_INTERVAL: Duration = Duration::from_millis(120);
const BLE_SETTLE_WINDOW: Duration = Duration::from_millis(400);
/// Per-operation budget after connection setup.
const BLE_REPLY_TIMEOUT: Duration = Duration::from_secs(30);

type BleRank = (bool, u8, i16);
type RankedBleCandidate = (Peripheral, BulbDeviceInfo, BleRank);

fn parse_uuid(raw: &str) -> Result<Uuid, BulbError> {
    Uuid::parse_str(raw).map_err(|e| BulbError::Ble(format!("invalid UUID '{raw}': {e}")))
}

async fn default_adapter() -> Result<Adapter, BulbError> {
    let manager = Manager::new()
        .await
        .map_err(|e| BulbError::Ble(format!("failed to initialize BLE manager: {e}")))?;
    let adapters = manager
        .adapters()
        .await
        .map_err(|e| BulbError::Ble(format!("failed to enumerate BLE adapters: {e}")))?;
    adapters
        .into_iter()
        .next()
        .ok_or_else(|| BulbError::Ble("no Bluetooth adapter found".into()))
}

/// Scan for nearby Rechargeable RGB Christmas Bulbs advertising `bulb_core::SERVICE_UUID`.
pub async fn scan_ble(timeout: Duration) -> Result<Vec<BulbDeviceInfo>, BulbError> {
    let service_uuid = parse_uuid(SERVICE_UUID)?;
    // The advertised scan time is listening time. Bound the backend calls
    // independently, even for an immediate snapshot (--timeout 0).
    let adapter = start_discovery(service_uuid, deadline_after(BLE_REPLY_TIMEOUT)?).await?;
    let end = match deadline_after(timeout) {
        Ok(end) => end,
        Err(err) => {
            let _ = stop_discovery(&adapter).await;
            return Err(err);
        }
    };
    tokio::time::sleep_until(end).await;
    stop_discovery(&adapter).await?;
    tokio::time::timeout(
        BLE_REPLY_TIMEOUT,
        discovered_devices(&adapter, service_uuid),
    )
    .await
    .map_err(|_| BulbError::Ble("timed out listing BLE peripherals".into()))?
}

async fn start_discovery(service_uuid: Uuid, deadline: Instant) -> Result<Adapter, BulbError> {
    let adapter = before_deadline(
        deadline,
        || BulbError::Ble("BLE adapter initialization timed out".into()),
        default_adapter(),
    )
    .await?;
    let scan = before_deadline(
        deadline,
        || BulbError::Ble("BLE scan start timed out".into()),
        async {
            adapter
                .start_scan(ScanFilter {
                    services: vec![service_uuid],
                })
                .await
                .map_err(|e| BulbError::Ble(format!("failed to start BLE scan: {e}")))
        },
    )
    .await;
    if let Err(error) = scan {
        if Instant::now() >= deadline {
            let _ = stop_discovery(&adapter).await;
        }
        return Err(error);
    }
    Ok(adapter)
}

async fn stop_discovery(adapter: &Adapter) -> Result<(), BulbError> {
    tokio::time::timeout(Duration::from_secs(2), adapter.stop_scan())
        .await
        .map_err(|_| BulbError::Ble("stopping BLE scan timed out".into()))?
        .map_err(|e| BulbError::Ble(format!("failed to stop BLE scan: {e}")))
}

async fn discovered_devices(
    adapter: &Adapter,
    service_uuid: Uuid,
) -> Result<Vec<BulbDeviceInfo>, BulbError> {
    let peripherals = adapter
        .peripherals()
        .await
        .map_err(|e| BulbError::Ble(format!("failed to read discovered peripherals: {e}")))?;

    let mut found = Vec::new();
    for p in peripherals {
        let Ok(Some(props)) = p.properties().await else {
            continue;
        };
        if !props.services.contains(&service_uuid) {
            continue;
        }
        let id = p.id().to_string();
        let name = props
            .local_name
            .unwrap_or_else(|| format!("Christmas Bulb ({})", &id[..id.len().min(8)]));
        found.push(BulbDeviceInfo {
            id,
            name,
            rssi: props.rssi,
            kind: TransportKind::Ble,
        });
    }

    // Sort strongest signal first.
    found.sort_by_key(|b| std::cmp::Reverse(b.rssi));
    Ok(found)
}

#[derive(Clone, Copy)]
enum Selector<'a> {
    Strongest,
    IdOrName(&'a str),
    ExactId(&'a str),
}

/// Rank a discovered BLE peripheral against a normalized user selector.
///
/// Higher tuples win:
/// 1. `has_service`: advertising `SERVICE_UUID` always beats unverified cached peripherals
/// 2. `match_rank`: `3` exact ID > `2` exact name > `1` substring name (service-verified only) > `0` unselected
/// 3. `rssi`: strongest signal
fn rank_ble_candidate(
    selector: Selector<'_>,
    id: &str,
    local_name: Option<&str>,
    has_service: bool,
    rssi: Option<i16>,
) -> Option<BleRank> {
    let rssi_key = rssi.unwrap_or(i16::MIN);
    match selector {
        Selector::Strongest => has_service.then_some((true, 0, rssi_key)),
        Selector::ExactId(sel) => {
            id.eq_ignore_ascii_case(sel)
                .then_some((has_service, 3, rssi_key))
        }
        Selector::IdOrName(sel) => {
            if id.eq_ignore_ascii_case(sel) {
                Some((has_service, 3, rssi_key))
            } else if (sel.len() == 36 && Uuid::try_parse(sel).is_ok())
                || (sel.len() == 17
                    && sel.contains(':')
                    && sel.parse::<btleplug::api::BDAddr>().is_ok())
            {
                // A full ID copied from discovery must never match a different
                // bulb's name while the selected device is still asleep.
                None
            } else if local_name.is_some_and(|n| n.eq_ignore_ascii_case(sel)) {
                Some((has_service, 2, rssi_key))
            } else if has_service
                && local_name
                    .is_some_and(|n| n.to_ascii_lowercase().contains(&sel.to_ascii_lowercase()))
            {
                Some((true, 1, rssi_key))
            } else {
                None
            }
        }
    }
}

async fn find_best_ble_candidate(
    adapter: &Adapter,
    service_uuid: Uuid,
    selector: Selector<'_>,
) -> Result<Option<RankedBleCandidate>, BulbError> {
    let peripherals = adapter
        .peripherals()
        .await
        .map_err(|e| BulbError::Ble(format!("failed to list BLE peripherals: {e}")))?;

    let mut best: Option<RankedBleCandidate> = None;
    for p in peripherals {
        let Ok(Some(props)) = p.properties().await else {
            continue;
        };
        let has_service = props.services.contains(&service_uuid);
        let id = p.id().to_string();
        let Some(rank) = rank_ble_candidate(
            selector,
            &id,
            props.local_name.as_deref(),
            has_service,
            props.rssi,
        ) else {
            continue;
        };

        if best.as_ref().is_none_or(|(_, _, cur)| rank > *cur) {
            let name = props
                .local_name
                .unwrap_or_else(|| format!("Christmas Bulb ({})", &id[..id.len().min(8)]));
            best = Some((
                p,
                BulbDeviceInfo {
                    id,
                    name,
                    rssi: props.rssi,
                    kind: TransportKind::Ble,
                },
                rank,
            ));
        }
    }
    Ok(best)
}

/// Connect to a physical Christmas Bulb over BLE GATT and discover its characteristics.
/// The scan (including adapter startup) and connection setup each have their
/// own `timeout` budget. Full UUIDs and colon-separated addresses only match
/// IDs. Omit the selector to choose by signal strength. Blank selectors fail.
pub async fn connect_ble(
    id_or_name: Option<&str>,
    timeout: Duration,
) -> Result<BtleplugTransport, BulbError> {
    let selector = match id_or_name.map(str::trim) {
        None => Selector::Strongest,
        Some("") => {
            return Err(BulbError::DeviceNotFound(
                "empty BLE device selector".into(),
            ))
        }
        Some(value) => Selector::IdOrName(value),
    };
    connect_selected(selector, timeout).await
}

/// Open a fresh connection to an exact peripheral ID, ignoring ASCII case and
/// surrounding whitespace. Adapter setup, scanning and GATT setup share one
/// deadline. Cleanup can take longer. Never borrow another application's link.
pub async fn connect_ble_by_id(
    id: &str,
    timeout: Duration,
) -> Result<BtleplugTransport, BulbError> {
    let id = id.trim();
    if id.is_empty() {
        return Err(BulbError::DeviceNotFound("empty BLE device ID".into()));
    }
    connect_selected(Selector::ExactId(id), timeout).await
}

fn deadline_after(timeout: Duration) -> Result<Instant, BulbError> {
    Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| BulbError::Ble("BLE timeout is too large".into()))
}

async fn before_deadline<T>(
    deadline: Instant,
    expired: impl FnOnce() -> BulbError,
    work: impl std::future::Future<Output = Result<T, BulbError>>,
) -> Result<T, BulbError> {
    // timeout_at can poll a ready future once even after its deadline.
    if Instant::now() >= deadline {
        return Err(expired());
    }
    tokio::time::timeout_at(deadline, work)
        .await
        .map_err(|_| expired())?
}

async fn connection_setup<T>(
    deadline: Instant,
    work: impl std::future::Future<Output = Result<T, BulbError>>,
) -> Result<T, BulbError> {
    before_deadline(deadline, || BulbError::BleSetupTimeout, work).await
}

fn open_new_link(connected: bool, strict_deadline: Option<Instant>) -> Result<bool, BulbError> {
    if let Some(end) = strict_deadline {
        if connected {
            return Err(BulbError::Ble(
                "device already connected. Close other Bluetooth apps and retry".into(),
            ));
        }
        if Instant::now() >= end {
            return Err(BulbError::BleSetupTimeout);
        }
    }
    Ok(!connected)
}

async fn connect_selected(
    selector: Selector<'_>,
    timeout: Duration,
) -> Result<BtleplugTransport, BulbError> {
    let service_uuid = parse_uuid(SERVICE_UUID)?;
    let cmd_uuid = parse_uuid(CHAR_COMMAND_UUID)?;
    let state_uuid = parse_uuid(CHAR_STATE_UUID)?;
    let telemetry_uuid = parse_uuid(CHAR_TELEMETRY_UUID)?;
    let frame_uuid = parse_uuid(CHAR_FRAME_UUID)?;
    let update_uuid = parse_uuid(CHAR_UPDATE_UUID)?;

    let mut deadline = deadline_after(timeout)?;
    let strict_deadline = matches!(selector, Selector::ExactId(_)).then_some(deadline);
    let adapter = start_discovery(service_uuid, deadline).await?;

    let scan_res: Result<Option<RankedBleCandidate>, BulbError> = async {
        let mut best: Option<RankedBleCandidate> = None;

        while let Ok(found) = tokio::time::timeout_at(
            deadline,
            find_best_ble_candidate(&adapter, service_uuid, selector),
        )
        .await
        {
            if let Some(found) = found? {
                let rank = found.2;
                if best.as_ref().is_none_or(|(_, _, cur)| rank >= *cur) {
                    best = Some(found);
                }
                // Cached entries without the service must not shorten the scan for a sleeping bulb.
                if rank.0 {
                    if rank.1 >= 2 {
                        break;
                    }
                    deadline = deadline.min(Instant::now() + BLE_SETTLE_WINDOW);
                }
            }

            let now = Instant::now();
            if now >= deadline {
                break;
            }
            tokio::time::sleep_until(deadline.min(now + BLE_POLL_INTERVAL)).await;
        }
        Ok(best)
    }
    .await;

    let stopped = stop_discovery(&adapter).await;
    let best = scan_res?;
    stopped?;

    let (peripheral, info, _) = best.ok_or_else(|| {
        BulbError::DeviceNotFound(match selector {
            Selector::Strongest => "no Christmas Bulb advertising SERVICE_UUID found".into(),
            Selector::IdOrName(s) => format!("BLE bulb matching '{s}'"),
            Selector::ExactId(id) => format!("BLE bulb with device ID '{id}'"),
        })
    })?;

    // BlueZ can report connections opened by another application.
    let mut owns_connection = false;
    let setup_deadline = match strict_deadline {
        Some(end) => end,
        None => deadline_after(timeout)?,
    };
    let setup = connection_setup(setup_deadline, async {
        let connected = peripheral
            .is_connected()
            .await
            .map_err(|e| BulbError::Ble(format!("connection state check failed: {e}")))?;
        if open_new_link(connected, strict_deadline)? {
            owns_connection = true;
            peripheral
                .connect()
                .await
                .map_err(|e| BulbError::Ble(format!("BLE connect failed: {e}")))?;
        }

        peripheral
            .discover_services()
            .await
            .map_err(|e| BulbError::Ble(format!("GATT service discovery failed: {e}")))?;

        let chars = peripheral.characteristics();
        let find_char = |uuid: Uuid| {
            chars
                .iter()
                .find(|c| c.service_uuid == service_uuid && c.uuid == uuid)
                .cloned()
        };

        let cmd_char = find_char(cmd_uuid).ok_or_else(|| {
            BulbError::Ble(format!(
                "missing GATT command characteristic {CHAR_COMMAND_UUID}"
            ))
        })?;
        let state_char = find_char(state_uuid).ok_or_else(|| {
            BulbError::Ble(format!(
                "missing GATT state characteristic {CHAR_STATE_UUID}"
            ))
        })?;
        let telemetry_char = find_char(telemetry_uuid).ok_or_else(|| {
            BulbError::Ble(format!(
                "missing GATT telemetry characteristic {CHAR_TELEMETRY_UUID}"
            ))
        })?;
        let frame_char = find_char(frame_uuid);
        let update_char = find_char(update_uuid);

        Ok::<_, BulbError>((
            cmd_char,
            state_char,
            telemetry_char,
            frame_char,
            update_char,
        ))
    })
    .await;

    let (cmd_char, state_char, telemetry_char, frame_char, update_char) = match setup {
        Ok(chars) => chars,
        Err(err) => {
            if owns_connection {
                let _ = disconnect_peripheral(&peripheral).await;
            }
            return Err(err);
        }
    };

    Ok(BtleplugTransport {
        replies: GattReplies::default(),
        peripheral,
        owns_connection,
        info: Mutex::new(info),
        cmd_char,
        state_char,
        telemetry_char,
        frame_char,
        update_char,
    })
}

async fn disconnect_peripheral(peripheral: &Peripheral) -> Result<(), BulbError> {
    // A peripheral that has already gone to sleep may never acknowledge disconnect.
    tokio::time::timeout(Duration::from_secs(2), peripheral.disconnect())
        .await
        .map_err(|_| BulbError::Ble("BLE disconnect timed out".into()))?
        .map_err(|e| BulbError::Ble(format!("BLE disconnect failed: {e}")))
}

enum GattOperation {
    Read(&'static str),
    CommandWrite(usize),
    UpdateWrite,
}

impl GattOperation {
    fn timeout_error(&self) -> BulbError {
        let message = match self {
            Self::Read(name) => format!("{name} read timed out. Reconnect to the bulb"),
            Self::CommandWrite(_) => "GATT command write timed out. The bulb may have applied \
                the command. Reconnect and check its state before retrying"
                .into(),
            Self::UpdateWrite => {
                "GATT update write timed out. Reconnect to check the update status".into()
            }
        };
        BulbError::Ble(message)
    }
}

// CoreBluetooth in btleplug 0.11 queues callbacks per characteristic. Dropping
// a future doesn't remove its slot, so a later request could lose its reply.
// Serialize requests and leave the transport blocked on timeout or cancellation.
#[derive(Default)]
struct GattReplies {
    blocked: tokio::sync::Mutex<bool>,
}

impl GattReplies {
    async fn wait<T>(
        &self,
        operation: GattOperation,
        request: impl std::future::Future<Output = btleplug::Result<T>>,
    ) -> Result<T, BulbError> {
        let mut blocked = self.blocked.lock().await;
        if *blocked {
            return Err(BulbError::Ble(
                "previous GATT operation did not complete. Reconnect to the bulb".into(),
            ));
        }
        *blocked = true;
        let result = tokio::time::timeout(BLE_REPLY_TIMEOUT, request)
            .await
            .map_err(|_| operation.timeout_error())?;
        *blocked = false;
        result.map_err(|e| match operation {
            GattOperation::Read(name) => BulbError::Ble(format!("{name} read failed: {e}")),
            GattOperation::CommandWrite(len) => command_write_error(len, e),
            GattOperation::UpdateWrite => BulbError::Ble(format!("GATT update write failed: {e}")),
        })
    }
}

/// BLE GATT transport backed by `btleplug`.
///
/// After a GATT timeout or cancellation in flight, disconnect and create a new
/// transport. An unacknowledged command may already have taken effect.
pub struct BtleplugTransport {
    replies: GattReplies,
    peripheral: Peripheral,
    owns_connection: bool,
    info: Mutex<BulbDeviceInfo>,
    cmd_char: Characteristic,
    state_char: Characteristic,
    telemetry_char: Characteristic,
    frame_char: Option<Characteristic>,
    update_char: Option<Characteristic>,
}

impl BtleplugTransport {
    /// Explicitly disconnect the peripheral, even if it was connected before setup.
    /// Controller cleanup only disconnects connections initiated by this transport.
    pub async fn disconnect(&self) -> Result<(), BulbError> {
        disconnect_peripheral(&self.peripheral).await
    }

    /// A missing characteristic is normal on firmware predating diagnostics.
    pub async fn diagnostics(
        &self,
    ) -> Result<Option<bulb_core::diagnostics::Diagnostics>, BulbError> {
        use bulb_core::diagnostics::{Diagnostics, CHAR_DIAGNOSTICS_UUID};
        let uuid = parse_uuid(CHAR_DIAGNOSTICS_UUID)?;
        let service = parse_uuid(SERVICE_UUID)?;
        let Some(ch) = self
            .peripheral
            .characteristics()
            .into_iter()
            .find(|c| c.service_uuid == service && c.uuid == uuid)
        else {
            return Ok(None);
        };
        let bytes = self
            .replies
            .wait(
                GattOperation::Read("diagnostics"),
                self.peripheral.read(&ch),
            )
            .await?;
        Diagnostics::decode(&bytes)
            .map(Some)
            .ok_or_else(|| BulbError::Ble("invalid or unsupported diagnostics".into()))
    }

    fn update_char(&self) -> Result<&Characteristic, BulbError> {
        self.update_char.as_ref().ok_or_else(|| {
            BulbError::Ble(
                "this bulb's firmware is too old for Bluetooth updates. Install it over USB once. If \
                 you just did, turn Bluetooth on this computer off and on, so that it looks again"
                    .into(),
            )
        })
    }
}

#[async_trait]
impl UpdateTransport for BtleplugTransport {
    fn trial_delay(&self) -> Duration {
        bulb_update::TRIAL_SETTLE_TIME
    }

    async fn write_update(&self, message: &[u8]) -> Result<(), BulbError> {
        let write = self
            .peripheral
            .write(self.update_char()?, message, WriteType::WithResponse);
        self.replies.wait(GattOperation::UpdateWrite, write).await
    }

    async fn read_update(&self) -> Result<Vec<u8>, BulbError> {
        let read = self.peripheral.read(self.update_char()?);
        self.replies
            .wait(GattOperation::Read("GATT update"), read)
            .await
    }
}

// A backend may report the default MTU even when longer writes work. Always
// try the whole command first. The bulb doesn't support queued writes.
fn command_write_error(len: usize, e: btleplug::Error) -> BulbError {
    if len > 20 {
        BulbError::Ble(format!(
            "GATT command write failed: {e}. This {len}-byte command needs an ATT MTU of at least {}. \
             The default MTU allows only 20 bytes. Try a shorter command or reconnect with a larger MTU.",
            len + 3
        ))
    } else {
        BulbError::Ble(format!("GATT command write failed: {e}"))
    }
}

#[async_trait]
impl BulbTransport for BtleplugTransport {
    fn owns_ble_connection(&self) -> bool {
        self.owns_connection
    }

    async fn gatt_blocked(&self) -> bool {
        *self.replies.blocked.lock().await
    }

    fn info(&self) -> BulbDeviceInfo {
        self.info
            .lock()
            .map(|info| info.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    async fn write_gatt_command(&self, payload: &[u8]) -> Result<(), BulbError> {
        let write_type = if self.cmd_char.properties.contains(CharPropFlags::WRITE) {
            WriteType::WithResponse
        } else {
            WriteType::WithoutResponse
        };
        self.replies
            .wait(
                GattOperation::CommandWrite(payload.len()),
                self.peripheral.write(&self.cmd_char, payload, write_type),
            )
            .await
    }

    async fn read_gatt_state(&self) -> Result<Vec<u8>, BulbError> {
        let bytes = self
            .replies
            .wait(
                GattOperation::Read("GATT state"),
                self.peripheral.read(&self.state_char),
            )
            .await?;
        if let Ok(state) = decode_state(&bytes) {
            if let Ok(mut info) = self.info.lock() {
                info.name = state.name.to_string();
            }
        }
        Ok(bytes)
    }

    async fn read_gatt_telemetry(&self) -> Result<Vec<u8>, BulbError> {
        self.replies
            .wait(
                GattOperation::Read("GATT telemetry"),
                self.peripheral.read(&self.telemetry_char),
            )
            .await
    }

    async fn read_gatt_frame(&self) -> Result<Vec<u8>, BulbError> {
        let ch = self.frame_char.as_ref().ok_or(BulbError::MissingFrame)?;
        self.replies
            .wait(GattOperation::Read("GATT frame"), self.peripheral.read(ch))
            .await
    }

    async fn disconnect(&self) -> Result<(), BulbError> {
        if self.owns_connection {
            BtleplugTransport::disconnect(self).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Selector::{ExactId, IdOrName, Strongest};
    use super::{rank_ble_candidate, GattOperation, GattReplies, BLE_REPLY_TIMEOUT};
    use crate::BulbError;
    use std::future::pending;

    #[tokio::test(start_paused = true)]
    async fn read_replies_are_bounded_and_identify_the_characteristic() {
        for name in ["GATT state", "GATT telemetry", "GATT frame"] {
            let replies = GattReplies::default();
            let bytes = replies
                .wait(GattOperation::Read(name), async { Ok(vec![42]) })
                .await
                .unwrap();
            assert_eq!(bytes, [42]);
            let start = tokio::time::Instant::now();
            let error = replies
                .wait::<Vec<u8>>(GattOperation::Read(name), pending())
                .await
                .unwrap_err();
            assert_eq!(start.elapsed(), BLE_REPLY_TIMEOUT);
            assert!(error
                .to_string()
                .contains(&format!("{name} read timed out")));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn timed_out_write_is_uncertain_and_blocks_queued_requests() {
        let replies = GattReplies::default();
        let mut attempts = 0;
        let write = replies.wait::<()>(GattOperation::CommandWrite(21), async {
            attempts += 1;
            pending().await
        });
        let read = replies.wait::<()>(GattOperation::Read("GATT state"), async {
            panic!("queued request reached the backend")
        });
        let (write, read) = tokio::join!(biased; write, read);
        assert_eq!(attempts, 1);
        let error = write.unwrap_err().to_string();
        assert!(error.contains("command write timed out"));
        assert!(error.contains("may have applied"));
        assert!(error.contains("check its state"));
        assert!(!error.contains("MTU"));
        assert!(read.unwrap_err().to_string().contains("Reconnect"));
        replies
            .wait::<()>(GattOperation::CommandWrite(21), async {
                panic!("retried on a blocked transport")
            })
            .await
            .unwrap_err();
    }

    #[tokio::test]
    async fn cancelling_an_in_flight_read_also_requires_reconnection() {
        use futures::FutureExt;

        let replies = GattReplies::default();
        let read = replies.wait::<Vec<u8>>(GattOperation::Read("GATT frame"), pending());
        assert!(read.now_or_never().is_none());
        let error = replies
            .wait(GattOperation::UpdateWrite, async { Ok(()) })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Reconnect"));
    }

    #[tokio::test]
    async fn only_failed_long_commands_get_an_mtu_hint() {
        let replies = GattReplies::default();
        replies
            .wait(GattOperation::CommandWrite(21), async { Ok(()) })
            .await
            .unwrap();
        let failed =
            || async { Err::<(), _>(btleplug::Error::RuntimeError("write rejected".into())) };
        let short = replies
            .wait(GattOperation::CommandWrite(20), failed())
            .await
            .unwrap_err()
            .to_string();
        assert!(short.contains("write rejected"));
        assert!(!short.contains("MTU"));

        let long = replies
            .wait(GattOperation::CommandWrite(21), failed())
            .await
            .unwrap_err()
            .to_string();
        assert!(long.contains("write rejected"));
        assert!(long.contains("21-byte"));
        assert!(long.contains("MTU of at least 24"));
        assert!(long.contains("shorter command"));
    }

    #[tokio::test(start_paused = true)]
    async fn setup_deadline_is_distinct_from_a_backend_error() {
        let deadline = super::deadline_after(std::time::Duration::from_secs(5)).unwrap();
        let failed = super::connection_setup(deadline, async {
            Err::<(), _>(BulbError::Ble(
                "BLE connect failed: permission denied".into(),
            ))
        })
        .await;
        assert!(
            matches!(failed, Err(BulbError::Ble(message)) if message == "BLE connect failed: permission denied")
        );
        let stalled = super::connection_setup::<()>(deadline, pending()).await;
        assert!(matches!(stalled, Err(BulbError::BleSetupTimeout)));
    }

    #[tokio::test]
    async fn expired_scan_cannot_start_another_connection_budget() {
        let expired = tokio::time::Instant::now();
        let error: Result<(), _> =
            super::connection_setup(expired, async { panic!("connection must not start") }).await;
        assert!(matches!(error, Err(BulbError::BleSetupTimeout)));
        assert!(matches!(
            super::open_new_link(false, Some(expired)),
            Err(BulbError::BleSetupTimeout)
        ));
    }

    #[tokio::test]
    async fn strict_discovery_will_not_reuse_an_existing_link() {
        let live = Some(super::deadline_after(std::time::Duration::from_secs(40)).unwrap());
        assert!(super::open_new_link(true, live)
            .unwrap_err()
            .to_string()
            .contains("already connected"));
        assert!(super::open_new_link(false, live).unwrap());
        assert!(!super::open_new_link(true, None).unwrap());
    }

    #[tokio::test]
    async fn exact_id_requires_more_than_whitespace() {
        let blank = super::connect_ble(Some("  "), std::time::Duration::ZERO).await;
        assert!(matches!(blank, Err(crate::BulbError::DeviceNotFound(_))));
        let empty = super::connect_ble_by_id("  ", std::time::Duration::ZERO).await;
        assert!(matches!(empty, Err(crate::BulbError::DeviceNotFound(_))));
    }

    #[test]
    fn exact_id_excludes_other_bulbs_before_connection() {
        let selector = ExactId("AB-12");
        for name in [None, Some("AB-12"), Some("Porch AB-12")] {
            assert_eq!(
                rank_ble_candidate(selector, "AB-123", name, true, Some(-20)),
                None
            );
        }
        assert!(rank_ble_candidate(selector, "ab-12", None, true, Some(-90)).is_some());
    }

    #[test]
    fn ble_candidate_ranking_prioritizes_service_and_exact_matches() {
        // With no selector, only service-advertising bulbs qualify.
        assert!(
            rank_ble_candidate(Strongest, "id-1", Some("Random TV"), false, Some(-40)).is_none()
        );
        assert!(
            rank_ble_candidate(Strongest, "id-2", Some("Porch Left"), true, Some(-70)).is_some()
        );

        for id in ["01:23:45:67:89:AB", "12345678-1234-1234-1234-123456789abc"] {
            assert!(rank_ble_candidate(IdOrName(id), "other", Some(id), true, None).is_none());
            assert!(rank_ble_candidate(IdOrName(id), id, None, true, None).is_some());
        }

        // Exact name beats stronger-RSSI substring match.
        let exact = rank_ble_candidate(IdOrName("Porch"), "id-1", Some("Porch"), true, Some(-75));
        let substr = rank_ble_candidate(
            IdOrName("Porch"),
            "id-2",
            Some("Porch Left"),
            true,
            Some(-45),
        );
        assert!(exact > substr);

        // Exact ID beats exact name.
        let exact_id = rank_ble_candidate(IdOrName("id-2"), "id-2", Some("Other"), true, Some(-80));
        let exact_name =
            rank_ble_candidate(IdOrName("id-2"), "id-1", Some("id-2"), true, Some(-40));
        assert!(exact_id > exact_name);

        // Unrelated peripheral without SERVICE_UUID is not matched by loose substring.
        assert!(
            rank_ble_candidate(IdOrName("bulb"), "id-9", Some("Hue Bulb"), false, Some(-30))
                .is_none()
        );

        // Verified bulb advertising SERVICE_UUID beats unverified cached peripheral even on exact name.
        let verified =
            rank_ble_candidate(IdOrName("Porch"), "id-1", Some("Porch"), true, Some(-80));
        let cached = rank_ble_candidate(IdOrName("Porch"), "id-2", Some("Porch"), false, Some(-30));
        assert!(verified > cached);
    }
}
