//! USB Serial/JTAG console (`no_std`).
//!
//! Runs identically on:
//! - ESP32-C3 USB Serial/JTAG (`IO18`/`IO19`)
//! - Virtual Rev A Board simulator (`bulb-fw-sim`)
//! - USB test runner (`bulb-fw-test usb`)
//!
//! Supports:
//! - `hw ...` hardware direct peripheral diagnostics
//! - `diag ...` machine-readable self-checks and bench automation
//! - All shared `bulb_core::text_cmd` commands (when `alloc` is enabled)

use bulb_core::hardware::{pins, MAX_POWER_LIMIT_MA};
use bulb_core::{estimate_led_current_ma, index_to_designator, index_to_xy, Rgbw, LED_COUNT};

use crate::hal::{BoardHal, FW_VERSION_MAJOR, FW_VERSION_MINOR, FW_VERSION_PATCH, HW_REV_A};
use crate::power::BoostOverride;
use crate::runtime::{FirmwareApp, TestLedMode};
use crate::update;

/// Fixed-capacity line buffer for incoming USB Serial/JTAG characters (no_std, zero alloc).
pub struct LineBuffer<const N: usize = 256> {
    buf: [u8; N],
    len: usize,
    overflowed: bool,
}

impl<const N: usize> Default for LineBuffer<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> LineBuffer<N> {
    pub const fn new() -> Self {
        Self {
            buf: [0; N],
            len: 0,
            overflowed: false,
        }
    }

    /// Feed a single byte; returns `Some(line)` once `\n` or `\r` completes a non-empty line.
    pub fn push_byte(&mut self, byte: u8) -> Option<&str> {
        match byte {
            b'\r' | b'\n' => {
                let len = self.len;
                let overflowed = self.overflowed;
                self.len = 0;
                self.overflowed = false;
                if overflowed || len == 0 {
                    return None;
                }
                core::str::from_utf8(&self.buf[..len]).ok()
            }
            0x08 | 0x7F => {
                // Backspace / DEL removes a whole UTF-8 character.
                if let Ok(line) = core::str::from_utf8(&self.buf[..self.len]) {
                    self.len = line.floor_char_boundary(self.len.saturating_sub(1));
                }
                None
            }
            b if !b.is_ascii_control() || b == b'\t' => {
                if self.len < N {
                    self.buf[self.len] = b;
                    self.len += 1;
                } else {
                    self.overflowed = true;
                }
                None
            }
            _ => None,
        }
    }
}

/// Response buffer of the serial consoles. The longest response is `help`.
pub const CONSOLE_RESPONSE_BYTES: usize = 3072;

/// Fixed-capacity text response writer (`no_std`, zero heap allocation).
pub struct FixedResponse<const N: usize = 1024> {
    buf: [u8; N],
    len: usize,
    truncated: bool,
}

impl<const N: usize> Default for FixedResponse<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> FixedResponse<N> {
    pub const fn new() -> Self {
        Self {
            buf: [0; N],
            len: 0,
            truncated: false,
        }
    }

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }

    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    pub fn clear(&mut self) {
        self.len = 0;
        self.truncated = false;
    }
}

impl<const N: usize> core::fmt::Write for FixedResponse<N> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        // Cut between characters, or `as_str` would reject the whole response. Once it is cut,
        // later text must not follow the gap.
        let avail = if self.truncated { 0 } else { N - self.len };
        let copy = s.floor_char_boundary(avail);
        self.truncated |= copy < s.len();
        self.buf[self.len..self.len + copy].copy_from_slice(&s.as_bytes()[..copy]);
        self.len += copy;
        Ok(())
    }
}

/// Writes a build ID in hex, or `none`.
struct BuildId<'a>(Option<&'a [u8; 32]>);

impl core::fmt::Display for BuildId<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 {
            Some(id) => id.iter().try_for_each(|byte| write!(f, "{byte:02x}")),
            None => f.write_str("none"),
        }
    }
}

