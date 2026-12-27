//! C-ABI FFI wrapper around `bulb-core` for native SwiftUI + CoreBluetooth iOS apps
//! and macOS SwiftPM tests.
//!
//! All exported functions:
//! - Guard against Rust panics unwinding across the C ABI boundary (`catch_unwind`).
//! - Handle `NULL` pointers safely without undefined behavior.
//! - Return heap-allocated NUL-terminated UTF-8 strings (`char *`) that callers free via
//!   `bulb_string_free`, except static UUID getters which return static strings that must
//!   NOT be freed.

use std::ffi::{c_char, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::slice;

use bulb_core::diagnostics::{Diagnostics, CHAR_DIAGNOSTICS_UUID};
use bulb_core::text_cmd::{execute_text_on_sim, parse_text_command, TextAction, TextResult};
use bulb_core::{
    decode_state, decode_telemetry, encode_command, encode_frame, BuiltinPattern, BulbState,
    Command, DeviceTelemetry, PatternEngine, PresetSlot, Rgbw, VirtualBulb, CHAR_COMMAND_UUID,
    CHAR_FRAME_UUID, CHAR_STATE_UUID, CHAR_TELEMETRY_UUID, LED_COUNT, MAX_PACKET_LEN,
    PALETTE_SWATCHES, PRESET_COUNT, SERVICE_UUID,
};
use serde::{Deserialize, Serialize};

const FRAME_BYTES: usize = LED_COUNT * 4;

const BULB_ERR_NULL_OR_UTF8: i32 = -1;
const BULB_ERR_INVALID_JSON: i32 = -2;
const BULB_ERR_PROTOCOL: i32 = -3;
const BULB_ERR_NOT_A_COMMAND: i32 = -4;
const BULB_ERR_PANIC: i32 = -99;

const SERVICE_UUID_CSTR: &CStr = c"c1050001-b01b-4c48-9a54-786d61730001";
const CHAR_COMMAND_UUID_CSTR: &CStr = c"c1050002-b01b-4c48-9a54-786d61730001";
const CHAR_STATE_UUID_CSTR: &CStr = c"c1050003-b01b-4c48-9a54-786d61730001";
const CHAR_TELEMETRY_UUID_CSTR: &CStr = c"c1050004-b01b-4c48-9a54-786d61730001";
const CHAR_FRAME_UUID_CSTR: &CStr = c"c1050005-b01b-4c48-9a54-786d61730001";

const CHAR_DIAGNOSTICS_UUID_CSTR: &CStr = c"c1050007-b01b-4c48-9a54-786d61730001";

const fn bytes_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

// Compile-time guarantee that static C UUID strings stay identical to `bulb-core`.
const _: () = {
    assert!(bytes_eq(
        SERVICE_UUID_CSTR.to_bytes(),
        SERVICE_UUID.as_bytes()
    ));
    assert!(bytes_eq(
        CHAR_COMMAND_UUID_CSTR.to_bytes(),
        CHAR_COMMAND_UUID.as_bytes()
    ));
    assert!(bytes_eq(
        CHAR_STATE_UUID_CSTR.to_bytes(),
        CHAR_STATE_UUID.as_bytes()
    ));
    assert!(bytes_eq(
        CHAR_TELEMETRY_UUID_CSTR.to_bytes(),
        CHAR_TELEMETRY_UUID.as_bytes()
    ));
    assert!(bytes_eq(
        CHAR_FRAME_UUID_CSTR.to_bytes(),
        CHAR_FRAME_UUID.as_bytes()
    ));
    assert!(bytes_eq(
        CHAR_DIAGNOSTICS_UUID_CSTR.to_bytes(),
        CHAR_DIAGNOSTICS_UUID.as_bytes()
    ));
    assert!(FRAME_BYTES == 36);
};

/// Opaque handle to a simulated Christmas Bulb (`bulb_core::VirtualBulb`).
pub struct BulbSim {
    inner: VirtualBulb,
}

macro_rules! json_to_c_ptr {
    ($val:expr) => {
        match serde_json::to_string($val) {
            Ok(s) => match CString::new(s) {
                Ok(c) => c.into_raw(),
                Err(_) => ptr::null_mut(),
            },
            Err(_) => ptr::null_mut(),
        }
    };
}

mod update;

#[inline]
fn ffi_guard_i32<F: FnOnce() -> i32>(f: F) -> i32 {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(BULB_ERR_PANIC)
}

#[inline]
fn ffi_guard_ptr<T, F: FnOnce() -> *mut T>(f: F) -> *mut T {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(ptr::null_mut())
}

#[inline]
fn ffi_guard_unit<F: FnOnce()>(f: F) {
    let _ = catch_unwind(AssertUnwindSafe(f));
}

#[inline]
unsafe fn cstr_to_str<'a>(ptr: *const c_char) -> Result<&'a str, i32> {
    if ptr.is_null() {
        return Err(BULB_ERR_NULL_OR_UTF8);
    }
    // SAFETY: Caller guarantees `ptr` points to a valid NUL-terminated C string.
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map_err(|_| BULB_ERR_NULL_OR_UTF8)
}

#[inline]
unsafe fn copy_to_out_buf(src: &[u8], out_buf: *mut u8, out_cap: usize) -> i32 {
    if out_buf.is_null() {
        return BULB_ERR_NULL_OR_UTF8;
    }
    if src.len() > out_cap {
        return BULB_ERR_PROTOCOL;
    }
    // SAFETY: `out_buf` is non-null and caller guarantees `out_cap >= src.len()` writable bytes.
    unsafe {
        ptr::copy_nonoverlapping(src.as_ptr(), out_buf, src.len());
    }
    src.len() as i32
}

#[inline]
unsafe fn write_frame_to_out(frame: &[Rgbw; LED_COUNT], out_rgbw_36: *mut u8) -> i32 {
    if out_rgbw_36.is_null() {
        return BULB_ERR_NULL_OR_UTF8;
    }
    let mut raw = [0u8; FRAME_BYTES];
    match encode_frame(frame, &mut raw) {
        Ok(n) if n == FRAME_BYTES => {
            // SAFETY: `out_rgbw_36` is non-null and caller guarantees 36 writable bytes.
            unsafe {
                ptr::copy_nonoverlapping(raw.as_ptr(), out_rgbw_36, FRAME_BYTES);
            }
            FRAME_BYTES as i32
        }
        _ => BULB_ERR_PROTOCOL,
    }
}

// =========================================================================
// Protocol UUIDs (static NUL-terminated C strings — do NOT free)
// =========================================================================

#[no_mangle]
pub extern "C" fn bulb_service_uuid() -> *const c_char {
    SERVICE_UUID_CSTR.as_ptr()
}

#[no_mangle]
pub extern "C" fn bulb_char_command_uuid() -> *const c_char {
    CHAR_COMMAND_UUID_CSTR.as_ptr()
}

#[no_mangle]
pub extern "C" fn bulb_char_state_uuid() -> *const c_char {
    CHAR_STATE_UUID_CSTR.as_ptr()
}

#[no_mangle]
pub extern "C" fn bulb_char_telemetry_uuid() -> *const c_char {
    CHAR_TELEMETRY_UUID_CSTR.as_ptr()
}

#[no_mangle]
pub extern "C" fn bulb_char_frame_uuid() -> *const c_char {
    CHAR_FRAME_UUID_CSTR.as_ptr()
}

#[no_mangle]
pub extern "C" fn bulb_char_diagnostics_uuid() -> *const c_char {
    CHAR_DIAGNOSTICS_UUID_CSTR.as_ptr()
}

// =========================================================================
// Memory Management
// =========================================================================

/// Free a NUL-terminated string allocated by a `bulb_*` function.
///
/// # Safety
/// `ptr` must either be `NULL` or a pointer previously returned by a heap-allocating
/// `bulb_*` function in this library, and must not be freed more than once.
#[no_mangle]
pub unsafe extern "C" fn bulb_string_free(ptr: *mut c_char) {
    ffi_guard_unit(|| {
        if !ptr.is_null() {
            // SAFETY: Caller passes a pointer created via `CString::into_raw`.
            unsafe {
                drop(CString::from_raw(ptr));
            }
        }
    });
}

// =========================================================================
// Binary BLE GATT Codec
// =========================================================================

/// Encode a JSON `Command` into raw BLE GATT command bytes.
///
/// Returns encoded byte length (`>= 0`) or negative error code:
/// - `-1`: null pointer or invalid UTF-8
/// - `-2`: invalid JSON
/// - `-3`: protocol error or `out_cap` too small
///
/// # Safety
/// `cmd_json` must be `NULL` or a valid NUL-terminated C string.
/// `out_buf` must be `NULL` or valid for writes of `out_cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn bulb_encode_command_json(
    cmd_json: *const c_char,
    out_buf: *mut u8,
    out_cap: usize,
) -> i32 {
    ffi_guard_i32(|| {
        if cmd_json.is_null() || out_buf.is_null() {
            return BULB_ERR_NULL_OR_UTF8;
        }
        let json_str = match unsafe { cstr_to_str(cmd_json) } {
            Ok(s) => s,
            Err(code) => return code,
        };
        let cmd: Command = match serde_json::from_str(json_str) {
            Ok(c) => c,
            Err(_) => return BULB_ERR_INVALID_JSON,
        };
        let mut tmp = [0u8; MAX_PACKET_LEN];
        let n = match encode_command(&cmd, &mut tmp) {
            Ok(n) => n,
            Err(_) => return BULB_ERR_PROTOCOL,
        };
        unsafe { copy_to_out_buf(&tmp[..n], out_buf, out_cap) }
    })
}

