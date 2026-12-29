//! Local virtual-bulb transport backed by `bulb_core::VirtualBulb` with optional multi-bulb JSON persistence.

use std::collections::HashSet;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bulb_core::text_cmd::TextResult;
use bulb_core::{
    BuiltinPattern, Command, CustomPattern, LightMode, VirtualBulb, MAX_CUSTOM_STOPS,
    MAX_PACKET_LEN,
};
use serde::{Deserialize, Serialize};

use crate::controller::execute_text_on_sim_ext;
use crate::error::BulbError;
use crate::transport::{BulbDeviceInfo, BulbTransport, TransportKind};

const STORE_VERSION: u32 = 1;
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// One named virtual bulb entry stored inside a multi-bulb JSON state file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimStoreEntry {
    pub id: String,
    pub bulb: VirtualBulb,
}

/// On-disk JSON format supporting multiple named simulated bulbs in one file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimStoreFile {
    pub version: u32,
    pub bulbs: Vec<SimStoreEntry>,
}

impl SimStoreFile {
    /// Construct the default 2-bulb virtual home ("Porch Left" + "Tree Top").
    pub fn default_bulbs() -> Self {
        let porch = VirtualBulb::new("Porch Left");

        let mut tree = VirtualBulb::new("Tree Top");
        tree.apply_command(Command::SetBuiltinPattern {
            pattern: BuiltinPattern::Fire,
            params: BuiltinPattern::Fire.default_params(),
        });

        Self {
            version: STORE_VERSION,
            bulbs: vec![
                SimStoreEntry {
                    id: "sim-1".to_string(),
                    bulb: porch,
                },
                SimStoreEntry {
                    id: "sim-2".to_string(),
                    bulb: tree,
                },
            ],
        }
    }

    /// Load a store from disk, or return the default 2-bulb store if the file does not exist.
    pub fn load_or_default(path: &Path) -> Result<Self, BulbError> {
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default_bulbs())
            }
            Err(err) => return Err(err.into()),
        };
        let store: Self = serde_json::from_str(&raw)?;
        store.validate(path)?;
        Ok(store)
    }

    fn validate(&self, path: &Path) -> Result<(), BulbError> {
        if self.version != STORE_VERSION {
            return Err(BulbError::Transport(format!(
                "{} uses unsupported simulator format {}",
                path.display(),
                self.version
            )));
        }
        if self.bulbs.is_empty() {
            return Err(BulbError::Transport(format!(
                "{} contains no bulbs",
                path.display()
            )));
        }
        let mut ids = HashSet::new();
        for entry in &self.bulbs {
            if entry.id.trim().is_empty()
                || entry.id.trim() != entry.id
                || !ids.insert(entry.id.to_ascii_lowercase())
            {
                return Err(BulbError::Transport(format!(
                    "{} contains an invalid or duplicate bulb ID {:?}",
                    path.display(),
                    entry.id
                )));
            }
            // A write replaces the whole file, including other bulbs and inactive presets.
            let presets = entry.bulb.presets.iter().map(|slot| slot.mode);
            for mode in presets.chain([entry.bulb.state.mode]) {
                match mode {
                    LightMode::Unknown => {
                        return Err(BulbError::Transport(format!(
                            "{} has a pattern from a newer version of bulb",
                            path.display()
                        )))
                    }
                    LightMode::Custom {
                        custom: CustomPattern::Sequence { len, .. },
                    } if !(1..=MAX_CUSTOM_STOPS).contains(&usize::from(len)) => {
                        return Err(BulbError::Transport(format!(
                            "{} contains an invalid sequence length {len} for bulb {:?}",
                            path.display(),
                            entry.id
                        )));
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    // Lock a stable sibling because saving replaces the JSON file by rename.
    fn lock(path: &Path) -> Result<File, BulbError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_added_extension("lock"))?;
        file.lock()?;
        Ok(file)
    }

    /// Atomically write the store JSON to disk (creating parent directories as needed).
    pub fn save_to_path(&self, path: &Path) -> Result<(), BulbError> {
        self.validate(path)?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let json = serde_json::to_string_pretty(self)?;
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("bulb-sim.json");
        let tmp_path = path.with_file_name(format!(".{file_name}.{pid}.{seq}.tmp"));
        let mut tmp = File::create_new(&tmp_path)?;
        let result = tmp.write_all(json.as_bytes());
        drop(tmp);
        if let Err(err) = result.and_then(|()| std::fs::rename(&tmp_path, path)) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err.into());
        }
        Ok(())
    }

    /// Find an entry index by id or bulb name (case-insensitive).
    pub fn find_index(&self, selector: &str) -> Option<usize> {
        let needle = selector.trim();
        self.bulbs
            .iter()
            .position(|e| e.id.eq_ignore_ascii_case(needle))
            .or_else(|| {
                self.bulbs
                    .iter()
                    .position(|e| e.bulb.state.name.as_str().eq_ignore_ascii_case(needle))
            })
    }

    /// Allocate the next unused `sim-N` identifier.
    fn next_id(&self) -> String {
        let mut n = self.bulbs.len() + 1;
        loop {
            let candidate = format!("sim-{n}");
            if !self
                .bulbs
                .iter()
                .any(|e| e.id.eq_ignore_ascii_case(&candidate))
            {
                return candidate;
            }
            n += 1;
        }
    }
}