/// Execute one console line against `app`, writing the response into `out`.
/// Returns `true` if the command succeeded, `false` on syntax or runtime error.
pub fn execute_console_line<H: BoardHal, W: core::fmt::Write>(
    app: &mut FirmwareApp<H>,
    line: &str,
    now_ms: u64,
    out: &mut W,
) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return true;
    }

    let mut parts = trimmed.split_whitespace();
    let head = parts.next().unwrap_or("");

    if head.eq_ignore_ascii_case("hw") {
        return handle_hw_cmd(app, parts, now_ms, out);
    }
    if head.eq_ignore_ascii_case("diag") {
        return handle_diag_cmd(app, parts, now_ms, out);
    }
    if head.eq_ignore_ascii_case("reboot") {
        if parts.next().is_some() {
            let _ = writeln!(out, "ERR usage: reboot");
            return false;
        }
        return match app.schedule_reboot() {
            Ok(()) => {
                let _ = writeln!(out, "OK rebooting");
                true
            }
            Err(e) => {
                let _ = writeln!(out, "ERR flash_flush={e:?}");
                false
            }
        };
    }
    if head.eq_ignore_ascii_case("owner") {
        return update::console::owner(app, parts, out);
    }
    if head.eq_ignore_ascii_case("update") {
        return update::console::update(app, parts, now_ms, out);
    }
    if head.eq_ignore_ascii_case("fwhelp") {
        write_hw_help(out);
        return true;
    }

    #[cfg(feature = "alloc")]
    {
        handle_shared_text_cmd(app, trimmed, now_ms, out)
    }

    #[cfg(not(feature = "alloc"))]
    {
        let _ = writeln!(
            out,
            "ERR unknown command '{head}' (enable 'alloc' for bulb text_cmd; try 'hw help' or 'diag selfcheck')"
        );
        false
    }
}

fn write_hw_help<W: core::fmt::Write>(out: &mut W) {
    let _ = writeln!(out, "Firmware Check Commands:");
    let _ = writeln!(
        out,
        "  hw info                         - Firmware build, HW rev, boot count, reset reason, pinout"
    );
    let _ = writeln!(
        out,
        "  hw pins                         - Live IO4/IO6/IO7/IO9 pin and rail snapshot"
    );
    let _ = writeln!(
        out,
        "  hw boost <on|off|auto>          - Override TPS61023 5V boost enable (IO6)"
    );
    let _ = writeln!(out, "  hw adc [cal <permille>]         - Read IO4 VBATT_ADC or set calibration trim (850..1150)");
    let _ = writeln!(
        out,
        "  hw batt                         - Battery level, runtime and learned pack values"
    );
    let _ = writeln!(
        out,
        "  hw led <off|red|green|blue|white|walk|serpentine|resume|raw idx r g b w>"
    );
    let _ = writeln!(
        out,
        "  hw button                       - Live SW1 (IO9) state & press count"
    );
    let _ = writeln!(out, "  hw flash <info|save|verify|erase|factory-reset>");
    let _ = writeln!(
        out,
        "  hw ble                          - BLE advertising/connection/GATT counters"
    );
    let _ = writeln!(out, "  hw sleep <status|light [s]|deep [s]>");
    let _ = writeln!(
        out,
        "  hw perf                         - Heap and stack use, frame times since the last call"
    );
    let _ = writeln!(
        out,
        "  hw crash [clear]                - What stopped the firmware last time, or forget it"
    );
    let _ = writeln!(
        out,
        "  diag selfcheck                   - Machine-readable JSON firmware/HW self-check"
    );
    let _ = writeln!(out, "  diag state                       - Machine-readable JSON state + telemetry + pin snapshot");
    let _ = writeln!(
        out,
        "  owner [claim <key> [replace]|release] - Who may update this bulb over Bluetooth"
    );
    let _ = writeln!(
        out,
        "  update [hex]                    - Firmware update status, or one update message"
    );
    let _ = writeln!(
        out,
        "  reboot                          - Flush flash cleanly and reset ESP32-C3"
    );
    let _ = writeln!(
        out,
        "  help / status / color / pattern / ... - Shared bulb_core::text_cmd grammar"
    );
}