/// Decode raw BLE State characteristic bytes into a newly allocated JSON `BulbState` string.
///
/// # Safety
/// `data` must be `NULL` or valid for reads of `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn bulb_decode_state_json(data: *const u8, len: usize) -> *mut c_char {
    ffi_guard_ptr(|| {
        if data.is_null() || len == 0 || len > isize::MAX as usize {
            return ptr::null_mut();
        }
        // SAFETY: `data` is non-null and valid for `len` bytes.
        let bytes = unsafe { slice::from_raw_parts(data, len) };
        match decode_state(bytes) {
            Ok(state) => json_to_c_ptr!(&state),
            Err(_) => ptr::null_mut(),
        }
    })
}

/// Decode raw BLE Telemetry characteristic bytes into a newly allocated JSON `DeviceTelemetry`.
///
/// # Safety
/// `data` must be `NULL` or valid for reads of `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn bulb_decode_telemetry_json(data: *const u8, len: usize) -> *mut c_char {
    ffi_guard_ptr(|| {
        if data.is_null() || len == 0 || len > isize::MAX as usize {
            return ptr::null_mut();
        }
        // SAFETY: `data` is non-null and valid for `len` bytes.
        let bytes = unsafe { slice::from_raw_parts(data, len) };
        match decode_telemetry(bytes) {
            Ok(telemetry) => json_to_c_ptr!(&telemetry),
            Err(_) => ptr::null_mut(),
        }
    })
}

/// Decode optional diagnostics, returning NULL for unsupported or malformed packets.
///
/// # Safety
/// `data` must be `NULL` or valid for reads of `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn bulb_decode_diagnostics_json(data: *const u8, len: usize) -> *mut c_char {
    ffi_guard_ptr(|| {
        if data.is_null() || len == 0 || len > isize::MAX as usize {
            return ptr::null_mut();
        }
        // SAFETY: The caller guarantees a readable buffer of this length.
        let bytes = unsafe { slice::from_raw_parts(data, len) };
        let Some(diagnostics) = Diagnostics::decode(bytes) else {
            return ptr::null_mut();
        };
        json_to_c_ptr!(&serde_json::json!({
            "recovery": diagnostics.recovery,
            "token": diagnostics.token(),
            "record": diagnostics.crash.as_ref().map(ToString::to_string),
        }))
    })
}

/// Parse a `bulb_core::text_cmd` line into raw BLE GATT command bytes.
///
/// `state_json` may be `NULL` to use `BulbState::default()`.
/// Returns encoded byte length (`>= 0`), or negative on error / non-command.
///
/// # Safety
/// `line` and `state_json` must be `NULL` or valid NUL-terminated C strings.
/// `out_buf` must be `NULL` or valid for writes of `out_cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn bulb_parse_text_cmd_to_gatt(
    line: *const c_char,
    state_json: *const c_char,
    out_buf: *mut u8,
    out_cap: usize,
) -> i32 {
    ffi_guard_i32(|| {
        if line.is_null() || out_buf.is_null() {
            return BULB_ERR_NULL_OR_UTF8;
        }
        let line_str = match unsafe { cstr_to_str(line) } {
            Ok(s) => s,
            Err(code) => return code,
        };
        let state = if state_json.is_null() {
            BulbState::default()
        } else {
            let state_str = match unsafe { cstr_to_str(state_json) } {
                Ok(s) => s,
                Err(code) => return code,
            };
            match serde_json::from_str::<BulbState>(state_str) {
                Ok(st) => st,
                Err(_) => return BULB_ERR_INVALID_JSON,
            }
        };

        let cmd = match parse_text_command(line_str, &state) {
            Ok(TextAction::Command(c)) => c,
            Ok(TextAction::TogglePower) => Command::SetPower { on: !state.power },
            Ok(_) | Err(_) => return BULB_ERR_NOT_A_COMMAND,
        };

        let mut tmp = [0u8; MAX_PACKET_LEN];
        let n = match encode_command(&cmd, &mut tmp) {
            Ok(n) => n,
            Err(_) => return BULB_ERR_PROTOCOL,
        };
        unsafe { copy_to_out_buf(&tmp[..n], out_buf, out_cap) }
    })
}

// =========================================================================
// 60fps Pattern Renderer & Color Utilities
// =========================================================================

/// Render a 9-LED frame from `BulbState` JSON at `time_ms` into 36 `[r, g, b, w]` bytes.
///
/// Returns `36` on success or negative error code (`-1` null/utf8, `-2` bad json).
///
/// # Safety
/// `state_json` must be `NULL` or a valid NUL-terminated C string.
/// `out_rgbw_36` must be `NULL` or valid for writes of 36 bytes.
#[no_mangle]
pub unsafe extern "C" fn bulb_render_frame_json(
    state_json: *const c_char,
    time_ms: u64,
    identify: bool,
    fade_scale: u8,
    out_rgbw_36: *mut u8,
) -> i32 {
    ffi_guard_i32(|| {
        if state_json.is_null() || out_rgbw_36.is_null() {
            return BULB_ERR_NULL_OR_UTF8;
        }
        let state_str = match unsafe { cstr_to_str(state_json) } {
            Ok(s) => s,
            Err(code) => return code,
        };
        let state: BulbState = match serde_json::from_str(state_str) {
            Ok(s) => s,
            Err(_) => return BULB_ERR_INVALID_JSON,
        };
        let frame = PatternEngine::render_frame(&state, time_ms, identify, fade_scale);
        unsafe { write_frame_to_out(&frame, out_rgbw_36) }
    })
}

