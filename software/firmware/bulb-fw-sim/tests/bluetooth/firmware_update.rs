//! Updates the bulb over the virtual radio with the code that the command line client uses.

use std::sync::Arc;

use bulb_client::update::{read_status, send};
use bulb_client::{BulbError, FirmwareImage};
use bulb_core::update::*;
use bulb_fw_core::UpdateHal;
use bulb_fw_sim::test_image;
use ed25519_dalek::{Signer, SigningKey};
use embassy_time::{with_timeout, Duration, Timer};

use crate::client::{Client, ClientTransport};
use crate::sim::{simulate, Sim};

fn image() -> FirmwareImage {
    FirmwareImage::parse(test_image("0.2.0", 3)).unwrap()
}

async fn claimed(sim: &Sim) -> SigningKey {
    let key = SigningKey::from_bytes(&[5; 32]);
    sim.firmware(|app| app.set_owner(Some(key.verifying_key().as_bytes())))
        .await
        .unwrap();
    key
}

async fn link(client: Arc<Client>) -> ClientTransport {
    let bulb = client.connect_and_subscribe().await;
    ClientTransport { client, bulb }
}

#[test]
fn an_unacknowledged_write_cannot_change_the_update_session() {
    simulate(|sim| async move {
        claimed(&sim).await;
        let link = link(sim.client(1)).await;
        let before = read_status(&link).await.unwrap();
        let mut bytes = [0; MAX_UPDATE_LEN];
        let len = UpdateRequest::Challenge.encode(&mut bytes).unwrap();
        link.client
            .write_without_response(&link.bulb.update, &bytes[..len]);
        assert_eq!(read_status(&link).await.unwrap(), before);
        link.client
            .write(&link.bulb.update, &bytes[..len])
            .await
            .unwrap();
        assert_ne!(read_status(&link).await.unwrap().nonce, before.nonce);
    });
}

#[test]
fn an_update_arrives_over_the_radio() {
    simulate(|sim| async move {
        let key = claimed(&sim).await;
        let link = link(sim.client(1)).await;
        let image = image();
        let status = read_status(&link).await.unwrap();
        // The packet pool of the server limits the MTU to 247.
        assert_eq!((status.max_data, status.claimed), (236, true));

        let sign = |bytes: &[u8]| key.sign(bytes).to_bytes();
        send(&link, &image, &status, sign, |_| {}).await.unwrap();
        assert_eq!(
            read_status(&link).await.unwrap().phase,
            UpdatePhase::Restarting
        );
        Timer::after(Duration::from_secs(1)).await;
        sim.firmware(|app| {
            assert_eq!(app.hal().reboot_count, 1);
            let flash = &mut app.hal_mut().updates;
            assert_eq!(flash.image(1).unwrap().bytes(), image.bytes());
            flash.power_on();
            assert_eq!(flash.running_slot(), 1);
        })
        .await;
    });
}

#[test]
fn a_stranger_is_refused_over_the_radio_and_learns_why() {
    simulate(|sim| async move {
        claimed(&sim).await;
        let link = link(sim.client(1)).await;
        let stranger = SigningKey::from_bytes(&[6; 32]);
        let sign = |bytes: &[u8]| stranger.sign(bytes).to_bytes();
        let before = read_status(&link).await.unwrap();
        let result = send(&link, &image(), &before, sign, |_| {}).await;
        assert!(
            matches!(result, Err(BulbError::Update(UpdateError::BadSignature))),
            "{result:?}"
        );
        // The connection still works for everything else.
        assert!(link.client.read(&link.bulb.state).await.is_ok());
        assert_eq!(
            read_status(&link).await.unwrap().error,
            Some(UpdateError::BadSignature)
        );
        link.client.disconnect();
        Timer::after(Duration::from_secs(1)).await;
        let second = self::link(sim.client(2)).await;
        assert_eq!(read_status(&second).await.unwrap().error, None);
    });
}