fn handle_hw_cmd<'a, H: BoardHal, W: core::fmt::Write>(
    app: &mut FirmwareApp<H>,
    mut parts: impl Iterator<Item = &'a str>,
    now_ms: u64,
    out: &mut W,
) -> bool {
    let sub = parts.next().unwrap_or("help");
    if sub.eq_ignore_ascii_case("help") {
        write_hw_help(out);
        return true;
    }

    if sub.eq_ignore_ascii_case("info") {
        let t = app.telemetry();
        let _ = writeln!(
            out,
            "OK fw={}.{}.{} build_id={} hw_rev={} chip=ESP32-C3-MINI-1-N4 boot_count={} reset={} clean_prev={} uptime_s={}",
            FW_VERSION_MAJOR,
            FW_VERSION_MINOR,
            FW_VERSION_PATCH,
            BuildId(app.hal().build_id()),
            HW_REV_A,
            app.boot_count(),
            app.reset_reason().as_str(),
            app.clean_prev_shutdown(),
            t.uptime_secs
        );
        let _ = writeln!(
            out,
            "PINS vbatt_adc=IO{} boost_en=IO{} led_data=IO{} button_sw1=IO{} usb_dm=IO{} usb_dp=IO{}",
            pins::VBATT_ADC,
            pins::BOOST_EN,
            pins::LED_DATA,
            pins::BUTTON_SW1,
            pins::USB_DM,
            pins::USB_DP
        );
        return true;
    }

    if sub.eq_ignore_ascii_case("pins") {
        let batt = app.battery_reading();
        let _ = writeln!(
            out,
            "OK IO4_adc_mv={} vbatt_mv={} IO6_boost_en={} rail={:?} IO7_frames={} IO9_sw1_pressed={} usb={}",
            batt.last_adc_mv,
            batt.battery_mv,
            u8::from(app.boost_enabled()),
            app.boost_rail_state(),
            app.frames_transmitted(),
            u8::from(app.is_button_pressed_raw()),
            u8::from(app.is_usb_connected())
        );
        return true;
    }

    if sub.eq_ignore_ascii_case("boost") {
        match parts.next() {
            Some(s) if s.eq_ignore_ascii_case("on") => {
                app.set_boost_override(BoostOverride::ForceOn);
                app.step(now_ms);
                let _ = writeln!(
                    out,
                    "OK boost=force_on io6={} rail={:?}",
                    u8::from(app.boost_enabled()),
                    app.boost_rail_state()
                );
                true
            }
            Some(s) if s.eq_ignore_ascii_case("off") => {
                app.set_boost_override(BoostOverride::ForceOff);
                app.step(now_ms);
                let _ = writeln!(
                    out,
                    "OK boost=force_off io6={} rail={:?}",
                    u8::from(app.boost_enabled()),
                    app.boost_rail_state()
                );
                true
            }
            Some(s) if s.eq_ignore_ascii_case("auto") => {
                app.set_boost_override(BoostOverride::Auto);
                app.step(now_ms);
                let _ = writeln!(
                    out,
                    "OK boost=auto io6={} rail={:?}",
                    u8::from(app.boost_enabled()),
                    app.boost_rail_state()
                );
                true
            }
            _ => {
                let _ = writeln!(
                    out,
                    "OK boost_override={:?} io6={} rail={:?}",
                    app.boost_override(),
                    u8::from(app.boost_enabled()),
                    app.boost_rail_state()
                );
                true
            }
        }
    } else if sub.eq_ignore_ascii_case("adc") {
        if let Some(arg) = parts.next() {
            if arg.eq_ignore_ascii_case("cal") {
                if let Some(val_str) = parts.next() {
                    if let Ok(permille) = val_str.parse::<u16>() {
                        if (850..=1150).contains(&permille) {
                            app.set_adc_gain_permille(permille, now_ms);
                            let _ = writeln!(out, "OK adc_gain_permille={permille}");
                            return true;
                        }
                    }
                }
                let _ = writeln!(out, "ERR usage: hw adc cal <850..1150>");
                return false;
            }
        }
        let reading = app.sample_adc_now(now_ms);
        if !reading.last_sample_ok {
            let _ = writeln!(out, "ERR adc_read_failed errs={}", app.adc_errors());
            return false;
        }
        let _ = writeln!(
            out,
            "OK adc_mv={} batt_mv={} pct={} charging={} low_cutoff={} gain_permille={} samples={}",
            reading.last_adc_mv,
            reading.battery_mv,
            reading.battery_pct,
            reading.charging_detected,
            reading.low_battery_cutoff,
            app.adc_gain_permille(),
            reading.sample_count
        );
        true
    } else if sub.eq_ignore_ascii_case("batt") {
        let reading = app.battery_reading();
        let gauge = app.fuel_gauge();
        let _ = writeln!(
            out,
            "OK pct={} runtime_min={} full_min={} usb_power={} charge_ma={} pack_mohm={} capacity_mah={} rated_mah={}",
            reading.battery_pct,
            app.telemetry().estimated_runtime_mins,
            gauge.full_in_mins().map_or(-1, i32::from),
            reading.charging_detected,
            gauge.reported_charge_ma().map_or(-1, i32::from),
            gauge.resistance_mohm(),
            gauge.learned_capacity_mah(),
            app.state().battery_capacity_mah
        );
        true
    } else if sub.eq_ignore_ascii_case("led") {
        handle_hw_led(app, parts, now_ms, out)
    } else if sub.eq_ignore_ascii_case("button") {
        let _ = writeln!(
            out,
            "OK raw_pressed={} debounced_pressed={} press_count={}",
            app.is_button_pressed_raw(),
            app.is_button_pressed_debounced(),
            app.button_press_count()
        );
        true
    } else if sub.eq_ignore_ascii_case("flash") {
        handle_hw_flash(app, parts, now_ms, out)
    } else if sub.eq_ignore_ascii_case("ble") {
        let s = app.ble_stats();
        let _ = writeln!(
            out,
            "OK name=\"{}\" connected={} adv={} cmds={} cmd_errs={} state_ntf={} telem_ntf={} frame_ntf={} last_op={:?}",
            app.state().name.as_str(),
            s.connected,
            s.advertising,
            s.commands_received,
            s.command_errors,
            s.state_notifications,
            s.telemetry_notifications,
            s.frame_notifications,
            s.last_command
        );
        true
    } else if sub.eq_ignore_ascii_case("sleep") {
        handle_hw_sleep(app, parts, now_ms, out)
    } else if sub.eq_ignore_ascii_case("perf") {
        let timing = app.take_frame_timing();
        let _ = write!(
            out,
            "OK frames={} frame_avg_us={} frame_max_us={}",
            timing.frames,
            timing.average_us(),
            timing.max_us
        );
        if let Some(memory) = app.hal().memory_stats() {
            let _ = write!(
                out,
                " heap_used={} heap_peak={} heap_size={} stack_peak={} stack_size={}",
                memory.heap_used,
                memory.heap_peak,
                memory.heap_size,
                memory.stack_peak,
                memory.stack_size
            );
        }
        let _ = writeln!(out);
        true
    } else if sub.eq_ignore_ascii_case("crash") {
        handle_hw_crash(app, parts, out)
    } else {
        let _ = writeln!(out, "ERR unknown hw subcommand '{sub}' (try 'hw help')");
        false
    }
}

