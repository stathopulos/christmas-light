//! The C ABI used by the iOS app must agree with `bulb-core` and survive any input.

use std::ffi::{c_char, CStr, CString};
use std::ptr;

use bulb_core::text_cmd::{execute_text_on_sim, TextResult};
use bulb_core::*;
use bulb_ffi::*;
use bulb_testkit::sim::{ops, Op};
use bulb_testkit::strategies::*;
use bulb_testkit::text::line;
use proptest::collection::vec;
use proptest::prelude::*;
use serde::de::DeserializeOwned;
use serde::Serialize;

const PANIC: i32 = -99;
/// Fills output buffers so that writes past the reported length show up.
const CANARY: u8 = 0xA5;

fn json(value: &impl Serialize) -> CString {
    CString::new(serde_json::to_string(value).unwrap()).unwrap()
}

/// Take ownership of a returned JSON string.
fn take<T: DeserializeOwned>(ptr: *mut c_char) -> Option<T> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: a non-null result is a string this library allocated for the caller.
    let text = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned();
    unsafe { bulb_string_free(ptr) };
    Some(serde_json::from_str(&text).unwrap())
}

/// Call `f` with a buffer of `room` bytes and return its code and the bytes it wrote.
fn output(room: usize, f: impl FnOnce(*mut u8, usize) -> i32) -> (i32, Vec<u8>) {
    let mut buf = [CANARY; MAX_PACKET_LEN + 8];
    let code = f(buf.as_mut_ptr(), room);
    let written = usize::try_from(code).unwrap_or(0);
    assert!(written <= room, "wrote {written} bytes into {room}");
    assert!(
        buf[written..].iter().all(|&b| b == CANARY),
        "wrote past the reported length"
    );
    (code, buf[..written].to_vec())
}

struct Sim(*mut BulbSim);

impl Sim {
    fn new() -> Self {
        // SAFETY: a null name selects the default one.
        Self(unsafe { bulb_sim_new(ptr::null()) })
    }
}

impl Drop for Sim {
    fn drop(&mut self) {
        // SAFETY: `bulb_sim_new` returned this pointer and nothing else frees it.
        unsafe { bulb_sim_free(self.0) }
    }
}