#[test]
fn a_client_that_vanishes_during_an_update_leaves_the_bulb_ready_for_another() {
    simulate(|sim| async move {
        let key = claimed(&sim).await;
        let first = link(sim.client(1)).await;
        let sign = |bytes: &[u8]| key.sign(bytes).to_bytes();
        let image = image();
        let mut sent = 0;
        {
            let client = first.client.clone();
            let before = read_status(&first).await.unwrap();
            let sending = send(&first, &image, &before, sign, |at| {
                sent = at;
                if at > 4_000 {
                    client.vanish();
                }
            });
            let gone = with_timeout(Duration::from_secs(60), sending).await;
            assert!(!matches!(gone, Ok(Ok(()))));
        }
        assert!(sent > 4_000 && sent < image.bytes().len());
        Timer::after(Duration::from_secs(30)).await;
        let second = link(sim.client(2)).await;
        let before = read_status(&second).await.unwrap();
        assert_eq!(before.phase, UpdatePhase::Idle);
        send(&second, &image, &before, sign, |_| {}).await.unwrap();
    });
}

#[test]
fn a_client_with_tiny_packets_is_told_that_it_cannot_update() {
    simulate(|sim| async move {
        let key = claimed(&sim).await;
        // Without asking for a larger MTU than the default of 23.
        let client = sim.client(1);
        client.connect().await;
        let bulb = client.find_bulb().await;
        let link = ClientTransport { client, bulb };
        let sign = |bytes: &[u8]| key.sign(bytes).to_bytes();
        let before = read_status(&link).await.unwrap();
        let result = send(&link, &image(), &before, sign, |_| {}).await;
        assert!(matches!(result, Err(BulbError::Transport(_))), "{result:?}");
        assert_eq!(read_status(&link).await.unwrap().phase, UpdatePhase::Idle);
    });
}

#[test]
fn a_long_read_of_update_status_is_not_torn_by_challenge() {
    simulate(|sim| async move {
        claimed(&sim).await;
        // Default 23-byte ATT_MTU splits 52-byte UpdateStatus across 3 reads (0, 22, 44),
        // straddling the 16-byte nonce at bytes 16..32.
        let client = sim.client(1);
        client.connect().await;
        let bulb = client.find_bulb().await;

        let mut challenge_raw = [0u8; MAX_UPDATE_LEN];
        let challenge_len = UpdateRequest::Challenge.encode(&mut challenge_raw).unwrap();
        let nonce1 = sim
            .firmware(|app| {
                app.handle_update(
                    &challenge_raw[..challenge_len],
                    bulb_fw_core::UpdateLink::Console,
                    0,
                )
                .unwrap();
                app.update_status(20).nonce
            })
            .await;

        let mut raw = client.read_start(&bulb.update).await.unwrap();
        assert_eq!(raw.len(), 22);

        // Rotate the nonce mid-read via Console Challenge.
        let nonce2 = sim
            .firmware(|app| {
                app.handle_update(
                    &challenge_raw[..challenge_len],
                    bulb_fw_core::UpdateLink::Console,
                    16,
                )
                .unwrap();
                app.update_status(20).nonce
            })
            .await;
        assert_ne!(nonce1, nonce2);

        while raw.len() < UPDATE_STATUS_LEN {
            raw.extend(client.read_more(&bulb.update, raw.len()).await.unwrap());
        }
        let status = UpdateStatus::decode(&raw).unwrap();
        assert_eq!(status.nonce, nonce1);

        // A fresh read sees the rotated nonce.
        let fresh = UpdateStatus::decode(&client.read(&bulb.update).await.unwrap()).unwrap();
        assert_eq!(fresh.nonce, nonce2);

        // An unmatched ReadBlob after a write refreshes live status instead of exposing written
        // request bytes.
        client
            .write(&bulb.update, &challenge_raw[..challenge_len])
            .await
            .unwrap();
        let expected = sim.firmware(|app| app.update_status(20).encode()).await;
        let tail = client.read_more(&bulb.update, 22).await.unwrap();
        assert_eq!(tail, expected[22..44]);
    });
}
