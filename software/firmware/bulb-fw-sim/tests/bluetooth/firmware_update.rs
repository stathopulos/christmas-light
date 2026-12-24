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
fn an_update_arrives_over_the_radio() {
    simulate(|sim| async move {
        let key = claimed(&sim).await;
        let link = link(sim.client(1)).await;
        let image = image();
        let status = read_status(&link).await.unwrap();
        // The packet pool of the server limits the MTU to 247.
        assert_eq!((status.max_data, status.claimed), (236, true));

        let sign = |bytes: &[u8]| Ok(key.sign(bytes).to_bytes());
        send(&link, &image, sign, |_| {}).await.unwrap();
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
        let sign = |bytes: &[u8]| Ok(stranger.sign(bytes).to_bytes());
        let result = send(&link, &image(), sign, |_| {}).await;
        assert!(
            matches!(result, Err(BulbError::Update(UpdateError::BadSignature))),
            "{result:?}"
        );
        // The connection still works for everything else.
        assert!(link.client.read(&link.bulb.state).await.is_ok());
    });
}

#[test]
fn a_client_that_vanishes_during_an_update_leaves_the_bulb_ready_for_another() {
    simulate(|sim| async move {
        let key = claimed(&sim).await;
        let first = link(sim.client(1)).await;
        let sign = |bytes: &[u8]| Ok(key.sign(bytes).to_bytes());
        let image = image();
        let mut sent = 0;
        {
            let client = first.client.clone();
            let sending = send(&first, &image, sign, |at| {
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
        assert_eq!(read_status(&second).await.unwrap().phase, UpdatePhase::Idle);
        send(&second, &image, sign, |_| {}).await.unwrap();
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
        let sign = |bytes: &[u8]| Ok(key.sign(bytes).to_bytes());
        let result = send(&link, &image(), sign, |_| {}).await;
        assert!(matches!(result, Err(BulbError::Transport(_))), "{result:?}");
        assert_eq!(read_status(&link).await.unwrap().phase, UpdatePhase::Idle);
    });
}
