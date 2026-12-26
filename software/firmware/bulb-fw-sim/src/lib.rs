//! `bulb-fw-sim` — Rev A board simulator, flash fault-injection helper,
//! and `bulb-client`-compatible WebSocket firmware bridge.

pub mod board;
pub mod nor_flash;
pub mod recording;
pub mod update_flash;
pub mod virtual_pcb;
pub mod ws_bridge;

pub use board::VirtualBoard;
pub use nor_flash::{FlashFault, VirtualNorFlash};
pub use update_flash::{test_image, Tear, VirtualUpdateFlash};
pub use virtual_pcb::{HardwareViolation, PcbTelemetrySnapshot, SleepRecord, VirtualPcbHal};
pub use ws_bridge::{
    build_router, run_firmware_sim_server, spawn_ephemeral_sim_server, EphemeralSimServer,
    FirmwareSimServer,
};