/// List all virtual bulbs in the given state file (or the default 2-bulb set if absent).
pub fn list_sim_devices(state_file: Option<&Path>) -> Result<Vec<BulbDeviceInfo>, BulbError> {
    let store = match state_file {
        Some(path) => SimStoreFile::load_or_default(path)?,
        None => SimStoreFile::default_bulbs(),
    };
    Ok(store
        .bulbs
        .into_iter()
        .map(|entry| BulbDeviceInfo {
            id: entry.id,
            name: entry.bulb.state.name.to_string(),
            rssi: None,
            kind: TransportKind::Sim,
        })
        .collect())
}

/// Transport wrapping a local `Arc<Mutex<VirtualBulb>>` that exercises the exact binary GATT codec.
#[derive(Debug, Clone)]
pub struct SimTransport {
    id: String,
    bulb: Arc<Mutex<VirtualBulb>>,
    state_file: Option<PathBuf>,
}

impl SimTransport {
    /// Open (or create) a virtual bulb by id or name, optionally backed by a multi-bulb JSON file.
    ///
    /// - If `device` is absent or blank, selects `"Porch Left"` (or the first bulb in the store).
    /// - A new name creates a bulb if it fits the UTF-8 byte limit. Longer IDs can still
    ///   select an existing entry.
    pub fn open(state_file: Option<PathBuf>, device: Option<&str>) -> Result<Self, BulbError> {
        let _lock = state_file.as_deref().map(SimStoreFile::lock).transpose()?;
        let mut store = match &state_file {
            Some(path) => SimStoreFile::load_or_default(path)?,
            None => SimStoreFile::default_bulbs(),
        };

        let mut created_new = false;
        let idx = match device.map(str::trim).filter(|s| !s.is_empty()) {
            Some(sel) => {
                if let Some(i) = store.find_index(sel) {
                    i
                } else {
                    if sel.len() > bulb_core::MAX_NAME_LEN {
                        return Err(BulbError::Command(format!(
                            "a new simulated name cannot exceed {} UTF-8 bytes",
                            bulb_core::MAX_NAME_LEN
                        )));
                    }
                    let id = store.next_id();
                    let bulb = VirtualBulb::new(sel);
                    store.bulbs.push(SimStoreEntry { id, bulb });
                    created_new = true;
                    store.bulbs.len() - 1
                }
            }
            None => store.find_index("Porch Left").unwrap_or(0),
        };

        if created_new {
            if let Some(path) = &state_file {
                store.save_to_path(path)?;
            }
        }

        let entry = &store.bulbs[idx];
        Ok(Self {
            id: entry.id.clone(),
            bulb: Arc::new(Mutex::new(entry.bulb.clone())),
            state_file,
        })
    }

    /// Create an ephemeral in-memory `SimTransport` for a single named bulb (no disk I/O).
    pub fn in_memory(name: &str) -> Self {
        Self {
            id: "sim-1".to_string(),
            bulb: Arc::new(Mutex::new(VirtualBulb::new(name))),
            state_file: None,
        }
    }

    /// Wrap an existing shared `Arc<Mutex<VirtualBulb>>` with optional JSON persistence.
    pub fn from_shared(
        id: impl Into<String>,
        bulb: Arc<Mutex<VirtualBulb>>,
        state_file: Option<PathBuf>,
    ) -> Self {
        Self {
            id: id.into(),
            bulb,
            state_file,
        }
    }

