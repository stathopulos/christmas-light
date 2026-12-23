//! The text grammar shared by the CLI, web terminal, iOS console and USB console.

use bulb_core::text_cmd::*;
use bulb_core::*;
use bulb_testkit::sim::*;
use bulb_testkit::strategies::*;
use bulb_testkit::text::*;
use proptest::prelude::*;

proptest! {
    #![proptest_config(bulb_testkit::config())]

    #[test]
    fn lines_parse_to_the_command_they_describe(line in line()) {
        prop_assert_eq!(
            parse_text_command(&line.text, &line.state),
            Ok(TextAction::Command(line.command)),
            "{}", line.text
        );
    }

    /// `ble <command>` prints the packet that `<command>` would send.
    #[test]
    fn ble_previews_the_exact_packet(line in line(), quoted in any::<bool>()) {
        let mut bulb = VirtualBulb::default();
        bulb.state = line.state;
        let before = bulb.clone();
        let preview = execute_text_on_sim(&mut bulb, &line.preview(quoted)).unwrap();
        prop_assert_eq!(&bulb, &before, "a preview must not change the bulb");
        let sent = execute_text_on_sim(&mut bulb, &line.text).unwrap();
        prop_assert_eq!(preview.gatt_hex, sent.gatt_hex);
    }

    #[test]
    fn running_a_line_equals_applying_its_command(mut bulb in bulb(), line in line()) {
        bulb.state = line.state;
        let mut expected = bulb.clone();
        expected.apply_command(line.command);
        let result = execute_text_on_sim(&mut bulb, &line.text).unwrap();
        prop_assert_eq!(result.state, expected.state);
        prop_assert_eq!(result.telemetry, expected.telemetry());
        prop_assert_eq!(result.frame, expected.render_frame());
        prop_assert_eq!(bulb, expected);
    }

    /// Consoles pass along whatever was typed.
    #[test]
    fn arbitrary_text_never_panics(
        state in state(),
        words in prop::collection::vec(prop_oneof![
            4 => "(color|pattern|custom|sequence|paint|fade|sleep|timer|schedule|now|preset|save|name|clock|ble|sim|tick|battery|charge|brightness|all|fire)",
            2 => "[0-9]{1,20}(ms|s|m|h|k|%|mV)?",
            2 => "[0-9,:=#a-f]{0,9}",
            1 => ".{0,6}",
        ], 0..8),
    ) {
        let text = words.join(" ");
        if let Err(message) = parse_text_command(&text, &state) {
            prop_assert!(!message.is_empty());
        }
    }
}

/// Every pattern and mode name shown to the user can be typed back.
#[test]
fn printed_names_parse_back() {
    for p in BuiltinPattern::ALL {
        assert_eq!(BuiltinPattern::from_slug(p.slug()), Some(p));
        assert_eq!(BuiltinPattern::from_u8(p.id()), Some(p));
    }
    for t in (0..=u8::MAX).filter_map(TransitionMode::from_u8) {
        assert_eq!(TransitionMode::from_slug(t.slug()), Some(t));
    }
    for m in (0..=u8::MAX).filter_map(PaintMotion::from_u8) {
        assert_eq!(PaintMotion::from_slug(m.slug()), Some(m));
    }
}