/// Convert an RGBW pixel to an sRGB preview triplet `[r, g, b]` in `out_rgb_3`.
///
/// # Safety
/// `out_rgb_3` must be `NULL` or valid for writes of 3 bytes.
#[no_mangle]
pub unsafe extern "C" fn bulb_rgbw_to_srgb_preview(r: u8, g: u8, b: u8, w: u8, out_rgb_3: *mut u8) {
    ffi_guard_unit(|| {
        if out_rgb_3.is_null() {
            return;
        }
        let (sr, sg, sb) = Rgbw::new(r, g, b, w).to_srgb_preview();
        let raw = [sr, sg, sb];
        // SAFETY: `out_rgb_3` is non-null and caller guarantees 3 writable bytes.
        unsafe {
            ptr::copy_nonoverlapping(raw.as_ptr(), out_rgb_3, 3);
        }
    });
}

/// Convert the picker hue to RGB drive levels, packed as 0x00RRGGBB.
#[no_mangle]
pub extern "C" fn bulb_hsv_to_rgb(h: u16, s: u8, v: u8) -> u32 {
    let Rgbw { r, g, b, .. } = Rgbw::from_bulb_hsv(h, s, v);
    u32::from_be_bytes([0, r, g, b])
}

/// Read back picker HSV, packed as 0xHHHHSSVV.
#[no_mangle]
pub extern "C" fn bulb_rgb_to_hsv(r: u8, g: u8, b: u8) -> u32 {
    let hsv = Rgbw::rgb(r, g, b).bulb_hsv();
    (u32::from(hsv.h) << 16) | (u32::from(hsv.s) << 8) | u32::from(hsv.v)
}

/// Approximate swatch color, packed as 0x00RRGGBB.
#[no_mangle]
pub extern "C" fn bulb_picker_preview(r: u8, g: u8, b: u8, w: u8) -> u32 {
    let (r, g, b) = Rgbw::new(r, g, b, w).picker_preview();
    u32::from_be_bytes([0, r, g, b])
}

/// Convert color temperature in Kelvin (`1800..=6500`) to `[r, g, b, w]` in `out_rgbw_4`.
///
/// # Safety
/// `out_rgbw_4` must be `NULL` or valid for writes of 4 bytes.
#[no_mangle]
pub unsafe extern "C" fn bulb_kelvin_to_rgbw(kelvin: u16, out_rgbw_4: *mut u8) {
    ffi_guard_unit(|| {
        if out_rgbw_4.is_null() {
            return;
        }
        let c = Rgbw::from_kelvin(kelvin);
        let raw = [c.r, c.g, c.b, c.w];
        // SAFETY: `out_rgbw_4` is non-null and caller guarantees 4 writable bytes.
        unsafe {
            ptr::copy_nonoverlapping(raw.as_ptr(), out_rgbw_4, 4);
        }
    });
}

/// Return a newly allocated JSON array of the curated `PALETTE_SWATCHES` `Rgbw` structs.
#[no_mangle]
pub extern "C" fn bulb_palette_swatches_json() -> *mut c_char {
    ffi_guard_ptr(|| json_to_c_ptr!(&PALETTE_SWATCHES))
}

/// Return a newly allocated JSON object of `BuiltinPattern::default_params()` for `pattern_id`.
/// Returns `NULL` if `pattern_id` is out of range (`0..=8`).
#[no_mangle]
pub extern "C" fn bulb_default_pattern_params_json(pattern_id: u8) -> *mut c_char {
    ffi_guard_ptr(|| match BuiltinPattern::from_u8(pattern_id) {
        Some(pattern) => json_to_c_ptr!(&pattern.default_params()),
        None => ptr::null_mut(),
    })
}

// =========================================================================
// Command Preview
// =========================================================================

/// A bulb as an app knows it: its last reports, and the fade and identify flash that reports leave
/// out. Times are on the app's own clock, and zero when there is no fade or flash.
#[derive(Serialize, Deserialize)]
struct BulbSnapshot {
    state: BulbState,
    telemetry: DeviceTelemetry,
    presets: [PresetSlot; PRESET_COUNT],
    fade_until_ms: u64,
    fade_total_ms: u64,
    identify_until_ms: u64,
}

impl BulbSnapshot {
    fn new(bulb: &VirtualBulb, telemetry: DeviceTelemetry, now_ms: u64) -> Self {
        let until = |remaining_ms: u64| match remaining_ms {
            0 => 0,
            ms => now_ms.saturating_add(ms),
        };
        Self {
            state: bulb.state,
            telemetry,
            presets: bulb.presets,
            fade_until_ms: until(bulb.fade_remaining_ms),
            fade_total_ms: bulb.fade_total_ms,
            identify_until_ms: until(bulb.identify_remaining_ms),
        }
    }

    fn bulb(&self, now_ms: u64) -> VirtualBulb {
        let mut bulb = VirtualBulb::default();
        bulb.load_reports(self.state, &self.telemetry, self.presets);
        bulb.identify_remaining_ms = self.identify_until_ms.saturating_sub(now_ms);
        let fade_ms = self.fade_until_ms.saturating_sub(now_ms);
        if fade_ms > 0 {
            // The reported countdown includes the fade.
            bulb.sleep_remaining_ms = bulb.sleep_remaining_ms.saturating_sub(fade_ms);
            bulb.fade_total_ms = self.fade_total_ms;
            bulb.fade_remaining_ms = fade_ms;
        } else if self.fade_total_ms > 0 {
            // The fade is over, but the bulb hasn't reported that it's asleep yet.
            bulb.apply_command(Command::SleepNow { fade_out_secs: 0 });
        }
        bulb
    }
}

/// Apply a raw BLE GATT Command write to a JSON `BulbSnapshot`, to show its effect before the bulb
/// reports it. Returns a newly allocated JSON `BulbSnapshot`, or `NULL` on invalid input.
///
/// # Safety
/// `snapshot_json` must be `NULL` or a valid NUL-terminated C string.
/// `data` must be `NULL` or valid for reads of `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn bulb_snapshot_apply_json(
    snapshot_json: *const c_char,
    now_ms: u64,
    data: *const u8,
    len: usize,
) -> *mut c_char {
    ffi_guard_ptr(|| {
        if data.is_null() || len > isize::MAX as usize {
            return ptr::null_mut();
        }
        let Ok(json) = (unsafe { cstr_to_str(snapshot_json) }) else {
            return ptr::null_mut();
        };
        let Ok(known) = serde_json::from_str::<BulbSnapshot>(json) else {
            return ptr::null_mut();
        };
        let mut bulb = known.bulb(now_ms);
        // SAFETY: `data` is non-null and valid for `len` bytes.
        if bulb
            .handle_gatt_write(unsafe { slice::from_raw_parts(data, len) })
            .is_err()
        {
            return ptr::null_mut();
        }
        let mut telemetry = known.telemetry;
        bulb.update_telemetry(&mut telemetry);
        json_to_c_ptr!(&BulbSnapshot::new(&bulb, telemetry, now_ms))
    })
}

// =========================================================================
// Opaque Virtual Bulb Simulator (`BulbSim`)
// =========================================================================