fn handle_hw_led<'a, H: BoardHal, W: core::fmt::Write>(
    app: &mut FirmwareApp<H>,
    mut parts: impl Iterator<Item = &'a str>,
    now_ms: u64,
    out: &mut W,
) -> bool {
    let mode = parts.next().unwrap_or("status");
    let parsed = if mode.eq_ignore_ascii_case("status") {
        let frame = app.last_rendered_frame();
        let ma = estimate_led_current_ma(&frame);
        let _ = writeln!(
            out,
            "OK override={:?} frames_tx={} tx_errs={} est_5v_ma={} cap_ma={}",
            app.test_led_override(),
            app.frames_transmitted(),
            app.led_tx_errors(),
            ma,
            app.state().power_limit_ma
        );
        return true;
    } else if mode.eq_ignore_ascii_case("resume") {
        app.set_test_led_override(None);
        let _ = writeln!(out, "OK led_override=none");
        return true;
    } else if mode.eq_ignore_ascii_case("off") {
        TestLedMode::All(Rgbw::BLACK)
    } else if mode.eq_ignore_ascii_case("red") {
        TestLedMode::All(Rgbw::new(160, 0, 0, 0))
    } else if mode.eq_ignore_ascii_case("green") {
        TestLedMode::All(Rgbw::new(0, 160, 0, 0))
    } else if mode.eq_ignore_ascii_case("blue") {
        TestLedMode::All(Rgbw::new(0, 0, 160, 0))
    } else if mode.eq_ignore_ascii_case("white") {
        TestLedMode::All(Rgbw::new(0, 0, 0, 160))
    } else if mode.eq_ignore_ascii_case("walk") || mode.eq_ignore_ascii_case("serpentine") {
        TestLedMode::SerpentineWalk { started_ms: now_ms }
    } else if mode.eq_ignore_ascii_case("raw") {
        let idx = parts.next().and_then(|s| s.parse::<usize>().ok());
        let r = parts.next().and_then(|s| s.parse::<u8>().ok());
        let g = parts.next().and_then(|s| s.parse::<u8>().ok());
        let b = parts.next().and_then(|s| s.parse::<u8>().ok());
        let w = parts.next().and_then(|s| s.parse::<u8>().ok()).unwrap_or(0);
        match (idx, r, g, b) {
            (Some(i), Some(r), Some(g), Some(b)) if i < LED_COUNT => {
                let des = index_to_designator(i).unwrap_or("?");
                let (x, y) = index_to_xy(i).unwrap_or((0, 0));
                let _ = writeln!(
                    out,
                    "OK led_raw idx={i} ({des} @{x},{y}) rgbw=({r},{g},{b},{w})"
                );
                app.set_test_led_override(Some(TestLedMode::Single {
                    index: i,
                    color: Rgbw::new(r, g, b, w),
                }));
                return true;
            }
            _ => {
                let _ = writeln!(out, "ERR usage: hw led raw <0..8> <r> <g> <b> [w]");
                return false;
            }
        }
    } else {
        let _ = writeln!(
            out,
            "ERR usage: hw led <status|off|red|green|blue|white|walk|serpentine|resume|raw idx r g b [w]>"
        );
        return false;
    };

    app.set_test_led_override(Some(parsed));
    let _ = writeln!(out, "OK led_override={parsed:?}");
    true
}

