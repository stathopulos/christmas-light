//! A bulb from a later version, playing something that this one doesn't know.
//!
//! Apps have to show the rest of its state, and must not send the mode back or replace it.

use bulb_core::{
    encode_state, BuiltinPattern, BulbState, Command, LightMode, PaintMotion, ProtocolError, Rgbw,
    TransitionMode, VirtualBulb, LED_COUNT, MAX_PACKET_LEN,
};
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::select;

/// A light mode in both forms that an app can receive.
#[derive(Debug, Clone)]
pub struct NewerMode {
    /// As in a state packet or a saved preset.
    pub bytes: Vec<u8>,
    /// As in a message from the hub.
    pub json: String,
}

/// A new pattern, transition, motion, custom kind or light mode that follows docs/protocol.md.
pub fn newer_mode() -> BoxedStrategy<NewerMode> {
    let id = |known: fn(u8) -> bool| any::<u8>().prop_filter("known", move |id| !known(*id));
    let bytes = |len: usize| vec(any::<u8>(), len);
    let body = || vec(any::<u8>(), 0..=51);
    const COLOR: &str = r#"{"r":1,"g":2,"b":3,"w":4}"#;

    let pattern = (id(|v| BuiltinPattern::from_u8(v).is_some()), bytes(10));
    let transition = (
        id(|v| TransitionMode::from_u8(v).is_some()),
        any::<u8>(),
        vec(bytes(6), 1..=8),
    );
    let motion = (
        id(|v| PaintMotion::from_u8(v).is_some()),
        bytes(1 + LED_COUNT * 4),
    );
    // Real additions take the next free kind, so these stay newer.
    let custom_kind = (128..=u8::MAX, body());
    let kind = (128..=u8::MAX, body());

    prop_oneof![
        pattern.prop_map(|(id, params)| NewerMode {
            bytes: [&[1, id], &params[..]].concat(),
            json: format!(
                r#"{{"kind":"builtin","pattern":"newer","params":{{"speed":1,"intensity":2,"primary":{COLOR},"secondary":{COLOR}}}}}"#
            ),
        }),
        transition.prop_map(|(id, speed, stops)| NewerMode {
            bytes: [&[2, 0, id, speed, stops.len() as u8], &stops.concat()[..]].concat(),
            json: format!(
                r#"{{"kind":"custom","custom":{{"kind":"sequence","stops":[{}],"len":2,"transition":"newer","speed":1}}}}"#,
                [format!(r#"{{"color":{COLOR},"duration_ds":15}}"#).as_str(); 8].join(",")
            ),
        }),
        motion.prop_map(|(id, rest)| NewerMode {
            bytes: [&[2, 1, id], &rest[..]].concat(),
            json: format!(
                r#"{{"kind":"custom","custom":{{"kind":"paint3x3","leds":[{}],"motion":"newer","speed":1}}}}"#,
                [COLOR; LED_COUNT].join(",")
            ),
        }),
        custom_kind.prop_map(|(kind, body)| NewerMode {
            bytes: [&[2, kind, body.len() as u8], &body[..]].concat(),
            json: r#"{"kind":"custom","custom":{"kind":"newer","size":3}}"#.into(),
        }),
        kind.prop_map(|(kind, body)| NewerMode {
            bytes: [&[kind, body.len() as u8], &body[..]].concat(),
            json: r#"{"kind":"newer","size":3}"#.into(),
        }),
    ]
    .boxed()
}

/// The packet for `state` if its light mode were `mode`.
pub fn state_packet(state: &BulbState, mode: &NewerMode) -> Vec<u8> {
    let color = Rgbw::BLACK;
    let state = BulbState {
        mode: LightMode::Solid { color },
        ..*state
    };
    let mut buf = [0u8; MAX_PACKET_LEN];
    let len = encode_state(&state, &mut buf).unwrap();
    // The version, power and brightness come first, then five bytes for a solid color.
    [&buf[..3], &mode.bytes, &buf[8..len]].concat()
}

/// A bulb that plays its newer mode until it is told to play another one.
#[derive(Debug, Clone)]
pub struct NewerBulb {
    pub bulb: VirtualBulb,
    pub mode: Option<NewerMode>,
    /// Every packet it was sent.
    pub received: Vec<Vec<u8>>,
}

impl NewerBulb {
    pub fn new(bulb: VirtualBulb, mode: NewerMode) -> Self {
        Self {
            bulb,
            mode: Some(mode),
            received: Vec::new(),
        }
    }

    pub fn write(&mut self, packet: &[u8]) -> Result<(), ProtocolError> {
        self.received.push(packet.to_vec());
        let command = self.bulb.handle_gatt_write(packet)?;
        if matches!(
            command,
            Command::SetSolidColor { .. }
                | Command::SetBuiltinPattern { .. }
                | Command::SetCustomPattern { .. }
        ) {
            self.mode = None;
        }
        Ok(())
    }

    pub fn read_state(&self) -> Vec<u8> {
        if let Some(mode) = &self.mode {
            return state_packet(&self.bulb.state, mode);
        }
        let mut buf = [0u8; MAX_PACKET_LEN];
        let len = self.bulb.read_state_gatt(&mut buf).unwrap();
        buf[..len].to_vec()
    }
}

/// Commands that leave the light mode alone.
pub fn other_command() -> impl Strategy<Value = Command> {
    crate::strategies::command().prop_filter("changes the mode", |command| {
        !matches!(
            command,
            Command::SetSolidColor { .. }
                | Command::SetBuiltinPattern { .. }
                | Command::SetCustomPattern { .. }
                | Command::RecallPreset { .. }
        )
    })
}

/// Console lines that leave the light mode alone.
pub fn other_line() -> impl Strategy<Value = &'static str> {
    select(vec![
        "on",
        "off",
        "toggle",
        "wake",
        "brightness 40%",
        "brightness 0",
        "sleep timer 30m",
        "sleep now fade=0",
        "sleep schedule 17:00 23:00",
        "preset save 2",
        "name Porch",
        "powerlimit 300",
        "identify",
    ])
}