/// Create a new opaque `BulbSim` instance (free with `bulb_sim_free`).
///
/// # Safety
/// `name` must be `NULL` or a valid NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn bulb_sim_new(name: *const c_char) -> *mut BulbSim {
    ffi_guard_ptr(|| {
        let inner = if name.is_null() {
            VirtualBulb::default()
        } else {
            match unsafe { cstr_to_str(name) } {
                Ok(s) if !s.trim().is_empty() => VirtualBulb::new(s),
                _ => VirtualBulb::default(),
            }
        };
        Box::into_raw(Box::new(BulbSim { inner }))
    })
}

/// Destroy a `BulbSim` instance. Safe to call with `NULL`.
///
/// # Safety
/// `sim` must either be `NULL` or a pointer returned by `bulb_sim_new` that has not yet been freed.
#[no_mangle]
pub unsafe extern "C" fn bulb_sim_free(sim: *mut BulbSim) {
    ffi_guard_unit(|| {
        if !sim.is_null() {
            // SAFETY: Caller passes a pointer created via `Box::into_raw`.
            unsafe {
                drop(Box::from_raw(sim));
            }
        }
    });
}

/// Apply a raw BLE GATT Command write to the simulator.
///
/// Returns `0` on success, `-1` on null pointer, `-3` on protocol error.
///
/// # Safety
/// `sim` must be `NULL` or a valid `BulbSim` pointer.
/// `data` must be `NULL` or valid for reads of `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn bulb_sim_write_gatt(
    sim: *mut BulbSim,
    data: *const u8,
    len: usize,
) -> i32 {
    ffi_guard_i32(|| {
        if sim.is_null() || data.is_null() {
            return BULB_ERR_NULL_OR_UTF8;
        }
        if len > isize::MAX as usize {
            return BULB_ERR_PROTOCOL;
        }
        // SAFETY: `sim` is non-null and exclusively accessed; `data` is non-null for `len` bytes.
        let sim_ref = unsafe { &mut *sim };
        let bytes = unsafe { slice::from_raw_parts(data, len) };
        match sim_ref.inner.handle_gatt_write(bytes) {
            Ok(_) => 0,
            Err(_) => BULB_ERR_PROTOCOL,
        }
    })
}

/// Read the raw BLE GATT State characteristic bytes from the simulator.
///
/// Returns encoded byte length (`>= 0`) or negative error code.
///
/// # Safety
/// `sim` must be `NULL` or a valid `BulbSim` pointer.
/// `out_buf` must be `NULL` or valid for writes of `out_cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn bulb_sim_read_state_gatt(
    sim: *const BulbSim,
    out_buf: *mut u8,
    out_cap: usize,
) -> i32 {
    ffi_guard_i32(|| {
        if sim.is_null() || out_buf.is_null() {
            return BULB_ERR_NULL_OR_UTF8;
        }
        // SAFETY: `sim` is non-null and valid for shared read.
        let sim_ref = unsafe { &*sim };
        let mut tmp = [0u8; MAX_PACKET_LEN];
        let n = match sim_ref.inner.read_state_gatt(&mut tmp) {
            Ok(n) => n,
            Err(_) => return BULB_ERR_PROTOCOL,
        };
        unsafe { copy_to_out_buf(&tmp[..n], out_buf, out_cap) }
    })
}

/// Read the raw BLE GATT Telemetry characteristic bytes from the simulator.
///
/// Returns encoded byte length (`>= 0`) or negative error code.
///
/// # Safety
/// `sim` must be `NULL` or a valid `BulbSim` pointer.
/// `out_buf` must be `NULL` or valid for writes of `out_cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn bulb_sim_read_telemetry_gatt(
    sim: *const BulbSim,
    out_buf: *mut u8,
    out_cap: usize,
) -> i32 {
    ffi_guard_i32(|| {
        if sim.is_null() || out_buf.is_null() {
            return BULB_ERR_NULL_OR_UTF8;
        }
        // SAFETY: `sim` is non-null and valid for shared read.
        let sim_ref = unsafe { &*sim };
        let mut tmp = [0u8; MAX_PACKET_LEN];
        let n = match sim_ref.inner.read_telemetry_gatt(&mut tmp) {
            Ok(n) => n,
            Err(_) => return BULB_ERR_PROTOCOL,
        };
        unsafe { copy_to_out_buf(&tmp[..n], out_buf, out_cap) }
    })
}

/// Zero-allocation 60fps frame render directly from simulator state at `time_ms`.
///
/// Writes 9×4 `[r, g, b, w]` bytes in wire order (`0..9`). Returns `36` on success.
///
/// # Safety
/// `sim` must be `NULL` or a valid `BulbSim` pointer.
/// `out_rgbw_36` must be `NULL` or valid for writes of 36 bytes.
#[no_mangle]
pub unsafe extern "C" fn bulb_sim_render_frame(
    sim: *const BulbSim,
    time_ms: u64,
    out_rgbw_36: *mut u8,
) -> i32 {
    ffi_guard_i32(|| {
        if sim.is_null() || out_rgbw_36.is_null() {
            return BULB_ERR_NULL_OR_UTF8;
        }
        // SAFETY: `sim` is non-null and valid for shared read.
        let sim_ref = unsafe { &*sim };
        let frame = sim_ref.inner.render_frame_at(time_ms);
        unsafe { write_frame_to_out(&frame, out_rgbw_36) }
    })
}

/// Advance the simulator clock, sleep timers, fade-out, schedule, and battery model.
///
/// # Safety
/// `sim` must be `NULL` or a valid `BulbSim` pointer.
#[no_mangle]
pub unsafe extern "C" fn bulb_sim_tick(sim: *mut BulbSim, delta_ms: u64) {
    ffi_guard_unit(|| {
        if sim.is_null() {
            return;
        }
        // SAFETY: `sim` is non-null and exclusively accessed.
        unsafe { (&mut *sim).inner.tick(delta_ms) };
    });
}

/// Override simulated battery voltage in millivolts.
///
/// # Safety
/// `sim` must be `NULL` or a valid `BulbSim` pointer.
#[no_mangle]
pub unsafe extern "C" fn bulb_sim_set_battery_mv(sim: *mut BulbSim, mv: u16) {
    ffi_guard_unit(|| {
        if sim.is_null() {
            return;
        }
        // SAFETY: `sim` is non-null and exclusively accessed.
        unsafe { (&mut *sim).inner.set_battery_mv(mv) };
    });
}

/// Toggle simulated USB-C charging state.
///
/// # Safety
/// `sim` must be `NULL` or a valid `BulbSim` pointer.
#[no_mangle]
pub unsafe extern "C" fn bulb_sim_set_charging(sim: *mut BulbSim, charging: bool) {
    ffi_guard_unit(|| {
        if sim.is_null() {
            return;
        }
        // SAFETY: `sim` is non-null and exclusively accessed.
        unsafe { (&mut *sim).inner.set_charging(charging) };
    });
}

/// Simulate pressing physical button SW1 (IO9).
///
/// # Safety
/// `sim` must be `NULL` or a valid `BulbSim` pointer.
#[no_mangle]
pub unsafe extern "C" fn bulb_sim_press_button(sim: *mut BulbSim) {
    ffi_guard_unit(|| {
        if sim.is_null() {
            return;
        }
        // SAFETY: `sim` is non-null and exclusively accessed.
        unsafe { (&mut *sim).inner.press_button() };
    });
}

/// Return a newly allocated JSON string of the simulator's `BulbState`.
///
/// # Safety
/// `sim` must be `NULL` or a valid `BulbSim` pointer.
#[no_mangle]
pub unsafe extern "C" fn bulb_sim_state_json(sim: *const BulbSim) -> *mut c_char {
    ffi_guard_ptr(|| {
        if sim.is_null() {
            return ptr::null_mut();
        }
        // SAFETY: `sim` is non-null and valid for shared read.
        let sim_ref = unsafe { &*sim };
        json_to_c_ptr!(&sim_ref.inner.state)
    })
}