fn handle_hw_flash<'a, H: BoardHal, W: core::fmt::Write>(
    app: &mut FirmwareApp<H>,
    mut parts: impl Iterator<Item = &'a str>,
    now_ms: u64,
    out: &mut W,
) -> bool {
    let sub = parts.next().unwrap_or("info");
    if parts.next().is_some() {
        let _ = writeln!(out, "ERR unexpected argument after hw flash {sub}");
        return false;
    }
    if sub.eq_ignore_ascii_case("info") {
        let st = app.storage_stats();
        let _ = writeln!(
            out,
            "OK sector={} next_slot={} seq={} valid={} corrupt={} commits={} erases={} dirty={} scan_ok={} errs={}",
            st.active_sector,
            st.next_slot,
            st.sequence,
            st.valid_records_found,
            st.corrupt_records_found,
            st.commits_this_boot,
            st.erases_this_boot,
            st.dirty,
            st.scan_ok,
            app.flash_errors()
        );
        true
    } else if sub.eq_ignore_ascii_case("save") {
        match app.flush_storage_now(true) {
            Ok(seq) => {
                let _ = writeln!(out, "OK flash_saved seq={seq}");
                true
            }
            Err(e) => {
                let _ = writeln!(out, "ERR flash_save={e:?}");
                false
            }
        }
    } else if sub.eq_ignore_ascii_case("verify") {
        match app.verify_storage_roundtrip() {
            Ok(seq) => {
                let _ = writeln!(out, "OK flash_verify seq={seq}");
                true
            }
            Err(e) => {
                let _ = writeln!(out, "ERR flash_verify={e:?}");
                false
            }
        }
    } else if sub.eq_ignore_ascii_case("erase") {
        match app.erase_storage_all() {
            Ok(()) => {
                let _ = writeln!(out, "OK flash_erased");
                true
            }
            Err(e) => {
                let _ = writeln!(out, "ERR flash_erase={e:?}");
                false
            }
        }
    } else if sub.eq_ignore_ascii_case("factory-reset") {
        match app.factory_reset(now_ms) {
            Ok(seq) => {
                let _ = writeln!(out, "OK factory_reset seq={seq}");
                true
            }
            Err(e) => {
                let _ = writeln!(out, "ERR factory_reset={e:?}");
                false
            }
        }
    } else {
        let _ = writeln!(
            out,
            "ERR usage: hw flash <info|save|verify|erase|factory-reset>"
        );
        false
    }
}