// SAFETY for the calls below: every pointer is null, a live `Sim`, a NUL-terminated `CString`,
// or a slice passed with its own length.
proptest! {
    #![proptest_config(bulb_testkit::config())]

    #[test]
    fn a_simulator_behind_the_c_abi_matches_a_native_one(ops in ops(), time_ms in any::<u64>()) {
        let sim = Sim::new();
        let mut native = VirtualBulb::default();
        for op in ops {
            match op {
                Op::Command(cmd) => {
                    let cmd_json = json(&cmd);
                    let (n, packet) = output(MAX_PACKET_LEN, |buf, cap| unsafe {
                        bulb_encode_command_json(cmd_json.as_ptr(), buf, cap)
                    });
                    prop_assert!(n > 0);
                    let code = unsafe { bulb_sim_write_gatt(sim.0, packet.as_ptr(), packet.len()) };
                    prop_assert_eq!(code, 0);
                }
                Op::Tick(ms) => unsafe { bulb_sim_tick(sim.0, ms) },
                Op::Button => unsafe { bulb_sim_press_button(sim.0) },
                Op::Battery(mv) => unsafe { bulb_sim_set_battery_mv(sim.0, mv) },
                Op::Charging(on) => unsafe { bulb_sim_set_charging(sim.0, on) },
            }
            bulb_testkit::sim::apply(&mut native, op);
        }

        prop_assert_eq!(take::<BulbState>(unsafe { bulb_sim_state_json(sim.0) }), Some(native.state));
        prop_assert_eq!(
            take::<DeviceTelemetry>(unsafe { bulb_sim_telemetry_json(sim.0) }),
            Some(native.telemetry())
        );
        prop_assert_eq!(
            take::<Vec<PresetSlot>>(unsafe { bulb_sim_presets_json(sim.0) }),
            Some(native.presets.to_vec())
        );
        prop_assert_eq!(unsafe { bulb_sim_fade_scale(sim.0) }, i32::from(native.current_fade_scale()));

        let (n, frame) = output(36, |buf, _| unsafe { bulb_sim_render_frame(sim.0, time_ms, buf) });
        prop_assert_eq!(n, 36);
        prop_assert_eq!(decode_frame(&frame), Ok(native.render_frame_at(time_ms)));

        // The app reads state both as JSON and as the bytes a real bulb would send.
        let (_, packet) = output(MAX_PACKET_LEN, |buf, cap| unsafe {
            bulb_sim_read_state_gatt(sim.0, buf, cap)
        });
        prop_assert_eq!(
            take::<BulbState>(unsafe { bulb_decode_state_json(packet.as_ptr(), packet.len()) }),
            Some(native.state)
        );
        let (_, packet) = output(MAX_PACKET_LEN, |buf, cap| unsafe {
            bulb_sim_read_telemetry_gatt(sim.0, buf, cap)
        });
        prop_assert_eq!(
            take::<DeviceTelemetry>(unsafe { bulb_decode_telemetry_json(packet.as_ptr(), packet.len()) }),
            Some(native.telemetry())
        );
    }

    #[test]
    fn text_commands_match_the_core(line in line()) {
        let text = CString::new(line.text.replace('\0', "")).unwrap();
        prop_assume!(text.as_bytes().len() == line.text.len());
        let state = json(&line.state);
        let (n, packet) = output(MAX_PACKET_LEN, |buf, cap| unsafe {
            bulb_parse_text_cmd_to_gatt(text.as_ptr(), state.as_ptr(), buf, cap)
        });
        prop_assert!(n > 0, "{} gave {n}", line.text);
        prop_assert_eq!(decode_command(&packet), Ok(line.command));

        let sim = Sim::new();
        let mut native = VirtualBulb::default();
        let result = take::<TextResult>(unsafe { bulb_sim_exec_text_cmd(sim.0, text.as_ptr()) });
        prop_assert_eq!(result, Some(execute_text_on_sim(&mut native, &line.text).unwrap()));
    }

    #[test]
    fn rendering_from_json_matches_the_core(
        state in state(), time_ms in any::<u64>(), identify in any::<bool>(), fade in any::<u8>(),
    ) {
        let state_json = json(&state);
        let (n, frame) = output(36, |buf, _| unsafe {
            bulb_render_frame_json(state_json.as_ptr(), time_ms, identify, fade, buf)
        });
        prop_assert_eq!(n, 36);
        prop_assert_eq!(
            decode_frame(&frame),
            Ok(PatternEngine::render_frame(&state, time_ms, identify, fade))
        );
    }

    #[test]
    fn small_buffers_are_refused_untouched(cmd in unchecked_command(), room in 0..=MAX_PACKET_LEN) {
        let mut packet = [0u8; MAX_PACKET_LEN];
        let expected = encode_command(&cmd, &mut packet);
        let cmd_json = json(&cmd);
        let (code, written) = output(room, |buf, cap| unsafe {
            bulb_encode_command_json(cmd_json.as_ptr(), buf, cap)
        });
        match expected {
            Ok(n) if n <= room => prop_assert_eq!(written, &packet[..n]),
            _ => prop_assert_eq!(code, -3),
        }
    }

    /// Radio bytes and typed text reach these functions unchecked.
    #[test]
    fn arbitrary_input_never_panics(bytes in vec(any::<u8>(), 0..80), text in "[^\0]{0,40}") {
        let sim = Sim::new();
        let text = CString::new(text).unwrap();
        let mut codes = vec![unsafe { bulb_sim_write_gatt(sim.0, bytes.as_ptr(), bytes.len()) }];
        take::<BulbState>(unsafe { bulb_decode_state_json(bytes.as_ptr(), bytes.len()) });
        take::<DeviceTelemetry>(unsafe { bulb_decode_telemetry_json(bytes.as_ptr(), bytes.len()) });
        codes.push(output(MAX_PACKET_LEN, |buf, cap| unsafe {
            bulb_encode_command_json(text.as_ptr(), buf, cap)
        }).0);
        codes.push(output(MAX_PACKET_LEN, |buf, cap| unsafe {
            bulb_parse_text_cmd_to_gatt(text.as_ptr(), ptr::null(), buf, cap)
        }).0);
        codes.push(output(36, |buf, _| unsafe {
            bulb_render_frame_json(text.as_ptr(), 0, false, 255, buf)
        }).0);
        prop_assert!(!codes.contains(&PANIC));
        let result = take::<TextResult>(unsafe { bulb_sim_exec_text_cmd(sim.0, text.as_ptr()) });
        prop_assert!(result.is_some());
    }
}