/// Return a newly allocated JSON string of the simulator's `DeviceTelemetry`.
///
/// # Safety
/// `sim` must be `NULL` or a valid `BulbSim` pointer.
#[no_mangle]
pub unsafe extern "C" fn bulb_sim_telemetry_json(sim: *const BulbSim) -> *mut c_char {
    ffi_guard_ptr(|| {
        if sim.is_null() {
            return ptr::null_mut();
        }
        // SAFETY: `sim` is non-null and valid for shared read.
        let sim_ref = unsafe { &*sim };
        let telemetry = sim_ref.inner.telemetry();
        json_to_c_ptr!(&telemetry)
    })
}

/// Return a newly allocated JSON array string of the simulator's 8 `PresetSlot` entries.
///
/// # Safety
/// `sim` must be `NULL` or a valid `BulbSim` pointer.
#[no_mangle]
pub unsafe extern "C" fn bulb_sim_presets_json(sim: *const BulbSim) -> *mut c_char {
    ffi_guard_ptr(|| {
        if sim.is_null() {
            return ptr::null_mut();
        }
        // SAFETY: `sim` is non-null and valid for shared read.
        let sim_ref = unsafe { &*sim };
        json_to_c_ptr!(&sim_ref.inner.presets)
    })
}

/// Return a newly allocated JSON `BulbSnapshot` of the simulator, with times relative to `now_ms`.
///
/// # Safety
/// `sim` must be `NULL` or a valid `BulbSim` pointer.
#[no_mangle]
pub unsafe extern "C" fn bulb_sim_snapshot_json(sim: *const BulbSim, now_ms: u64) -> *mut c_char {
    // SAFETY: caller guarantees shared access for any non-null pointer.
    ffi_guard_ptr(|| match unsafe { sim.as_ref() } {
        Some(sim) => json_to_c_ptr!(&BulbSnapshot::new(
            &sim.inner,
            sim.inner.telemetry(),
            now_ms
        )),
        None => ptr::null_mut(),
    })
}