fn handle_hw_sleep<'a, H: BoardHal, W: core::fmt::Write>(
    app: &mut FirmwareApp<H>,
    mut parts: impl Iterator<Item = &'a str>,
    now_ms: u64,
    out: &mut W,
) -> bool {
    let sub = parts.next().unwrap_or("status");
    if sub.eq_ignore_ascii_case("status") {
        let mode = app.planned_sleep_mode();
        let (light_sleeps, light_sleep_ms) = app.light_sleep_stats();
        let _ = writeln!(
            out,
            "OK is_sleeping={} planned={:?} wake_on_btn={} ble_wake_s={} low_batt_mv={} light_sleeps={} asleep_s={}",
            app.is_sleeping(),
            mode,
            app.state().sleep.wake_on_button,
            app.state().sleep.ble_wake_interval_secs,
            app.state().sleep.low_battery_mv,
            light_sleeps,
            light_sleep_ms / 1000
        );
        true
    } else if sub.eq_ignore_ascii_case("light") {
        let secs = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(60)
            .clamp(1, 86_400);
        app.test_light_sleep(secs * 1000, now_ms);
        let _ = writeln!(out, "OK sleep_scheduled=light ignore_usb_s={secs}");
        true
    } else if sub.eq_ignore_ascii_case("deep") {
        let secs = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(5)
            .clamp(1, 86_400);
        app.test_deep_sleep(secs * 1000, now_ms);
        let _ = writeln!(out, "OK sleep_scheduled=deep wake_s={secs}");
        true
    } else {
        let _ = writeln!(out, "ERR usage: hw sleep <status|light [secs]|deep [secs]>");
        false
    }
}

fn handle_hw_crash<'a, H: BoardHal, W: core::fmt::Write>(
    app: &mut FirmwareApp<H>,
    mut parts: impl Iterator<Item = &'a str>,
    out: &mut W,
) -> bool {
    match parts.next() {
        None => {
            let _ = match app.last_crash() {
                Some(crash) => writeln!(out, "OK {crash}"),
                None => writeln!(out, "OK crash=none"),
            };
            true
        }
        Some(arg) if arg.eq_ignore_ascii_case("clear") => match app.clear_last_crash() {
            Ok(()) => {
                let _ = writeln!(out, "OK crash_cleared");
                true
            }
            Err(e) => {
                let _ = writeln!(out, "ERR crash_clear={e:?}");
                false
            }
        },
        Some(_) => {
            let _ = writeln!(out, "ERR usage: hw crash [clear]");
            false
        }
    }
}

fn handle_diag_cmd<'a, H: BoardHal, W: core::fmt::Write>(
    app: &mut FirmwareApp<H>,
    mut parts: impl Iterator<Item = &'a str>,
    now_ms: u64,
    out: &mut W,
) -> bool {
    let sub = parts.next().unwrap_or("selfcheck");
    if sub.eq_ignore_ascii_case("selfcheck") {
        let report = app.run_selfcheck(now_ms);
        let _ = writeln!(
            out,
            "DIAG_JSON {{\"kind\":\"selfcheck\",\"pass\":{},\"fw\":\"{}.{}.{}\",\"build_id\":\"{}\",\"hw_rev\":{},\"boot_count\":{},\"reset\":\"{}\",\"adc_mv\":{},\"battery_mv\":{},\"adc_plausible\":{},\"led_encoder_ok\":{},\"protocol_ok\":{},\"power_limit_ok\":{},\"storage_ok\":{},\"adv_packet_ok\":{},\"tx_errs\":{},\"adc_errs\":{},\"flash_errs\":{},\"last_crash\":\"{}\"}}",
            report.all_passed(),
            FW_VERSION_MAJOR,
            FW_VERSION_MINOR,
            FW_VERSION_PATCH,
            BuildId(app.hal().build_id()),
            HW_REV_A,
            app.boot_count(),
            app.reset_reason().as_str(),
            report.adc_mv,
            report.battery_mv,
            report.adc_plausible,
            report.led_encoder_ok,
            report.protocol_ok,
            report.power_limit_ok,
            report.storage_ok,
            report.adv_packet_ok,
            app.led_tx_errors(),
            app.adc_errors(),
            app.flash_errors(),
            app.last_crash()
                .map_or("none", |crash| crash.kind.as_str()),
        );
        report.all_passed()
    } else if sub.eq_ignore_ascii_case("state") {
        let t = app.telemetry();
        let st = app.storage_stats();
        let ble = app.ble_stats();
        let frame = app.last_rendered_frame();
        let led_5v_ma = estimate_led_current_ma(&frame);
        let clock_ms = app.clock_ms_of_day();
        let clock_ms: &dyn core::fmt::Display = match &clock_ms {
            Some(ms) => ms,
            None => &"null",
        };
        let _ = writeln!(
            out,
            "DIAG_JSON {{\"kind\":\"state\",\"power\":{},\"brightness\":{},\"sleeping\":{},\"boost_en\":{},\"battery_mv\":{},\"battery_pct\":{},\"charging\":{},\"led_5v_ma\":{},\"power_limit_ma\":{},\"max_power_limit_ma\":{},\"uptime_s\":{},\"boot_count\":{},\"flash_seq\":{},\"ble_connected\":{},\"ble_cmds\":{},\"frames_tx\":{},\"button_presses\":{},\"clock_ms\":{}}}",
            app.state().power,
            app.state().brightness,
            t.is_sleeping,
            app.boost_enabled(),
            t.battery_mv,
            t.battery_pct,
            t.charging,
            led_5v_ma,
            app.state().power_limit_ma,
            MAX_POWER_LIMIT_MA,
            t.uptime_secs,
            app.boot_count(),
            st.sequence,
            ble.connected,
            ble.commands_received,
            app.frames_transmitted(),
            app.button_press_count(),
            clock_ms,
        );
        true
    } else {
        let _ = writeln!(out, "ERR usage: diag <selfcheck|state>");
        false
    }
}

