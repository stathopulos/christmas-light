//! The firmware update messages in docs/protocol.md.

use bulb_core::update::*;
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::select;

fn image() -> impl Strategy<Value = ImageInfo> {
    (any::<u32>(), any::<[u8; DIGEST_LEN]>()).prop_map(|(len, digest)| ImageInfo { len, digest })
}

fn encode(request: &UpdateRequest) -> Vec<u8> {
    let mut buf = [0; MAX_UPDATE_LEN];
    let n = request.encode(&mut buf).unwrap();
    buf[..n].to_vec()
}

proptest! {
    #![proptest_config(bulb_testkit::config())]

    #[test]
    fn requests_survive_the_wire(
        image in image(),
        signature in vec(any::<u8>(), SIGNATURE_LEN),
        offset: u32,
        bytes in vec(any::<u8>(), 0..=MAX_UPDATE_LEN - DATA_HEADER_LEN),
        room in 0..MAX_UPDATE_LEN,
    ) {
        let signature = signature.as_slice().try_into().unwrap();
        prop_assert_eq!(encode(&UpdateRequest::Begin { image, signature }).len(), BEGIN_LEN);
        prop_assert_eq!(encode(&UpdateRequest::Confirm { signature }).len(), CONFIRM_LEN);
        let mut seen = Vec::new();
        for request in [
            UpdateRequest::Challenge,
            UpdateRequest::Begin { image, signature },
            UpdateRequest::Data { offset, bytes: &bytes },
            UpdateRequest::Install,
            UpdateRequest::Confirm { signature },
            UpdateRequest::Cancel,
        ] {
            let packet = encode(&request);
            prop_assert_eq!(UpdateRequest::decode(&packet), Some(request));
            let fits = request.encode(&mut vec![0; room]);
            prop_assert_eq!(fits, (packet.len() <= room).then_some(packet.len()));
            // Every message has its own opcode.
            prop_assert!(!seen.contains(&packet[1]));
            seen.push(packet[1]);
        }
    }

    #[test]
    fn junk_never_panics(raw in vec(any::<u8>(), 0..MAX_UPDATE_LEN)) {
        if let Some(request) = UpdateRequest::decode(&raw) {
            prop_assert_eq!(encode(&request), raw.clone());
        }
        let _ = UpdateStatus::decode(&raw);
    }

    #[test]
    fn statuses_survive_the_wire(
        phase in select(UpdatePhase::ALL),
        outcome in select(UpdateOutcome::ALL),
        error in proptest::option::of(select(UpdateError::ALL)),
        claimed: bool,
        received: u32,
        (max_data, slot, fw_version) in any::<(u8, u8, [u8; 3])>(),
        nonce: [u8; NONCE_LEN],
        image_id: [u8; IMAGE_ID_LEN],
        later in vec(any::<u8>(), 0..8),
    ) {
        let status = UpdateStatus {
            phase, claimed, error, outcome, received, max_data, slot, fw_version, nonce, image_id,
        };
        let packet = status.encode();
        prop_assert_eq!(UpdateStatus::decode(&packet), Some(status));
        prop_assert_eq!(UpdateStatus::decode(&packet[..packet.len() - 1]), None);
        // A later version may add fields to the end.
        prop_assert_eq!(UpdateStatus::decode(&[&packet[..], &later].concat()), Some(status));
    }

    #[test]
    fn signatures_cover_the_nonce_and_the_whole_image(
        image in image(),
        nonce: [u8; NONCE_LEN],
        at in 0..NONCE_LEN + 4 + DIGEST_LEN,
        flip in 1..=255u8,
    ) {
        let (mut other, mut other_nonce) = (image, nonce);
        match at {
            0..NONCE_LEN => other_nonce[at] ^= flip,
            16..20 => other.len ^= u32::from(flip) << (8 * (at - 16)),
            _ => other.digest[at - 20] ^= flip,
        }
        prop_assert_ne!(image.signed_bytes(&nonce), other.signed_bytes(&other_nonce));
    }

    #[test]
    fn confirm_signatures_cover_the_nonce_and_image_id(
        image in image(),
        nonce: [u8; NONCE_LEN],
        at in 0..NONCE_LEN + IMAGE_ID_LEN,
        flip in 1..=255u8,
    ) {
        let mut other_id = image.id();
        let mut other_nonce = nonce;
        match at {
            0..NONCE_LEN => other_nonce[at] ^= flip,
            _ => other_id[at - NONCE_LEN] ^= flip,
        }
        prop_assert_ne!(
            confirm_signed_bytes(&nonce, &image.id()),
            confirm_signed_bytes(&other_nonce, &other_id)
        );
    }
}