/// Execute a shared `bulb_core::text_cmd` line against the simulator.
///
/// Returns a newly allocated JSON `TextResult` (with `ok: false` and error `message` on
/// parse/input error), or `NULL` if `sim` is `NULL`.
///
/// # Safety
/// `sim` must be `NULL` or a valid `BulbSim` pointer.
/// `line` must be `NULL` or a valid NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn bulb_sim_exec_text_cmd(
    sim: *mut BulbSim,
    line: *const c_char,
) -> *mut c_char {
    ffi_guard_ptr(|| {
        if sim.is_null() {
            return ptr::null_mut();
        }
        // SAFETY: `sim` is non-null and exclusively accessed.
        let sim_ref = unsafe { &mut *sim };

        let line_str = match unsafe { cstr_to_str(line) } {
            Ok(s) => s,
            Err(_) => {
                let msg = if line.is_null() {
                    "null command line"
                } else {
                    "invalid UTF-8 command line"
                };
                let err_res = TextResult {
                    ok: false,
                    message: msg.to_string(),
                    gatt_hex: None,
                    state: sim_ref.inner.state,
                    telemetry: sim_ref.inner.telemetry(),
                    frame: sim_ref.inner.render_frame(),
                };
                return json_to_c_ptr!(&err_res);
            }
        };

        let result = match execute_text_on_sim(&mut sim_ref.inner, line_str) {
            Ok(r) => r,
            Err(message) => TextResult {
                ok: false,
                message,
                gatt_hex: None,
                state: sim_ref.inner.state,
                telemetry: sim_ref.inner.telemetry(),
                frame: sim_ref.inner.render_frame(),
            },
        };
        json_to_c_ptr!(&result)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bulb_core::{
        decode_command, decode_frame, DeviceTelemetry, LightMode, PatternParams, PresetSlot,
        PRESET_COUNT,
    };

    unsafe fn take_owned_c_string(ptr: *mut c_char) -> String {
        assert!(!ptr.is_null(), "expected non-null C string");
        let s = unsafe { CStr::from_ptr(ptr) }
            .to_str()
            .expect("valid UTF-8")
            .to_owned();
        unsafe { bulb_string_free(ptr) };
        s
    }

    #[test]
    fn encode_decode_error_codes_and_telemetry_roundtrip() {
        let cmd = Command::SetPower { on: true };
        let cmd_json = CString::new(serde_json::to_string(&cmd).unwrap()).unwrap();
        let mut gatt = [0u8; MAX_PACKET_LEN];

        // Buffer too small -> -3
        assert_eq!(
            unsafe { bulb_encode_command_json(cmd_json.as_ptr(), gatt.as_mut_ptr(), 1) },
            BULB_ERR_PROTOCOL
        );
        // Invalid JSON -> -2
        let bad_json = CString::new("{not json}").unwrap();
        assert_eq!(
            unsafe { bulb_encode_command_json(bad_json.as_ptr(), gatt.as_mut_ptr(), gatt.len()) },
            BULB_ERR_INVALID_JSON
        );
        // Invalid preset slot -> protocol error -3
        let bad_slot = CString::new(r#"{"cmd":"recall_preset","slot":99}"#).unwrap();
        assert_eq!(
            unsafe { bulb_encode_command_json(bad_slot.as_ptr(), gatt.as_mut_ptr(), gatt.len()) },
            BULB_ERR_PROTOCOL
        );

        let name = CString::new("Porch Left").unwrap();
        let sim = unsafe { bulb_sim_new(name.as_ptr()) };
        assert!(!sim.is_null());

        let mut state_raw = [0u8; MAX_PACKET_LEN];
        let mut tel_raw = [0u8; MAX_PACKET_LEN];
        let tel_len =
            unsafe { bulb_sim_read_telemetry_gatt(sim, tel_raw.as_mut_ptr(), tel_raw.len()) };
        assert_eq!(tel_len as usize, bulb_core::TELEMETRY_LEN);
        let decoded_tel_str = unsafe {
            take_owned_c_string(bulb_decode_telemetry_json(
                tel_raw.as_ptr(),
                tel_len as usize,
            ))
        };
        let decoded_tel: DeviceTelemetry = serde_json::from_str(&decoded_tel_str).unwrap();
        assert_eq!(decoded_tel.battery_mv, 4050);
        assert_eq!(decoded_tel.hw_rev, 1);

        // Buffer too small on read -> -3
        assert_eq!(
            unsafe { bulb_sim_read_state_gatt(sim, state_raw.as_mut_ptr(), 4) },
            BULB_ERR_PROTOCOL
        );
        assert_eq!(
            unsafe { bulb_sim_read_telemetry_gatt(sim, tel_raw.as_mut_ptr(), 4) },
            BULB_ERR_PROTOCOL
        );

        // Invalid raw state/telemetry payloads -> NULL
        let garbage = [0xFFu8, 0x00, 0x01];
        assert!(unsafe { bulb_decode_state_json(garbage.as_ptr(), garbage.len()) }.is_null());
        assert!(unsafe { bulb_decode_telemetry_json(garbage.as_ptr(), garbage.len()) }.is_null());

        unsafe { bulb_sim_free(sim) };
    }

    #[test]
    fn parse_text_cmd_to_gatt_covers_commands_toggle_and_non_commands() {
        let state = BulbState {
            power: true,
            ..BulbState::default()
        };
        let state_json = CString::new(serde_json::to_string(&state).unwrap()).unwrap();
        let mut buf = [0u8; MAX_PACKET_LEN];

        // Standard command with state context
        let line = CString::new("color warm").unwrap();
        let n = unsafe {
            bulb_parse_text_cmd_to_gatt(
                line.as_ptr(),
                state_json.as_ptr(),
                buf.as_mut_ptr(),
                buf.len(),
            )
        };
        assert_eq!(n, 6);
        assert_eq!(
            decode_command(&buf[..n as usize]).unwrap(),
            Command::SetSolidColor {
                color: Rgbw::WARM_WHITE
            }
        );

        // Toggle power respects state_json.power
        let toggle = CString::new("toggle").unwrap();
        let n = unsafe {
            bulb_parse_text_cmd_to_gatt(
                toggle.as_ptr(),
                state_json.as_ptr(),
                buf.as_mut_ptr(),
                buf.len(),
            )
        };
        assert!(n > 0);
        assert_eq!(
            decode_command(&buf[..n as usize]).unwrap(),
            Command::SetPower { on: false }
        );

        // NULL state_json falls back to default BulbState
        let n = unsafe {
            bulb_parse_text_cmd_to_gatt(line.as_ptr(), ptr::null(), buf.as_mut_ptr(), buf.len())
        };
        assert_eq!(n, 6);

        // Non-GATT queries return negative (-4)
        for non_cmd in [
            "status",
            "help",
            "frame",
            "patterns",
            "presets",
            "sim tick 1s",
            "ble on",
            "bogus_cmd",
        ] {
            let c = CString::new(non_cmd).unwrap();
            let rc = unsafe {
                bulb_parse_text_cmd_to_gatt(
                    c.as_ptr(),
                    state_json.as_ptr(),
                    buf.as_mut_ptr(),
                    buf.len(),
                )
            };
            assert_eq!(rc, BULB_ERR_NOT_A_COMMAND, "expected -4 for '{non_cmd}'");
        }

        // Bad state JSON returns -2
        let bad_state = CString::new("not-json").unwrap();
        assert_eq!(
            unsafe {
                bulb_parse_text_cmd_to_gatt(
                    line.as_ptr(),
                    bad_state.as_ptr(),
                    buf.as_mut_ptr(),
                    buf.len(),
                )
            },
            BULB_ERR_INVALID_JSON
        );

        // Too-small buffer returns -3
        assert_eq!(
            unsafe {
                bulb_parse_text_cmd_to_gatt(line.as_ptr(), state_json.as_ptr(), buf.as_mut_ptr(), 2)
            },
            BULB_ERR_PROTOCOL
        );
    }

    #[test]
    fn render_frame_and_color_utilities_match_bulb_core() {
        let state = BulbState {
            mode: LightMode::Builtin {
                pattern: BuiltinPattern::Fire,
                params: BuiltinPattern::Fire.default_params(),
            },
            ..BulbState::default()
        };
        let state_json = CString::new(serde_json::to_string(&state).unwrap()).unwrap();

        let mut raw = [0u8; FRAME_BYTES];
        let rc = unsafe {
            bulb_render_frame_json(state_json.as_ptr(), 1234, false, 255, raw.as_mut_ptr())
        };
        assert_eq!(rc, 36);
        let expected = PatternEngine::render_frame(&state, 1234, false, 255);
        assert_eq!(decode_frame(&raw).unwrap(), expected);

        // Identify flash mode
        let rc_id =
            unsafe { bulb_render_frame_json(state_json.as_ptr(), 0, true, 255, raw.as_mut_ptr()) };
        assert_eq!(rc_id, 36);
        let expected_id = PatternEngine::render_frame(&state, 0, true, 255);
        assert_eq!(decode_frame(&raw).unwrap(), expected_id);

        // Fade scale 0 -> all black
        let rc_zero = unsafe {
            bulb_render_frame_json(state_json.as_ptr(), 1234, false, 0, raw.as_mut_ptr())
        };
        assert_eq!(rc_zero, 36);
        assert_eq!(raw, [0u8; 36]);

        // RGBW -> sRGB preview
        let mut rgb = [0u8; 3];
        unsafe { bulb_rgbw_to_srgb_preview(24, 8, 0, 255, rgb.as_mut_ptr()) };
        let (er, eg, eb) = Rgbw::WARM_WHITE.to_srgb_preview();
        assert_eq!(rgb, [er, eg, eb]);

        // Kelvin -> RGBW
        let mut rgbw = [0u8; 4];
        unsafe { bulb_kelvin_to_rgbw(2700, rgbw.as_mut_ptr()) };
        let ek = Rgbw::from_kelvin(2700);
        assert_eq!(rgbw, [ek.r, ek.g, ek.b, ek.w]);

        // Palette swatches JSON
        let swatches_json = unsafe { take_owned_c_string(bulb_palette_swatches_json()) };
        let swatches: Vec<Rgbw> = serde_json::from_str(&swatches_json).unwrap();
        assert_eq!(swatches.len(), 18);
        assert_eq!(swatches.as_slice(), &PALETTE_SWATCHES);

        // Default pattern params for every valid pattern + invalid pattern ID
        for pat in BuiltinPattern::ALL {
            let params_json =
                unsafe { take_owned_c_string(bulb_default_pattern_params_json(pat.id())) };
            let params: PatternParams = serde_json::from_str(&params_json).unwrap();
            assert_eq!(params, pat.default_params());
        }
        assert!(bulb_default_pattern_params_json(99).is_null());
    }

    #[test]
    fn simulator_lifecycle_controls_and_text_commands() {
        let name = CString::new("Tree Top").unwrap();
        let sim = unsafe { bulb_sim_new(name.as_ptr()) };
        assert!(!sim.is_null());

        // Inspect initial state, telemetry, presets
        let st: BulbState =
            serde_json::from_str(&unsafe { take_owned_c_string(bulb_sim_state_json(sim)) })
                .unwrap();
        assert_eq!(st.name.as_str(), "Tree Top");
        assert!(st.power);

        let presets: Vec<PresetSlot> =
            serde_json::from_str(&unsafe { take_owned_c_string(bulb_sim_presets_json(sim)) })
                .unwrap();
        assert_eq!(presets.len(), PRESET_COUNT);
        assert!(presets[0].occupied);
        assert!(!presets[7].occupied);

        // Execute valid text command
        let cmd = CString::new("pattern fire speed=160 intensity=220").unwrap();
        let res_str = unsafe { take_owned_c_string(bulb_sim_exec_text_cmd(sim, cmd.as_ptr())) };
        let res: TextResult = serde_json::from_str(&res_str).unwrap();
        assert!(res.ok);
        assert!(res.gatt_hex.is_some());
        assert!(matches!(
            res.state.mode,
            LightMode::Builtin {
                pattern: BuiltinPattern::Fire,
                ..
            }
        ));

        // Execute invalid text command -> ok: false JSON (not NULL)
        let bad = CString::new("definitely_not_a_cmd").unwrap();
        let err_str = unsafe { take_owned_c_string(bulb_sim_exec_text_cmd(sim, bad.as_ptr())) };
        let err_res: TextResult = serde_json::from_str(&err_str).unwrap();
        assert!(!err_res.ok);
        assert!(err_res.message.contains("unknown command"));

        // Render frame directly from simulator & verify parity with bulb_render_frame_json
        let mut sim_frame = [0u8; 36];
        assert_eq!(
            unsafe { bulb_sim_render_frame(sim, 2500, sim_frame.as_mut_ptr()) },
            36
        );
        let state_json =
            CString::new(unsafe { take_owned_c_string(bulb_sim_state_json(sim)) }).unwrap();
        let mut direct_frame = [0u8; 36];
        assert_eq!(
            unsafe {
                bulb_render_frame_json(
                    state_json.as_ptr(),
                    2500,
                    false,
                    255,
                    direct_frame.as_mut_ptr(),
                )
            },
            36
        );
        assert_eq!(sim_frame, direct_frame);

        // Battery, charging, tick, and button press
        unsafe {
            bulb_sim_set_charging(sim, true);
            bulb_sim_set_battery_mv(sim, 3600);
            bulb_sim_tick(sim, 10_000);
        }
        let tel: DeviceTelemetry =
            serde_json::from_str(&unsafe { take_owned_c_string(bulb_sim_telemetry_json(sim)) })
                .unwrap();
        assert!(tel.charging);
        assert!(tel.battery_mv >= 3600);
        assert_eq!(tel.uptime_secs, 10);

        // Press button toggles power off, then back on
        unsafe { bulb_sim_press_button(sim) };
        let st_off: BulbState =
            serde_json::from_str(&unsafe { take_owned_c_string(bulb_sim_state_json(sim)) })
                .unwrap();
        assert!(!st_off.power);

        unsafe { bulb_sim_press_button(sim) };
        let st_on: BulbState =
            serde_json::from_str(&unsafe { take_owned_c_string(bulb_sim_state_json(sim)) })
                .unwrap();
        assert!(st_on.power);

        // Invalid GATT write -> -3
        let bad_gatt = [0x99u8, 0x01];
        assert_eq!(
            unsafe { bulb_sim_write_gatt(sim, bad_gatt.as_ptr(), bad_gatt.len()) },
            BULB_ERR_PROTOCOL
        );

        // Default name when NULL or empty passed to bulb_sim_new
        let sim_default = unsafe { bulb_sim_new(ptr::null()) };
        assert!(!sim_default.is_null());
        let st_def: BulbState =
            serde_json::from_str(&unsafe { take_owned_c_string(bulb_sim_state_json(sim_default)) })
                .unwrap();
        assert_eq!(st_def.name.as_str(), "Christmas Bulb");

        let empty_name = CString::new("   ").unwrap();
        let sim_empty = unsafe { bulb_sim_new(empty_name.as_ptr()) };
        let st_empty: BulbState =
            serde_json::from_str(&unsafe { take_owned_c_string(bulb_sim_state_json(sim_empty)) })
                .unwrap();
        assert_eq!(st_empty.name.as_str(), "Christmas Bulb");

        // Preset save/recall, sleep timer fade-out, and low-battery protection via text_cmd + tick
        let save_cmd = CString::new("preset save 8").unwrap();
        let save_res: TextResult = serde_json::from_str(&unsafe {
            take_owned_c_string(bulb_sim_exec_text_cmd(sim, save_cmd.as_ptr()))
        })
        .unwrap();
        assert!(save_res.ok);
        let presets_after: Vec<PresetSlot> =
            serde_json::from_str(&unsafe { take_owned_c_string(bulb_sim_presets_json(sim)) })
                .unwrap();
        assert!(presets_after[7].occupied);

        let sleep_cmd = CString::new("sleep timer 1m fade=10").unwrap();
        let sleep_res: TextResult = serde_json::from_str(&unsafe {
            take_owned_c_string(bulb_sim_exec_text_cmd(sim, sleep_cmd.as_ptr()))
        })
        .unwrap();
        assert!(sleep_res.ok);
        assert_eq!(sleep_res.telemetry.sleep_remaining_secs, 60);

        // Advance past countdown + fade-out -> deep sleep renders all black
        unsafe { bulb_sim_tick(sim, 75_000) };
        let sleeping_tel: DeviceTelemetry =
            serde_json::from_str(&unsafe { take_owned_c_string(bulb_sim_telemetry_json(sim)) })
                .unwrap();
        assert!(sleeping_tel.is_sleeping);
        let mut sleep_frame = [0xFFu8; 36];
        assert_eq!(
            unsafe { bulb_sim_render_frame(sim, 75_000, sleep_frame.as_mut_ptr()) },
            36
        );
        assert_eq!(sleep_frame, [0u8; 36]);

        // Button press wakes from sleep
        unsafe { bulb_sim_press_button(sim) };
        let awake_tel: DeviceTelemetry =
            serde_json::from_str(&unsafe { take_owned_c_string(bulb_sim_telemetry_json(sim)) })
                .unwrap();
        assert!(!awake_tel.is_sleeping);

        unsafe {
            bulb_sim_free(sim_empty);
            bulb_sim_free(sim_default);
            bulb_sim_free(sim);
        }
    }

    #[test]
    fn null_pointer_and_invalid_utf8_safety() {
        let mut buf = [0u8; MAX_PACKET_LEN];
        let mut frame = [0u8; 36];
        let mut rgb = [0u8; 3];
        let mut rgbw = [0u8; 4];
        let valid_cmd = CString::new(r#"{"cmd":"wake"}"#).unwrap();
        let valid_line = CString::new("on").unwrap();
        let invalid_utf8: [u8; 3] = [0xFF, 0xFE, 0x00];

        unsafe {
            // Freeing NULL is a no-op
            bulb_string_free(ptr::null_mut());
            bulb_sim_free(ptr::null_mut());

            // Codec null & invalid UTF-8 checks
            assert_eq!(
                bulb_encode_command_json(ptr::null(), buf.as_mut_ptr(), buf.len()),
                BULB_ERR_NULL_OR_UTF8
            );
            assert_eq!(
                bulb_encode_command_json(valid_cmd.as_ptr(), ptr::null_mut(), buf.len()),
                BULB_ERR_NULL_OR_UTF8
            );
            assert_eq!(
                bulb_encode_command_json(
                    invalid_utf8.as_ptr() as *const c_char,
                    buf.as_mut_ptr(),
                    buf.len()
                ),
                BULB_ERR_NULL_OR_UTF8
            );

            assert!(bulb_decode_state_json(ptr::null(), 10).is_null());
            assert!(bulb_decode_state_json(buf.as_ptr(), 0).is_null());
            assert!(bulb_decode_telemetry_json(ptr::null(), 10).is_null());
            assert!(bulb_decode_telemetry_json(buf.as_ptr(), 0).is_null());

            assert_eq!(
                bulb_parse_text_cmd_to_gatt(ptr::null(), ptr::null(), buf.as_mut_ptr(), buf.len()),
                BULB_ERR_NULL_OR_UTF8
            );
            assert_eq!(
                bulb_parse_text_cmd_to_gatt(
                    valid_line.as_ptr(),
                    ptr::null(),
                    ptr::null_mut(),
                    buf.len()
                ),
                BULB_ERR_NULL_OR_UTF8
            );
            assert_eq!(
                bulb_parse_text_cmd_to_gatt(
                    invalid_utf8.as_ptr() as *const c_char,
                    ptr::null(),
                    buf.as_mut_ptr(),
                    buf.len()
                ),
                BULB_ERR_NULL_OR_UTF8
            );

            // Renderer & color null checks
            assert_eq!(
                bulb_render_frame_json(ptr::null(), 0, false, 255, frame.as_mut_ptr()),
                BULB_ERR_NULL_OR_UTF8
            );
            assert_eq!(
                bulb_render_frame_json(valid_cmd.as_ptr(), 0, false, 255, ptr::null_mut()),
                BULB_ERR_NULL_OR_UTF8
            );
            assert_eq!(
                bulb_render_frame_json(
                    invalid_utf8.as_ptr() as *const c_char,
                    0,
                    false,
                    255,
                    frame.as_mut_ptr()
                ),
                BULB_ERR_NULL_OR_UTF8
            );
            assert_eq!(
                bulb_render_frame_json(valid_cmd.as_ptr(), 0, false, 255, frame.as_mut_ptr()),
                BULB_ERR_INVALID_JSON
            );
            bulb_rgbw_to_srgb_preview(1, 2, 3, 4, ptr::null_mut());
            bulb_kelvin_to_rgbw(3000, ptr::null_mut());
            let _ = (&mut rgb, &mut rgbw);

            // Simulator null checks
            assert_eq!(
                bulb_sim_write_gatt(ptr::null_mut(), buf.as_ptr(), 4),
                BULB_ERR_NULL_OR_UTF8
            );
            assert_eq!(
                bulb_sim_read_state_gatt(ptr::null(), buf.as_mut_ptr(), buf.len()),
                BULB_ERR_NULL_OR_UTF8
            );
            assert_eq!(
                bulb_sim_read_telemetry_gatt(ptr::null(), buf.as_mut_ptr(), buf.len()),
                BULB_ERR_NULL_OR_UTF8
            );
            assert_eq!(
                bulb_sim_render_frame(ptr::null(), 0, frame.as_mut_ptr()),
                BULB_ERR_NULL_OR_UTF8
            );
            bulb_sim_tick(ptr::null_mut(), 100);
            bulb_sim_set_battery_mv(ptr::null_mut(), 3700);
            bulb_sim_set_charging(ptr::null_mut(), true);
            bulb_sim_press_button(ptr::null_mut());
            assert!(bulb_sim_state_json(ptr::null()).is_null());
            assert!(bulb_sim_telemetry_json(ptr::null()).is_null());
            assert!(bulb_sim_presets_json(ptr::null()).is_null());
            assert!(bulb_sim_snapshot_json(ptr::null(), 0).is_null());
            assert!(bulb_snapshot_apply_json(ptr::null(), 0, buf.as_ptr(), 4).is_null());
            assert!(bulb_snapshot_apply_json(valid_cmd.as_ptr(), 0, ptr::null(), 4).is_null());
            assert!(bulb_sim_exec_text_cmd(ptr::null_mut(), valid_line.as_ptr()).is_null());

            // Non-null sim with NULL / invalid UTF-8 line returns ok=false JSON
            let sim = bulb_sim_new(ptr::null());
            assert_eq!(
                bulb_sim_write_gatt(sim, ptr::null(), 4),
                BULB_ERR_NULL_OR_UTF8
            );
            assert_eq!(
                bulb_sim_read_state_gatt(sim, ptr::null_mut(), 128),
                BULB_ERR_NULL_OR_UTF8
            );
            assert_eq!(
                bulb_sim_read_telemetry_gatt(sim, ptr::null_mut(), 128),
                BULB_ERR_NULL_OR_UTF8
            );
            assert_eq!(
                bulb_sim_render_frame(sim, 0, ptr::null_mut()),
                BULB_ERR_NULL_OR_UTF8
            );

            let null_line_json = take_owned_c_string(bulb_sim_exec_text_cmd(sim, ptr::null()));
            let null_line_res: TextResult = serde_json::from_str(&null_line_json).unwrap();
            assert!(!null_line_res.ok);

            let bad_utf8_json = take_owned_c_string(bulb_sim_exec_text_cmd(
                sim,
                invalid_utf8.as_ptr() as *const c_char,
            ));
            let bad_utf8_res: TextResult = serde_json::from_str(&bad_utf8_json).unwrap();
            assert!(!bad_utf8_res.ok);

            bulb_sim_free(sim);
        }
    }

    #[test]
    fn all_command_variants_roundtrip_over_json_and_gatt() {
        use bulb_core::{
            BulbName, CustomPattern, CustomStop, DailySchedule, PaintMotion, SleepConfig,
            TransitionMode, MAX_CUSTOM_STOPS,
        };

        let mut stops = [CustomStop::default(); MAX_CUSTOM_STOPS];
        stops[0] = CustomStop {
            color: Rgbw::new(255, 0, 0, 10),
            duration_ds: 10,
        };
        stops[1] = CustomStop {
            color: Rgbw::new(0, 255, 40, 0),
            duration_ds: 15,
        };

        let commands = [
            Command::SetPower { on: false },
            Command::SetPower { on: true },
            Command::SetBrightness { brightness: 175 },
            Command::SetSolidColor {
                color: Rgbw::new(12, 34, 56, 200),
            },
            Command::SetBuiltinPattern {
                pattern: BuiltinPattern::Christmas,
                params: BuiltinPattern::Christmas.default_params(),
            },
            Command::SetCustomPattern {
                custom: CustomPattern::Sequence {
                    stops,
                    len: 2,
                    transition: TransitionMode::Ripple,
                    speed: 140,
                },
            },
            Command::SetCustomPattern {
                custom: CustomPattern::Paint3x3 {
                    leds: [Rgbw::new(30, 80, 140, 20); LED_COUNT],
                    motion: PaintMotion::Rotate,
                    speed: 150,
                },
            },
            Command::SetSleepConfig {
                sleep: SleepConfig {
                    timer_mins: 45,
                    fade_out_secs: 20,
                    schedule: DailySchedule {
                        enabled: true,
                        on_minute: 18 * 60,
                        off_minute: 23 * 60,
                    },
                    low_battery_mv: 3250,
                    wake_on_button: true,
                    ble_wake_interval_secs: 30,
                },
            },
            Command::SleepNow { fade_out_secs: 10 },
            Command::Wake,
            Command::SyncClock {
                local_minute_of_day: 1100,
                unix_secs: 1_766_174_400,
            },
            Command::SetName {
                name: BulbName::from_str_trunc("Mantel Center"),
            },
            Command::SavePreset { slot: 6 },
            Command::RecallPreset { slot: 2 },
            Command::Identify,
            Command::SetPowerLimit { limit_ma: 400 },
            Command::SetBatteryCapacity { capacity_mah: 6000 },
            Command::RequestState,
        ];

        let sim = unsafe { bulb_sim_new(ptr::null()) };
        let mut gatt = [0u8; MAX_PACKET_LEN];
        let mut state_raw = [0u8; MAX_PACKET_LEN];

        for cmd in commands {
            let json = CString::new(serde_json::to_string(&cmd).unwrap()).unwrap();
            let n =
                unsafe { bulb_encode_command_json(json.as_ptr(), gatt.as_mut_ptr(), gatt.len()) };
            assert!(n > 0, "failed to encode {cmd:?}");
            assert_eq!(decode_command(&gatt[..n as usize]).unwrap(), cmd);
            assert_eq!(
                unsafe { bulb_sim_write_gatt(sim, gatt.as_ptr(), n as usize) },
                0
            );

            let sn =
                unsafe { bulb_sim_read_state_gatt(sim, state_raw.as_mut_ptr(), state_raw.len()) };
            assert!(sn > 0);
            let decoded: BulbState = serde_json::from_str(&unsafe {
                take_owned_c_string(bulb_decode_state_json(state_raw.as_ptr(), sn as usize))
            })
            .unwrap();
            let direct: BulbState =
                serde_json::from_str(&unsafe { take_owned_c_string(bulb_sim_state_json(sim)) })
                    .unwrap();
            assert_eq!(decoded, direct);
        }

        unsafe { bulb_sim_free(sim) };
    }
}