#[cfg(feature = "alloc")]
fn handle_shared_text_cmd<H: BoardHal, W: core::fmt::Write>(
    app: &mut FirmwareApp<H>,
    line: &str,
    now_ms: u64,
    out: &mut W,
) -> bool {
    use bulb_core::text_cmd::{
        bytes_to_hex, format_frame_grid, format_mode_brief, format_status, parse_device_command,
        TextAction, HELP_TEXT,
    };
    use bulb_core::{encode_command, BuiltinPattern, Command, MAX_PACKET_LEN};

    let current = *app.state();
    let action = match parse_device_command(line, &current) {
        Ok(a) => a,
        Err(err) => {
            let _ = writeln!(out, "ERR {err}");
            return false;
        }
    };

    match action {
        TextAction::Help => {
            let _ = writeln!(out, "{HELP_TEXT}");
            write_hw_help(out);
            true
        }
        TextAction::Status => {
            let _ = writeln!(out, "{}", format_status(app.state(), &app.telemetry()));
            true
        }
        TextAction::Frame => {
            let frame = app.last_rendered_frame();
            let _ = writeln!(out, "{}", format_frame_grid(&frame));
            true
        }
        TextAction::Patterns => {
            let _ = write!(out, "patterns:");
            for (i, p) in BuiltinPattern::ALL.iter().enumerate() {
                if i > 0 {
                    let _ = write!(out, ",");
                }
                let _ = write!(out, " {}", p.slug());
            }
            let _ = writeln!(out);
            true
        }
        TextAction::Presets => {
            for (i, slot) in app.presets().iter().enumerate() {
                let mark = if app.state().active_preset == Some(i as u8) {
                    '*'
                } else {
                    ' '
                };
                if slot.occupied {
                    let _ = writeln!(
                        out,
                        "{mark} [{}] bri={} mode={}",
                        i + 1,
                        slot.brightness,
                        format_mode_brief(&slot.mode)
                    );
                } else {
                    let _ = writeln!(out, "{mark} [{}] (empty)", i + 1);
                }
            }
            true
        }
        TextAction::TogglePower => {
            let next = !app.state().power;
            app.apply_command(Command::SetPower { on: next }, now_ms);
            let _ = writeln!(out, "OK power={}", if next { "ON" } else { "OFF" });
            true
        }
        TextAction::Command(cmd) => {
            app.apply_command(cmd, now_ms);
            let _ = writeln!(out, "{}", format_status(app.state(), &app.telemetry()));
            true
        }
        TextAction::BleInspect(cmd) => {
            let mut buf = [0u8; MAX_PACKET_LEN];
            match encode_command(&cmd, &mut buf) {
                Ok(n) => {
                    let _ = writeln!(out, "gatt ({n} bytes): {}", bytes_to_hex(&buf[..n]));
                    true
                }
                Err(e) => {
                    let _ = writeln!(out, "ERR {e}");
                    false
                }
            }
        }
        TextAction::SimTickMs(_)
        | TextAction::SimBatteryMv(_)
        | TextAction::SimCharging(_)
        | TextAction::SimButton => {
            let _ = writeln!(
                out,
                "ERR 'sim ...' commands are simulator-only; use 'hw ...' on firmware"
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate alloc;
    use alloc::format;

    use super::BuildId;

    #[test]
    fn build_id_formats_hex_or_none() {
        assert_eq!(format!("{}", BuildId(None)), "none");
        let id = [0xab; 32];
        assert_eq!(format!("{}", BuildId(Some(&id))), "ab".repeat(32));
    }
}
