//! Real BLE GATT transport using `btleplug` (CoreBluetooth on macOS, BlueZ on Linux, WinRT on Windows).

use std::time::Duration;

use async_trait::async_trait;
use btleplug::api::{
    Central, CharPropFlags, Characteristic, Manager as _, Peripheral as _, ScanFilter, WriteType,
};
use btleplug::platform::{Adapter, Manager, Peripheral};
use bulb_core::{
    CHAR_COMMAND_UUID, CHAR_FRAME_UUID, CHAR_STATE_UUID, CHAR_TELEMETRY_UUID, SERVICE_UUID,
};
use uuid::Uuid;

use crate::error::BulbError;
use crate::transport::{BulbDeviceInfo, BulbTransport, TransportKind};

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
    let adapter = default_adapter().await?;

    adapter
        .start_scan(ScanFilter {
            services: vec![service_uuid],
        })
        .await
        .map_err(|e| BulbError::Ble(format!("failed to start BLE scan: {e}")))?;

    tokio::time::sleep(timeout).await;
    let _ = adapter.stop_scan().await;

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

/// Connect to a physical Christmas Bulb over BLE GATT and discover its characteristics.
pub async fn connect_ble(
    id_or_name: Option<&str>,
    timeout: Duration,
) -> Result<BtleplugTransport, BulbError> {
    let service_uuid = parse_uuid(SERVICE_UUID)?;
    let cmd_uuid = parse_uuid(CHAR_COMMAND_UUID)?;
    let state_uuid = parse_uuid(CHAR_STATE_UUID)?;
    let telemetry_uuid = parse_uuid(CHAR_TELEMETRY_UUID)?;
    let frame_uuid = parse_uuid(CHAR_FRAME_UUID)?;

    let adapter = default_adapter().await?;
    adapter
        .start_scan(ScanFilter {
            services: vec![service_uuid],
        })
        .await
        .map_err(|e| BulbError::Ble(format!("failed to start BLE scan: {e}")))?;

    tokio::time::sleep(timeout).await;
    let _ = adapter.stop_scan().await;

    let peripherals = adapter
        .peripherals()
        .await
        .map_err(|e| BulbError::Ble(format!("failed to list BLE peripherals: {e}")))?;

    let mut candidates: Vec<(Peripheral, BulbDeviceInfo)> = Vec::new();
    for p in peripherals {
        let Ok(Some(props)) = p.properties().await else {
            continue;
        };
        let has_service = props.services.contains(&service_uuid);
        let id = p.id().to_string();
        let local_name = props.local_name.clone();

        let matches_selector = match id_or_name {
            Some(sel) => {
                let s = sel.trim();
                id.eq_ignore_ascii_case(s)
                    || local_name.as_deref().is_some_and(|n| {
                        n.eq_ignore_ascii_case(s)
                            || n.to_ascii_lowercase().contains(&s.to_ascii_lowercase())
                    })
            }
            None => has_service,
        };

        if (has_service || id_or_name.is_some()) && matches_selector {
            let name = local_name
                .unwrap_or_else(|| format!("Christmas Bulb ({})", &id[..id.len().min(8)]));
            candidates.push((
                p,
                BulbDeviceInfo {
                    id,
                    name,
                    rssi: props.rssi,
                    kind: TransportKind::Ble,
                },
            ));
        }
    }

    candidates.sort_by_key(|b| std::cmp::Reverse(b.1.rssi));
    let (peripheral, info) = candidates.into_iter().next().ok_or_else(|| {
        BulbError::DeviceNotFound(
            id_or_name
                .map(|s| format!("BLE bulb matching '{s}'"))
                .unwrap_or_else(|| "no Christmas Bulb advertising SERVICE_UUID found".into()),
        )
    })?;

    if !peripheral
        .is_connected()
        .await
        .map_err(|e| BulbError::Ble(format!("connection state check failed: {e}")))?
    {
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
    let find_char = |uuid: Uuid| chars.iter().find(|c| c.uuid == uuid).cloned();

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

    Ok(BtleplugTransport {
        peripheral,
        info,
        cmd_char,
        state_char,
        telemetry_char,
        frame_char,
    })
}

/// BLE GATT transport backed by `btleplug`.
pub struct BtleplugTransport {
    peripheral: Peripheral,
    info: BulbDeviceInfo,
    cmd_char: Characteristic,
    state_char: Characteristic,
    telemetry_char: Characteristic,
    frame_char: Option<Characteristic>,
}

impl BtleplugTransport {
    /// Explicitly disconnect the underlying BLE peripheral.
    pub async fn disconnect(&self) -> Result<(), BulbError> {
        self.peripheral
            .disconnect()
            .await
            .map_err(|e| BulbError::Ble(format!("BLE disconnect failed: {e}")))
    }
}

#[async_trait]
impl BulbTransport for BtleplugTransport {
    fn info(&self) -> BulbDeviceInfo {
        self.info.clone()
    }

    async fn write_gatt_command(&self, payload: &[u8]) -> Result<(), BulbError> {
        let write_type = if self.cmd_char.properties.contains(CharPropFlags::WRITE) {
            WriteType::WithResponse
        } else {
            WriteType::WithoutResponse
        };
        self.peripheral
            .write(&self.cmd_char, payload, write_type)
            .await
            .map_err(|e| BulbError::Ble(format!("GATT command write failed: {e}")))
    }

    async fn read_gatt_state(&self) -> Result<Vec<u8>, BulbError> {
        self.peripheral
            .read(&self.state_char)
            .await
            .map_err(|e| BulbError::Ble(format!("GATT state read failed: {e}")))
    }

    async fn read_gatt_telemetry(&self) -> Result<Vec<u8>, BulbError> {
        self.peripheral
            .read(&self.telemetry_char)
            .await
            .map_err(|e| BulbError::Ble(format!("GATT telemetry read failed: {e}")))
    }

    async fn read_gatt_frame(&self) -> Result<Vec<u8>, BulbError> {
        let ch = self.frame_char.as_ref().ok_or_else(|| {
            BulbError::Ble(format!(
                "device does not expose frame characteristic {CHAR_FRAME_UUID}"
            ))
        })?;
        self.peripheral
            .read(ch)
            .await
            .map_err(|e| BulbError::Ble(format!("GATT frame read failed: {e}")))
    }
}
