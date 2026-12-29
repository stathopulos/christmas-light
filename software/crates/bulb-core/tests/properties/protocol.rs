//! The binary GATT protocol in docs/protocol.md.

use bulb_core::*;
use bulb_testkit::strategies::*;
use proptest::collection::vec;
use proptest::prelude::*;

/// Encode with `f` into a full-size buffer.
fn bytes(f: impl Fn(&mut [u8]) -> Result<usize, ProtocolError>) -> Vec<u8> {
    let mut buf = [0u8; MAX_PACKET_LEN];
    let n = f(&mut buf).unwrap();
    buf[..n].to_vec()
}

/// Encoding into `room` bytes either writes the same packet or reports that it doesn't fit.
fn check_buffer(
    packet: &[u8],
    room: usize,
    f: impl Fn(&mut [u8]) -> Result<usize, ProtocolError>,
) -> Result<(), TestCaseError> {
    let mut buf = vec![0u8; room];
    match f(&mut buf) {
        Ok(n) => prop_assert_eq!(&buf[..n], packet),
        Err(e) => {
            prop_assert_eq!(e, ProtocolError::BufferTooSmall);
            prop_assert!(room < packet.len());
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(bulb_testkit::config())]

    #[test]
    fn commands_survive_the_wire(cmd in command(), room in 0..MAX_PACKET_LEN) {
        let packet = bytes(|buf| encode_command(&cmd, buf));
        prop_assert!(packet.len() <= 60, "docs/protocol.md allows 60 bytes, got {}", packet.len());
        prop_assert_eq!(packet[0], PROTOCOL_VERSION);
        prop_assert_eq!(decode_command(&packet), Ok(cmd));
        check_buffer(&packet, room, |buf| encode_command(&cmd, buf))?;
        for cut in 0..packet.len() {
            prop_assert_eq!(decode_command(&packet[..cut]), Err(ProtocolError::UnexpectedEof));
        }
    }

    #[test]
    fn states_survive_the_wire(state in state(), room in 0..MAX_PACKET_LEN) {
        let packet = bytes(|buf| encode_state(&state, buf));
        prop_assert!(packet.len() <= 100, "docs/protocol.md allows 100 bytes, got {}", packet.len());
        prop_assert_eq!(decode_state(&packet), Ok(state));
        check_buffer(&packet, room, |buf| encode_state(&state, buf))?;
        for cut in 0..packet.len() {
            prop_assert_eq!(decode_state(&packet[..cut]), Err(ProtocolError::UnexpectedEof));
        }
    }

    #[test]
    fn telemetry_and_frames_survive_the_wire(telemetry in telemetry(), frame in frame()) {
        let packet = bytes(|buf| encode_telemetry(&telemetry, buf));
        prop_assert_eq!(packet.len(), TELEMETRY_LEN);
        prop_assert_eq!(decode_telemetry(&packet), Ok(telemetry));
        for cut in 0..packet.len() {
            // Firmware from before the charging fields stops after 23 bytes.
            let old = DeviceTelemetry {
                charge_ma: None,
                full_in_mins: None,
                ..telemetry
            };
            let expected = if cut == 23 { Ok(old) } else { Err(ProtocolError::UnexpectedEof) };
            prop_assert_eq!(decode_telemetry(&packet[..cut]), expected);
        }
        let newer = [&packet[..], &[1, 2, 3]].concat();
        prop_assert_eq!(decode_telemetry(&newer), Ok(telemetry));

        let packet = bytes(|buf| encode_frame(&frame, buf));
        prop_assert_eq!(packet.len(), 36);
        prop_assert_eq!(decode_frame(&packet), Ok(frame));
    }

    /// A sender finds out about a bad value when encoding it. The bulb can only drop the write.
    #[test]
    fn whatever_encodes_also_decodes(cmd in unchecked_command()) {
        let mut buf = [0u8; MAX_PACKET_LEN];
        let result = encode_command(&cmd, &mut buf);
        if let Command::SetCustomPattern { custom: CustomPattern::Sequence { len, .. } } = cmd {
            if !(1..=MAX_CUSTOM_STOPS).contains(&usize::from(len)) {
                prop_assert_eq!(result, Err(ProtocolError::InvalidValue));
            }
        }
        if let Ok(n) = result {
            let decoded = decode_command(&buf[..n]);
            prop_assert!(decoded.is_ok(), "sent {cmd:?}, bulb rejects it with {decoded:?}");
            prop_assert_eq!(bytes(|out| encode_command(&decoded.unwrap(), out)), &buf[..n]);
        }
    }

    #[test]
    fn whatever_state_encodes_also_decodes(
        mut state in state(), on in any::<u16>(), off in any::<u16>(), slot in any::<Option<u8>>(),
    ) {
        state.sleep.schedule.on_minute = on;
        state.sleep.schedule.off_minute = off;
        state.active_preset = slot;
        let mut buf = [0u8; MAX_PACKET_LEN];
        if let Ok(n) = encode_state(&state, &mut buf) {
            prop_assert_eq!(decode_state(&buf[..n]), Ok(state));
        }
    }

    /// If this fails for a new mode, installed apps can't read what comes after it in a state. See
    /// "New patterns and light modes" in docs/protocol.md.
    #[test]
    fn older_apps_can_step_over_every_mode(mode in light_mode(), after in vec(any::<u8>(), 0..8)) {
        let encoded = bytes(|buf| protocol::encode_mode(&mode, buf));
        let input = [&encoded[..], &after].concat();
        prop_assert_eq!(protocol::encoded_mode_len(&input), Ok(encoded.len()));
        prop_assert_eq!(protocol::decode_mode(&input), Ok((mode, encoded.len())));
    }

    /// Bytes from the radio may be anything. Whatever is accepted has one meaning.
    #[test]
    fn arbitrary_bytes_never_panic(
        noise in vec(any::<u8>(), 0..MAX_PACKET_LEN),
        opcode in 0..=0x11u8,
        body in vec(prop_oneof![0..10u8, any::<u8>()], 0..64),
    ) {
        let framed = [&[PROTOCOL_VERSION, opcode], &body[..]].concat();
        for input in [&noise, &framed] {
            if let Ok(cmd) = decode_command(input) {
                let again = bytes(|buf| encode_command(&cmd, buf));
                prop_assert_eq!(decode_command(&again), Ok(cmd));
            }
            match decode_state(input) {
                Ok(state) if state.mode == LightMode::Unknown => {
                    let sent = encode_state(&state, &mut [0u8; MAX_PACKET_LEN]);
                    prop_assert_eq!(sent, Err(ProtocolError::InvalidValue));
                }
                Ok(state) => {
                    let again = bytes(|buf| encode_state(&state, buf));
                    prop_assert_eq!(decode_state(&again), Ok(state));
                }
                Err(_) => {}
            }
            let _ = decode_telemetry(input);
            let _ = decode_frame(input);
        }
    }

    /// Names arrive as raw bytes from any central and as JSON from the apps and hub.
    #[test]
    fn a_name_is_the_same_over_every_transport(text in name_text()) {
        let end = (0..=text.len().min(MAX_NAME_LEN)).rev().find(|&i| text.is_char_boundary(i));
        let raw = &text.as_bytes()[..end.unwrap()];
        let packet = [&[PROTOCOL_VERSION, 0x0A, raw.len() as u8], raw].concat();
        let Ok(Command::SetName { name }) = decode_command(&packet) else {
            panic!("valid UTF-8 name rejected");
        };
        let json = serde_json::to_string(&name).unwrap();
        prop_assert_eq!(serde_json::from_str::<BulbName>(&json).unwrap(), name);
        prop_assert_eq!(BulbName::from_str_trunc(name.as_str()), name);
    }

    /// The hub, web app and iOS app exchange these types as JSON beside the binary protocol.
    #[test]
    fn json_and_binary_agree(cmd in command(), state in state(), telemetry in telemetry()) {
        let json = serde_json::to_string(&cmd).unwrap();
        prop_assert_eq!(serde_json::from_str::<Command>(&json).unwrap(), cmd);
        let json = serde_json::to_string(&state).unwrap();
        prop_assert_eq!(serde_json::from_str::<BulbState>(&json).unwrap(), state);
        let json = serde_json::to_string(&telemetry).unwrap();
        prop_assert_eq!(serde_json::from_str::<DeviceTelemetry>(&json).unwrap(), telemetry);
    }
}