    /// Access the underlying `Arc<Mutex<VirtualBulb>>` (useful for tests or embedded UIs).
    pub fn shared_bulb(&self) -> Arc<Mutex<VirtualBulb>> {
        Arc::clone(&self.bulb)
    }

    /// Apply each mutation to the latest saved state, including ticks from a long-lived watch.
    fn update<T>(
        &self,
        apply: impl FnOnce(&mut VirtualBulb) -> Result<T, BulbError>,
    ) -> Result<T, BulbError> {
        let mut bulb = self
            .bulb
            .lock()
            .map_err(|_| BulbError::Transport("simulator mutex poisoned".into()))?;
        let Some(path) = &self.state_file else {
            return apply(&mut bulb);
        };
        let _lock = SimStoreFile::lock(path)?;
        let existing = path.try_exists()?;
        let mut store = SimStoreFile::load_or_default(path)?;
        let entry = match store
            .bulbs
            .iter_mut()
            .find(|e| e.id.eq_ignore_ascii_case(&self.id))
        {
            Some(entry) => entry,
            None => {
                store.bulbs.push(SimStoreEntry {
                    id: self.id.clone(),
                    bulb: bulb.clone(),
                });
                store.bulbs.last_mut().unwrap()
            }
        };
        let mut next = if existing {
            entry.bulb.clone()
        } else {
            bulb.clone()
        };
        let result = apply(&mut next)?;
        if next != entry.bulb {
            entry.bulb = next.clone();
            store.save_to_path(path)?;
        }
        *bulb = next;
        Ok(result)
    }

    /// Refresh from the shared state file (when present) before reading, preserving
    /// the same lock order as `update()` (`self.bulb` then file lock).
    fn read_latest<T>(
        &self,
        read_fn: impl FnOnce(&VirtualBulb) -> Result<T, BulbError>,
    ) -> Result<T, BulbError> {
        let mut bulb = self
            .bulb
            .lock()
            .map_err(|_| BulbError::Transport("simulator mutex poisoned".into()))?;
        if let Some(path) = &self.state_file {
            if path.try_exists()? {
                let _lock = SimStoreFile::lock(path)?;
                if path.try_exists()? {
                    let store = SimStoreFile::load_or_default(path)?;
                    if let Some(entry) = store
                        .bulbs
                        .into_iter()
                        .find(|e| e.id.eq_ignore_ascii_case(&self.id))
                    {
                        *bulb = entry.bulb;
                    }
                }
            }
        }
        read_fn(&bulb)
    }
}

#[async_trait]
impl BulbTransport for SimTransport {
    fn info(&self) -> BulbDeviceInfo {
        let name = self
            .bulb
            .lock()
            .map(|b| b.state.name.to_string())
            .unwrap_or_else(|_| self.id.clone());
        BulbDeviceInfo {
            id: self.id.clone(),
            name,
            rssi: None,
            kind: TransportKind::Sim,
        }
    }

    async fn write_gatt_command(&self, payload: &[u8]) -> Result<(), BulbError> {
        self.update(|bulb| {
            bulb.handle_gatt_write(payload)?;
            Ok(())
        })
    }

    async fn read_gatt_state(&self) -> Result<Vec<u8>, BulbError> {
        self.read_latest(|bulb| {
            let mut buf = [0u8; MAX_PACKET_LEN];
            let n = bulb.read_state_gatt(&mut buf)?;
            Ok(buf[..n].to_vec())
        })
    }

    async fn read_gatt_telemetry(&self) -> Result<Vec<u8>, BulbError> {
        self.read_latest(|bulb| {
            let mut buf = [0u8; MAX_PACKET_LEN];
            let n = bulb.read_telemetry_gatt(&mut buf)?;
            Ok(buf[..n].to_vec())
        })
    }

    async fn read_gatt_frame(&self) -> Result<Vec<u8>, BulbError> {
        self.read_latest(|bulb| {
            let mut buf = [0u8; MAX_PACKET_LEN];
            let n = bulb.read_frame_gatt(&mut buf)?;
            Ok(buf[..n].to_vec())
        })
    }

    async fn exec_sim_text(&self, line: &str) -> Result<Option<TextResult>, BulbError> {
        self.update(|bulb| {
            execute_text_on_sim_ext(bulb, line)
                .map(Some)
                .map_err(BulbError::Command)
        })
    }
}
