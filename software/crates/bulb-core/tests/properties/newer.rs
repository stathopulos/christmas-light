//! An app has to work with a bulb that plays something only a later version knows.

use bulb_core::text_cmd::{format_mode_brief, format_status, parse_text_command, TextAction};
use bulb_core::*;
use bulb_testkit::newer::*;
use bulb_testkit::strategies::*;
use proptest::collection::vec;
use proptest::prelude::*;

/// The state that an app shows, with a mode it can name but not play.
fn check_shown(shown: &BulbState, sent: &BulbState) -> Result<(), TestCaseError> {
    prop_assert_eq!(format_mode_brief(&shown.mode), "newer pattern");
    let mode = sent.mode;
    prop_assert_eq!(BulbState { mode, ..*shown }, *sent);
    Ok(())
}

proptest! {
    #![proptest_config(bulb_testkit::config())]

    #[test]
    fn a_newer_mode_hides_nothing_else(
        state in state(), mode in newer_mode(), added_later in vec(any::<u8>(), 0..8),
    ) {
        let packet = state_packet(&state, &mode);
        for cut in 0..packet.len() {
            prop_assert_eq!(decode_state(&packet[..cut]), Err(ProtocolError::UnexpectedEof));
        }
        check_shown(&decode_state(&[packet, added_later].concat()).unwrap(), &state)?;

        let mut json = serde_json::to_value(state).unwrap();
        json["mode"] = serde_json::from_str(&mode.json).unwrap();
        let shown: BulbState = serde_json::from_value(json).unwrap();
        check_shown(&shown, &state)?;

        // The iPhone app passes states back and forth between Swift and Rust as JSON.
        let again = serde_json::from_str(&serde_json::to_string(&shown).unwrap()).unwrap();
        check_shown(&again, &state)?;
    }

    #[test]
    fn a_newer_mode_has_a_still_and_neutral_preview(
        mut state in state(), mode in newer_mode(), t0 in 0..1u64 << 40, t1 in 0..1u64 << 40,
    ) {
        (state.power, state.brightness, state.power_limit_ma) = (true, 255, 720);
        let shown = decode_state(&state_packet(&state, &mode)).unwrap();
        let frame = PatternEngine::render_frame(&shown, t0, false, 255);
        prop_assert_eq!(frame, PatternEngine::render_frame(&shown, t1, false, 255));
        let Rgbw { r, g, b, w } = frame[0];
        prop_assert_eq!(frame, [Rgbw::new(r, g, b, w); LED_COUNT]);
        prop_assert!(r > 0 && r == g && g == b && w == 0, "{:?}", frame[0]);
    }

    /// Changing one setting sends that setting alone, whatever the bulb is playing.
    #[test]
    fn console_lines_leave_a_newer_mode_alone(state in state(), mode in newer_mode(), line in other_line()) {
        let shown = decode_state(&state_packet(&state, &mode)).unwrap();
        let send = |state: &BulbState| match parse_text_command(line, state).unwrap() {
            TextAction::TogglePower => Command::SetPower { on: !state.power },
            TextAction::Command(command) => command,
            action => panic!("{action:?}"),
        };
        prop_assert_eq!(send(&shown), send(&state));
        prop_assert!(format_status(&shown, &DeviceTelemetry::default()).contains("mode=newer pattern"));
    }

    /// Only an app can live with a mode that it doesn't know. A bulb has to refuse it.
    #[test]
    fn a_bulb_refuses_a_newer_mode(state in state(), mode in newer_mode()) {
        let packet = match mode.bytes[..] {
            [1, ..] => [&[PROTOCOL_VERSION, 0x04], &mode.bytes[1..]].concat(),
            [2, ..] => [&[PROTOCOL_VERSION, 0x05], &mode.bytes[1..]].concat(),
            _ => return Ok(()),
        };
        let mut bulb = VirtualBulb::default();
        bulb.state = state;
        let before = bulb.clone();
        prop_assert_eq!(bulb.handle_gatt_write(&packet), Err(ProtocolError::InvalidValue));
        prop_assert_eq!(bulb, before);

        let command = match serde_json::from_str::<serde_json::Value>(&mode.json).unwrap() {
            mut mode if mode["kind"] == "builtin" => {
                mode["cmd"] = "set_builtin_pattern".into();
                mode
            }
            mut mode => {
                mode["cmd"] = "set_custom_pattern".into();
                mode
            }
        };
        prop_assert!(serde_json::from_value::<Command>(command).is_err());
    }
}

#[test]
fn malformed_sequence_and_oversize_modes_stay_rejected() {
    let base = BulbState::default();
    let zero_stops = NewerMode {
        bytes: vec![2, 0, 0, 128, 0],
        json: String::new(),
    };
    assert_eq!(
        decode_state(&state_packet(&base, &zero_stops)),
        Err(ProtocolError::InvalidValue)
    );

    let too_many_stops = NewerMode {
        bytes: [&[2, 0, 0, 128, 9][..], &[0u8; 9 * 6]].concat(),
        json: String::new(),
    };
    assert_eq!(
        decode_state(&state_packet(&base, &too_many_stops)),
        Err(ProtocolError::InvalidValue)
    );

    let too_long = NewerMode {
        bytes: [&[99, 53][..], &[0u8; 53]].concat(),
        json: String::new(),
    };
    assert_eq!(
        decode_state(&state_packet(&base, &too_long)),
        Err(ProtocolError::InvalidValue)
    );
}
