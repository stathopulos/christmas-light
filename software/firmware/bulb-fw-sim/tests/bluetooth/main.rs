//! The firmware's Bluetooth server, against a simulated radio and clients that share no code with
//! it.

mod client;
mod firmware_update;
mod radio;
mod sim;

use std::cell::Cell;

use bulb_client::BulbController;
use bulb_core::update::CHAR_UPDATE_UUID;
use bulb_core::*;
use bulb_fw_core::{
    parse_advertising_packets, uuid_be_to_le, BLE_WAKE_WINDOW_MS, RADIO_START_TIMEOUT_MS,
    WAKE_INTERVAL_MS,
};
use client::*;
use embassy_futures::join::join;
use embassy_futures::select::Either;
use embassy_time::{with_timeout, Duration, Instant, Timer};
use proptest::collection::vec;
use proptest::prelude::{any, prop_oneof, BoxedStrategy, Just, Strategy};
use proptest::sample::{select, Index};
use proptest::strategy::ValueTree;
use proptest::test_runner::TestRunner;
use sim::simulate;

const SECOND: Duration = Duration::from_secs(1);
/// Long enough for a change to reach a client. The server looks for changes every 120 ms.
const SOON: Duration = Duration::from_millis(250);
/// A sleeping bulb has stopped its radio this long after its last client left.
const STOPS: Duration = Duration::from_millis(BLE_WAKE_WINDOW_MS + 1_000);

fn name(text: &str) -> Command {
    Command::SetName {
        name: BulbName::from_str_trunc(text),
    }
}

/// The two commands that lead to the longest state packet.
fn longest_state() -> [Command; 2] {
    let custom = CustomPattern::Sequence {
        stops: std::array::from_fn(|i| CustomStop {
            color: Rgbw::new(i as u8, 2, 3, 4),
            duration_ds: 10,
        }),
        len: MAX_CUSTOM_STOPS as u8,
        transition: TransitionMode::Fade,
        speed: 100,
    };
    [
        Command::SetCustomPattern { custom },
        name("Twenty-four letters long"),
    ]
}

#[test]
fn a_client_finds_the_bulb_and_everything_in_its_protocol() {
    simulate(|sim| async move {
        let phone = sim.client(1);
        let found = phone.scan(SECOND).await.expect("an advertisement");
        assert_eq!(found.address, sim::BULB_ADDRESS);
        let found = parse_advertising_packets(&found.data, &found.scan_response).unwrap();
        // Discoverable, and Bluetooth LE only.
        assert_eq!(found.flags, Some(0x06));
        let service = protocol::SERVICE_UUID_BYTES;
        assert_eq!(found.service_uuid_be, Some(service));
        assert_eq!(found.local_name, Some(BulbState::default().name));

        phone.connect().await;
        let services = phone.discover().await;
        let bulb = services.iter().find(|s| s.uuid == SERVICE_UUID).unwrap();
        assert_eq!(
            bulb.characteristics
                .iter()
                .map(|c| c.handle)
                .collect::<Vec<_>>(),
            [12, 14, 17, 20, 23, 25]
        );
        let characteristics: Vec<_> = bulb
            .characteristics
            .iter()
            .map(|c| (c.uuid.as_str(), c.properties, c.settings.is_some()))
            .collect();
        let write = CAN_WRITE | CAN_WRITE_WITHOUT_RESPONSE;
        let notify = CAN_READ | CAN_NOTIFY;
        assert_eq!(
            characteristics,
            [
                (CHAR_COMMAND_UUID, write, false),
                (CHAR_STATE_UUID, notify, true),
                (CHAR_TELEMETRY_UUID, notify, true),
                (CHAR_FRAME_UUID, notify, true),
                (CHAR_UPDATE_UUID, CAN_READ | CAN_WRITE, false),
                (diagnostics::CHAR_DIAGNOSTICS_UUID, CAN_READ, false),
            ]
        );
    });
}

#[test]
fn service_changed_is_indicate_only_and_subscriptions_do_not_cross_connections() {
    simulate(|sim| async move {
        let client = sim.client(1);
        client.connect().await;
        let services = client.discover().await;
        let mut gatt = services.iter().filter(|s| s.uuid == "1801");
        let changes = &gatt.next().expect("GATT service").characteristics;
        assert!(gatt.next().is_none());
        assert_eq!(changes.len(), 1);
        let change = &changes[0];
        assert_eq!(change.uuid, "2a05");
        // Adding more bulb characteristics must never move Service Changed.
        assert_eq!((change.handle, change.settings), (8, Some(9)));
        assert_eq!(change.properties, 0x20); // Indicate
        assert!(client.read(change).await.is_err());
        assert!(client.write(change, &[1, 0, 0xff, 0xff]).await.is_err());
        let [lo, hi] = change.settings.expect("CCCD").to_le_bytes();
        let read = [0x0a, lo, hi];
        // A Client Characteristic Configuration descriptor needs a Write Request.
        client.send(&[0x52, lo, hi, 2, 0]);
        assert_eq!(client.request(&read).await.unwrap(), [0, 0]);
        assert_eq!(
            client.request(&[0x12, lo, hi, 2, 0]).await.unwrap(),
            Vec::<u8>::new()
        );
        assert_eq!(client.request(&read).await.unwrap(), [2, 0]);
        client.disconnect();
        Timer::after(SECOND).await;
        let next = sim.client(2);
        next.connect().await;
        assert_eq!(next.request(&read).await.unwrap(), [0, 0]);
    });
}

#[test]
fn every_command_changes_the_bulb_and_the_client_hears_about_it() {
    let sleep = SleepConfig {
        timer_mins: 90,
        fade_out_secs: 5,
        ..SleepConfig::default()
    };
    let commands = [
        Command::SetPower { on: false },
        Command::SetPower { on: true },
        Command::SetBrightness { brightness: 77 },
        Command::SetSolidColor {
            color: Rgbw::new(1, 2, 3, 4),
        },
        Command::SetBuiltinPattern {
            pattern: BuiltinPattern::Fire,
            params: BuiltinPattern::Fire.default_params(),
        },
        longest_state()[0],
        Command::SetSleepConfig { sleep },
        Command::SyncClock {
            local_minute_of_day: 754,
            unix_secs: 1_800_000_000,
        },
        name("Porch"),
        Command::SavePreset { slot: 6 },
        Command::RecallPreset { slot: 1 },
        Command::Identify,
        Command::SetPowerLimit { limit_ma: 300 },
        Command::SetBatteryCapacity { capacity_mah: 2600 },
        Command::RequestState,
        Command::SleepNow { fade_out_secs: 0 },
        Command::Wake,
    ];
    simulate(move |sim| async move {
        let phone = sim.client(1);
        let bulb = phone.connect_and_subscribe().await;
        phone.notifications(&bulb.state, SOON).await;
        let mut expected = VirtualBulb::default();
        for command in commands {
            expected.apply_command(command);
            phone.command(&bulb, command).await;
            let state = phone.notification(&bulb.state, SOON).await;
            let state = state.unwrap_or_else(|| panic!("no state after {command:?}"));
            assert_eq!(decode_state(&state), Ok(expected.state), "{command:?}");
            assert_eq!(phone.read(&bulb.state).await, Ok(state), "{command:?}");

            let telemetry = phone.notification(&bulb.telemetry, SOON).await;
            let telemetry = telemetry.unwrap_or_else(|| panic!("no telemetry after {command:?}"));
            let part = |t: DeviceTelemetry| (t.is_sleeping, t.clock_synced, t.local_minute_of_day);
            assert_eq!(
                part(decode_telemetry(&telemetry).unwrap()),
                part(expected.telemetry()),
                "{command:?}"
            );
        }
        let stats = sim.firmware(|app| app.ble_stats()).await;
        assert_eq!(stats.commands_received, commands.len() as u32);
        assert_eq!(stats.command_errors, 0);
        assert!(stats.connected && !stats.advertising);
    });
}

#[test]
fn telemetry_and_frames_keep_coming() {
    simulate(|sim| async move {
        let phone = sim.client(1);
        let bulb = phone.connect_and_subscribe().await;
        let pattern = BuiltinPattern::Rainbow;
        let params = pattern.default_params();
        phone
            .command(&bulb, Command::SetBuiltinPattern { pattern, params })
            .await;
        phone.notifications(&bulb.state, SOON).await;

        let mut uptimes = Vec::new();
        for _ in 0..5 {
            let value = phone.notification(&bulb.telemetry, SECOND + SOON).await;
            uptimes.push(decode_telemetry(&value.unwrap()).unwrap().uptime_secs);
        }
        assert!(uptimes.windows(2).all(|w| w[1] == w[0] + 1), "{uptimes:?}");

        let mut frames = Vec::new();
        for _ in 0..5 {
            let value = phone.notification(&bulb.frame, SOON).await;
            frames.push(decode_frame(&value.unwrap()).unwrap());
        }
        assert!(frames.windows(2).all(|w| w[0] != w[1]), "{frames:?}");
    });
}

#[test]
fn a_change_made_at_the_bulb_reaches_the_client() {
    simulate(|sim| async move {
        let phone = sim.client(1);
        let bulb = phone.connect_and_subscribe().await;
        phone.notifications(&bulb.state, SOON).await;
        for pressed in [true, false] {
            sim.firmware(|app| app.hal_mut().button_pressed = pressed)
                .await;
            Timer::after(Duration::from_millis(100)).await;
        }
        let state = phone.notification(&bulb.state, SECOND).await.unwrap();
        assert!(!decode_state(&state).unwrap().power);
    });
}

#[test]
fn the_command_line_client_works() {
    simulate(|sim| async move {
        let client = sim.client(1);
        let bulb = client.connect_and_subscribe().await;
        let transport = ClientTransport { client, bulb };
        let controller = BulbController::connect(Box::new(transport)).await.unwrap();
        assert!(controller.read_telemetry().await.unwrap().clock_synced);
        for line in ["name Porch", "brightness 200", "color #1122ff"] {
            let result = controller.exec_text(line).await.unwrap();
            assert!(result.ok, "{line}: {}", result.message);
        }
        let state = controller.read_state().await.unwrap();
        assert_eq!(state.name.as_str(), "Porch");
        assert_eq!(state.brightness, 200);
        let color = Rgbw::new(0x11, 0x22, 0xFF, 0);
        assert_eq!(state.mode, LightMode::Solid { color });
        Timer::after(SOON).await;
        assert!(controller.read_frame().await.unwrap()[0].b > 0);
    });
}

/// iPhones, Macs, Linux and Chrome all raise the MTU, but nothing makes a client do so.
#[test]
fn a_client_with_the_default_mtu_can_read_the_longest_state() {
    simulate(|sim| async move {
        let client = sim.client(1);
        client.connect().await;
        let bulb = client.find_bulb().await;
        client.subscribe(&bulb.state).await.unwrap();
        // The bulb does not take a long write in parts, so these commands can't come from here.
        const REQUEST_NOT_SUPPORTED: u8 = 0x06;
        const PREPARE_WRITE: u8 = 0x16;
        let [lo, hi] = bulb.command.handle.to_le_bytes();
        assert_eq!(
            client.request(&[PREPARE_WRITE, lo, hi, 0, 0, 1]).await,
            Err(AttError::Rejected(REQUEST_NOT_SUPPORTED))
        );
        for command in longest_state() {
            sim.apply(command).await;
        }
        let value = client.read(&bulb.state).await.unwrap();
        assert_eq!(value.len(), 99);
        assert_eq!(decode_state(&value), Ok(sim.state().await));

        // One notification has no room for more. It still says that something changed.
        let notified = client.notification(&bulb.state, SOON).await.unwrap();
        assert_eq!(notified, value[..20]);
    });
}

/// A notification is cut to 20 bytes with the default MTU. The client can read on from there.
#[test]
fn the_rest_of_a_cut_notification_belongs_to_it() {
    simulate(|sim| async move {
        let client = sim.client(1);
        client.connect().await;
        let bulb = client.find_bulb().await;
        client.subscribe(&bulb.state).await.unwrap();
        client.read(&bulb.state).await.unwrap();
        client.notifications(&bulb.state, SOON).await;
        sim.apply(Command::SetBrightness { brightness: 31 }).await;
        sim.apply(name("A name that is not default")).await;
        let expected = sim.state().await;
        let mut value = client.notification(&bulb.state, SOON).await.unwrap();
        // This change belongs to the next notification.
        sim.apply(name("Another one")).await;
        value.extend(client.read_more(&bulb.state, 20).await.unwrap());
        value.extend(client.read_more(&bulb.state, 42).await.unwrap());
        assert_eq!(decode_state(&value), Ok(expected));

        // Once the notification's continuation offset has been consumed, a later standalone
        // Read Blob at offset 20 must refresh live state instead of replaying the retired snapshot.
        let expected_after = {
            let mut buf = [0u8; protocol::MAX_PACKET_LEN];
            let state = sim.state().await;
            let len = protocol::encode_state(&state, &mut buf).unwrap();
            buf[..len].to_vec()
        };
        let mut after_tail = client.read_more(&bulb.state, 20).await.unwrap();
        while 20 + after_tail.len() < expected_after.len() {
            after_tail.extend(
                client
                    .read_more(&bulb.state, 20 + after_tail.len())
                    .await
                    .unwrap(),
            );
        }
        assert_eq!(after_tail, expected_after[20..]);

        let state = client.read(&bulb.state).await.unwrap();
        assert_eq!(decode_state(&state), Ok(sim.state().await));
    });
}

#[test]
fn a_client_that_vanishes_while_notified_can_come_back() {
    simulate(|sim| async move {
        let phone = sim.client(1);
        // Vanish at different points of the exchange.
        for wait_ms in [0, 7, 45, 130] {
            let bulb = phone.connect_and_subscribe().await;
            for brightness in 0..20 {
                let command = encoded(&Command::SetBrightness { brightness });
                phone.write_without_response(&bulb.command, &command);
            }
            Timer::after(Duration::from_millis(wait_ms)).await;
            phone.vanish();
            assert_eq!(phone.scan(SECOND).await, None);
            assert!(phone.scan(radio::SUPERVISION_TIMEOUT).await.is_some());
        }

        // Someone else gets nothing that the vanished client asked for.
        let tablet = sim.client(2);
        tablet.connect().await;
        let bulb = tablet.find_bulb().await;
        assert_eq!(tablet.notification(&bulb.state, SECOND * 3).await, None);
        tablet.subscribe(&bulb.state).await.unwrap();
        tablet
            .command(&bulb, Command::SetBrightness { brightness: 99 })
            .await;
        assert!(tablet.notification(&bulb.state, SOON).await.is_some());
    });
}

#[test]
fn a_client_that_vanishes_during_a_write_changes_nothing() {
    simulate(|sim| async move {
        let phone = sim.client(1);
        phone.connect().await;
        let bulb = phone.find_bulb().await;
        let before = sim.state().await;
        let long_command = longest_state()[0];
        phone.write_first_part(&bulb.command, &encoded(&long_command));
        Timer::after(SOON).await;
        phone.vanish();
        Timer::after(radio::SUPERVISION_TIMEOUT).await;

        let bulb = phone.connect_and_subscribe().await;
        assert_eq!(sim.state().await, before);
        // The next write is not taken for the rest of the first.
        phone.command(&bulb, long_command).await;
        assert_ne!(sim.state().await, before);
    });
}

#[test]
fn a_second_client_waits_for_the_first_to_leave() {
    simulate(|sim| async move {
        let (phone, tablet) = (sim.client(1), sim.client(2));
        let bulb = phone.connect_and_subscribe().await;
        assert_eq!(tablet.scan(SECOND * 30).await, None);
        assert!(phone.read(&bulb.state).await.is_ok());

        phone.disconnect();
        tablet.connect().await;
        assert_eq!(phone.scan(SECOND * 30).await, None);
        let bulb = tablet.find_bulb().await;
        assert!(tablet.read(&bulb.state).await.is_ok());
    });
}

#[test]
fn a_dragged_slider_ends_where_it_was_released() {
    simulate(|sim| async move {
        let phone = sim.client(1);
        let bulb = phone.connect_and_subscribe().await;
        phone.notifications(&bulb.state, SOON).await;
        for brightness in 1..=200 {
            let command = encoded(&Command::SetBrightness { brightness });
            phone.write_without_response(&bulb.command, &command);
            Timer::after(Duration::from_millis(5)).await;
        }
        let states = phone.notifications(&bulb.state, SECOND).await;
        let received = sim.firmware(|app| app.ble_stats().commands_received);
        assert_eq!(received.await, 200);
        assert_eq!(sim.state().await.brightness, 200);
        let last = decode_state(states.last().unwrap()).unwrap();
        assert_eq!(last.brightness, 200);
    });
}

/// Computers fit many packets into one exchange, and more of them pile up while the firmware is
/// busy.
#[test]
fn a_burst_of_any_size_is_applied() {
    simulate(|sim| async move {
        let phone = sim.client(1);
        let bulb = phone.connect_and_subscribe().await;
        let sent = Cell::new(0);
        let send = |count| {
            for _ in 0..count {
                sent.set(sent.get() + 1);
                let brightness = sent.get() as u8;
                let command = encoded(&Command::SetBrightness { brightness });
                phone.write_without_response(&bulb.command, &command);
            }
        };
        for (at_once, burst) in [(20, 9), (20, 12), (20, 20), (100, 200), (3, 100), (1, 30)] {
            phone.set_packets_per_event(at_once);
            send(burst / 2);
            // A request among them has to be answered as well.
            let (state, ()) = join(phone.read(&bulb.state), async {
                Timer::after(Duration::from_millis(1)).await;
                send(burst - burst / 2);
            })
            .await;
            assert!(state.is_ok());
            phone.notifications(&bulb.state, SECOND).await;
            let received = sim.firmware(|app| app.ble_stats().commands_received);
            assert_eq!(
                received.await,
                sent.get(),
                "{burst} commands, {at_once} at once"
            );
            assert_eq!(sim.state().await.brightness, sent.get() as u8);
        }
    });
}

#[test]
fn a_client_that_reads_all_the_time_still_gets_notifications() {
    simulate(|sim| async move {
        let phone = sim.client(1);
        let bulb = phone.connect_and_subscribe().await;
        phone.notifications(&bulb.state, SOON).await;
        // Changes come faster than the server looks for them, but each read has the latest one.
        for brightness in 1..=30 {
            sim.apply(Command::SetBrightness { brightness }).await;
            let state = phone.read(&bulb.state).await.unwrap();
            assert_eq!(decode_state(&state).unwrap().brightness, brightness);
        }
        assert!(phone.stored_notification(&bulb.state).is_some());
    });
}

#[test]
fn a_long_read_is_not_a_mix_of_two_states() {
    simulate(|sim| async move {
        let client = sim.client(1);
        client.connect().await;
        let bulb = client.find_bulb().await;
        for command in longest_state() {
            sim.apply(command).await;
        }
        let before = client.read(&bulb.state).await.unwrap();

        // Interleaving a Telemetry read by handle after brightness and name change must not
        // overwrite State's in-progress snapshot or clear its continuation offset.
        let mut interleaved = client.read_start(&bulb.state).await.unwrap();
        sim.apply(Command::SetBrightness { brightness: 123 }).await;
        sim.apply(name("Another name of the bulb")).await;
        assert!(client.read(&bulb.telemetry).await.is_ok());
        // A rejected write or device-name Read By Type mid-read must not overwrite the snapshot.
        // At the default 23-byte MTU, Read By Type returns at most 19 value bytes.
        client.write_without_response(&bulb.state, &[1, 2, 3]);
        assert_eq!(
            client.read_by_uuid(0x2A00).await.unwrap(),
            b"Another name of the"
        );
        // Long enough for the server to notice the change.
        Timer::after(SOON).await;
        while interleaved.len() < before.len() {
            interleaved.extend(
                client
                    .read_more(&bulb.state, interleaved.len())
                    .await
                    .unwrap(),
            );
        }
        assert_eq!(interleaved, before);
        let after = client.read(&bulb.state).await.unwrap();
        assert_ne!(after, before);

        // Read By Type on State at MTU 23 followed by Read Blob at offset 19 must continue the
        // Read By Type snapshot instead of restoring an older notification snapshot.
        let uuid_le = uuid_be_to_le(protocol::CHAR_STATE_UUID_BYTES);
        let req = [&[0x08, 1, 0, 0xFF, 0xFF][..], &uuid_le].concat();
        let resp = client.request(&req).await.unwrap();
        let mut by_type = resp[3..].to_vec();
        assert_eq!(by_type.len(), 19);
        sim.apply(name("Third name after read")).await;
        Timer::after(SOON).await;
        while by_type.len() < after.len() {
            by_type.extend(client.read_more(&bulb.state, by_type.len()).await.unwrap());
        }
        assert_eq!(by_type, after);

        // Standalone unmatched Read Blob at offset 2 after a live state change must refresh from
        // the current snapshot instead of returning stale bytes left in the attribute table, and
        // subsequent chunks must continue from that refreshed snapshot.
        sim.apply(Command::SetBrightness { brightness: 77 }).await;
        Timer::after(SOON).await;
        let expected_live = {
            let mut buf = [0u8; protocol::MAX_PACKET_LEN];
            let state = sim.state().await;
            let len = protocol::encode_state(&state, &mut buf).unwrap();
            buf[..len].to_vec()
        };
        let mut blob = client.read_more(&bulb.state, 2).await.unwrap();
        // Change the name (late bytes in the state packet) so any accidental refresh during the
        // remaining chunks would be detected.
        sim.apply(name("Fourth name mid-blob!")).await;
        Timer::after(SOON).await;
        // An invalid start handle must not refresh the snapshot of the ongoing read.
        let invalid = [&[0x08, 0, 0, 0xFF, 0xFF][..], &uuid_le].concat();
        assert_eq!(
            client.request(&invalid).await,
            Err(AttError::Rejected(0x01))
        );
        while 2 + blob.len() < expected_live.len() {
            blob.extend(client.read_more(&bulb.state, 2 + blob.len()).await.unwrap());
        }
        assert_eq!(blob, expected_live[2..]);

        // A short read (fewer bytes than ATT_MTU - 1) must retire its continuation so growing the
        // characteristic later and issuing a standalone ReadBlob(22) refreshes live state instead
        // of returning INVALID_OFFSET against the old short value.
        let services = client.discover().await;
        let device_name = &services[0].characteristics[0];
        assert_eq!(device_name.uuid, "2a00");
        sim.apply(name("Christmas Bulb")).await;
        assert_eq!(client.read(device_name).await.unwrap(), b"Christmas Bulb");
        sim.apply(name("Longer name for the bulb")).await;
        assert_eq!(client.read_more(device_name, 22).await.unwrap(), b"lb");
    });
}

#[test]
fn continuous_writes_do_not_starve_telemetry_and_frames() {
    simulate(|sim| async move {
        let phone = sim.client(1);
        let bulb = phone.connect_and_subscribe().await;
        let pattern = BuiltinPattern::Rainbow;
        phone
            .command(
                &bulb,
                Command::SetBuiltinPattern {
                    pattern,
                    params: pattern.default_params(),
                },
            )
            .await;
        phone.notifications(&bulb.state, SOON).await;
        phone.set_packets_per_event(1);
        // Keep State dirty continuously while outbound bandwidth is capped to 1 packet per event.
        let writes = async {
            for brightness in (100..=255u8).cycle() {
                let cmd = encoded(&Command::SetBrightness { brightness });
                phone.write_without_response(&bulb.command, &cmd);
                Timer::after(Duration::from_millis(15)).await;
            }
        };
        let observe = async {
            // Warm up well past the 12 controller buffers and host queue so the outbound path is
            // actually saturated before we measure fairness.
            Timer::after(Duration::from_millis(600)).await;
            let before = sim
                .firmware(|app| {
                    let s = app.ble_stats();
                    (s.telemetry_notifications, s.frame_notifications)
                })
                .await;
            Timer::after(SECOND * 2).await;
            let after = sim
                .firmware(|app| {
                    let s = app.ble_stats();
                    (s.telemetry_notifications, s.frame_notifications)
                })
                .await;
            (before, after)
        };
        let (before, after) = match embassy_futures::select::select(observe, writes).await {
            Either::First(counts) => counts,
            Either::Second(()) => unreachable!(),
        };
        assert!(
            after.0 > before.0,
            "telemetry starved during saturated continuous writes ({before:?} -> {after:?})"
        );
        assert!(
            after.1 > before.1,
            "frames starved during saturated continuous writes ({before:?} -> {after:?})"
        );
    });
}

#[test]
fn a_new_name_shows_up_everywhere() {
    simulate(|sim| async move {
        let phone = sim.client(1);
        let advertised = || async {
            let found = phone.scan(SECOND).await.unwrap();
            let found = parse_advertising_packets(&found.data, &found.scan_response).unwrap();
            found.local_name.unwrap().to_string()
        };
        // Renamed at the bulb while it is advertising.
        assert_eq!(advertised().await, "Christmas Bulb");
        sim.apply(name("Tree")).await;
        Timer::after(SOON).await;
        assert_eq!(advertised().await, "Tree");

        // Renamed by a client, which can also read it as the standard device name.
        let bulb = phone.connect_and_subscribe().await;
        let services = phone.discover().await;
        let device_name = &services[0].characteristics[0];
        assert_eq!(device_name.uuid, "2a00");
        assert_eq!(phone.read(device_name).await.unwrap(), b"Tree");
        phone.command(&bulb, name("Porch")).await;
        // Android does it this way.
        assert_eq!(phone.read_by_uuid(0x2A00).await.unwrap(), b"Porch");
        assert_eq!(phone.read(device_name).await.unwrap(), b"Porch");
        phone.disconnect();
        Timer::after(SOON).await;
        assert_eq!(advertised().await, "Porch");
    });
}

#[test]
fn advertising_follows_sleep() {
    simulate(|sim| async move {
        let phone = sim.client(1);
        let bulb = phone.connect_and_subscribe().await;
        let mut sleep = SleepConfig {
            ble_wake_interval_secs: 60,
            ..SleepConfig::default()
        };
        phone
            .command(&bulb, Command::SetSleepConfig { sleep })
            .await;
        let sleep_now = Command::SleepNow { fade_out_secs: 0 };
        phone.command(&bulb, sleep_now).await;
        let telemetry = phone.notifications(&bulb.telemetry, SOON).await;
        let telemetry = decode_telemetry(telemetry.last().unwrap()).unwrap();
        assert!(telemetry.is_sleeping);
        phone.disconnect();
        Timer::after(STOPS).await;

        // Check the last second of each window and the silence immediately after it.
        for _ in 0..3 {
            let start = Instant::now();
            assert!(phone.scan(SECOND * 70).await.is_some());
            assert!(start.elapsed() > SECOND * 50);
            Timer::after(Duration::from_millis(BLE_WAKE_WINDOW_MS - 1_000)).await;
            assert!(phone.scan(SECOND).await.is_some());
            Timer::after(SECOND).await;
            assert_eq!(phone.scan(SECOND).await, None);
        }

        // A client can use that to wake it.
        assert!(phone.scan(SECOND * 60).await.is_some());
        let bulb = phone.connect_and_subscribe().await;
        phone.command(&bulb, Command::Wake).await;
        phone.disconnect();
        Timer::after(SECOND * 10).await;
        assert!(phone.scan(SECOND).await.is_some());

        // Without such windows it stays quiet until it wakes for another reason.
        sleep.ble_wake_interval_secs = 0;
        sim.apply(Command::SetSleepConfig { sleep }).await;
        sim.apply(sleep_now).await;
        Timer::after(SOON).await;
        assert_eq!(phone.scan(SECOND * 600).await, None);
        sim.apply(Command::Wake).await;
        assert!(phone.scan(SECOND).await.is_some());
    });
}

#[test]
fn a_client_that_connects_as_advertising_stops_is_served() {
    simulate(|sim| async move {
        let (phone, tablet) = (sim.client(1), sim.client(2));
        // The bulb stops advertising to change its name, and before it stops the radio to sleep.
        for (command, after) in [
            (name("Tree"), SOON),
            (Command::SleepNow { fade_out_secs: 0 }, STOPS),
        ] {
            assert!(phone.scan(SECOND).await.is_some());
            phone.connect_at_the_last_moment();
            sim.apply(command).await;
            Timer::after(after).await;
            // A full discovery at MTU 23 now spans more than a second of connection
            // intervals. Check the first reply separately so a silent link still fails fast.
            let name = with_timeout(SECOND, phone.read_by_uuid(0x2A00))
                .await
                .expect("the bulb ignores its client")
                .unwrap();
            assert_eq!(name, b"Tree");
            let bulb = with_timeout(SECOND * 2, phone.find_bulb()).await.unwrap();
            assert_eq!(tablet.scan(SECOND).await, None);
            phone.command(&bulb, Command::Wake).await;
            phone.disconnect();
            Timer::after(SOON).await;
        }
    });
}

#[test]
fn a_connection_that_fails_at_once_does_not_hide_the_bulb() {
    simulate(|sim| async move {
        let phone = sim.client(1);
        phone.connect().await;
        phone.fail();
        assert!(phone.scan(SECOND).await.is_some());

        // More happens at once than the server has room to remember.
        phone.connect_and_subscribe().await;
        phone.tune_link();
        phone.fail();
        assert!(phone.scan(SECOND).await.is_some());
    });
}

#[test]
fn a_bad_command_is_refused_and_changes_nothing() {
    const VALUE_NOT_ALLOWED: u8 = 0x13;
    let bad: [&[u8]; 9] = [
        &[],
        &[1],
        // Another protocol version.
        &[2, 2, 9],
        // No such command.
        &[1, 0x77],
        // Cut short.
        &[1, 2],
        &[1, 5, 0, 1, 100, 8, 1, 2, 3],
        // No such preset.
        &[1, 0x0B, 8],
        // Not UTF-8.
        &[1, 0x0A, 2, 0xC3, 0x28],
        // Longer than any command.
        &[1; 200],
    ];
    simulate(move |sim| async move {
        let phone = sim.client(1);
        let bulb = phone.connect_and_subscribe().await;
        phone.notifications(&bulb.state, SOON).await;
        let before = sim.state().await;
        for command in bad {
            let written = phone.write(&bulb.command, command).await;
            let refused = Err(AttError::Rejected(VALUE_NOT_ALLOWED));
            assert_eq!(written, refused, "{command:?}");
        }
        assert_eq!(sim.state().await, before);
        assert_eq!(phone.notification(&bulb.state, SOON).await, None);
        let errors = sim.firmware(|app| app.ble_stats().command_errors).await;
        assert_eq!(errors, bad.len() as u32);
    });
}

#[test]
fn a_write_without_response_gets_no_response() {
    simulate(|sim| async move {
        let phone = sim.client(1);
        let bulb = phone.connect_and_subscribe().await;
        // The client panics on a response that it did not ask for.
        phone.write_without_response(&bulb.command, &[1, 0x77]);
        phone.write_without_response(&bulb.state, &[1, 2, 3]);
        phone.notifications(&bulb.state, SOON).await;
        assert!(phone.read(&bulb.state).await.is_ok());
    });
}

#[test]
fn only_the_command_can_be_written() {
    const READ_NOT_PERMITTED: u8 = 0x02;
    const WRITE_NOT_PERMITTED: u8 = 0x03;
    simulate(|sim| async move {
        let phone = sim.client(1);
        let bulb = phone.connect_and_subscribe().await;
        for characteristic in [&bulb.state, &bulb.telemetry, &bulb.frame] {
            let before = phone.read(characteristic).await.unwrap().len();
            assert_eq!(
                phone.write(characteristic, &[1, 2, 3]).await,
                Err(AttError::Rejected(WRITE_NOT_PERMITTED))
            );
            assert_eq!(phone.read(characteristic).await.unwrap().len(), before);
        }
        assert_eq!(
            phone.read(&bulb.command).await,
            Err(AttError::Rejected(READ_NOT_PERMITTED))
        );
    });
}

/// Anyone in range can connect and send these.
#[test]
fn no_message_can_crash_the_bulb() {
    simulate(|sim| async move {
        let stranger = sim.client(1);
        let all_attributes = [1, 0, 0xFF, 0xFF];
        // Every ATT opcode, cut off after each possible length.
        for opcode in 0..=0xFF {
            stranger.connect().await;
            for len in 0..24 {
                let fields = all_attributes.iter().chain(&[0; 20]).take(len);
                let message: Vec<u8> = std::iter::once(opcode).chain(fields.copied()).collect();
                stranger.send(&message);
            }
            stranger.send(&[]);
            Timer::after(SECOND).await;
            stranger.disconnect();
        }
        let phone = sim.client(2);
        phone.connect_and_subscribe().await;
    });
}

/// A request to end a channel that the bulb never opened.
#[test]
fn a_signalling_packet_cannot_crash_the_bulb() {
    simulate(|sim| async move {
        let packet = [8, 0, 5, 0, 6, 1, 4, 0, 0, 0, 0, 0];
        for cut in 0..=packet.len() {
            let stranger = sim.client(1);
            stranger.connect().await;
            let (first, rest) = packet.split_at(cut);
            stranger.send_in_parts(&[first, rest]);
            Timer::after(SOON).await;
            stranger.disconnect();
            Timer::after(SOON).await;
        }
        sim.client(2).connect_and_subscribe().await;
    });
}

/// The smallest MTU that the protocol allows is 23.
#[test]
fn a_tiny_mtu_cannot_crash_the_bulb() {
    simulate(|sim| async move {
        let stranger = sim.client(1);
        // As a request, and as the answer to a request that the bulb never made.
        for opcode in [2, 3] {
            for mtu in 0..23 {
                stranger.connect().await;
                let bulb = stranger.find_bulb().await;
                stranger.send(&[opcode, mtu, 0]);
                let settings = bulb.state.settings.unwrap().to_le_bytes();
                for handle in [settings, bulb.state.handle.to_le_bytes()] {
                    stranger.send(&[&[0x0A], &handle[..]].concat());
                }
                Timer::after(SOON).await;
                stranger.disconnect();
                Timer::after(SOON).await;
            }
        }
        sim.client(2).connect_and_subscribe().await;
    });
}

#[test]
fn a_connection_that_ends_slowly_does_not_hang_the_bulb() {
    simulate(|sim| async move {
        let (stranger, phone) = (sim.client(1), sim.client(2));
        stranger.connect().await;
        // Two beginnings in a row make the host stack end the connection, but the stranger is gone
        // and the controller keeps trying until its timeout.
        stranger.send_in_parts(&[&[9, 0, 4, 0, 0x12]]);
        stranger.send_in_parts(&[&[9, 0, 4, 0, 0x12]]);
        Timer::after(radio::CONNECTION_INTERVAL).await;
        stranger.vanish();
        assert_eq!(phone.scan(SECOND * 3).await, None);
        phone.connect_and_subscribe().await;
    });
}

#[test]
fn a_second_connection_does_not_disturb_the_first() {
    simulate(|sim| async move {
        let (phone, stranger) = (sim.client(1), sim.client(2));
        let bulb = phone.connect_and_subscribe().await;
        stranger.intrude();
        Timer::after(SOON).await;
        assert!(!stranger.is_connected());
        phone
            .command(&bulb, Command::SetBrightness { brightness: 9 })
            .await;
        phone.disconnect();
        phone.connect_and_subscribe().await;
    });
}

#[test]
fn a_client_that_takes_no_answers_does_not_hang_the_bulb() {
    simulate(|sim| async move {
        let stranger = sim.client(1);
        let bulb = stranger.connect_and_subscribe().await;
        stranger.go_deaf();
        Timer::after(SECOND * 2).await;
        for _ in 0..30 {
            let [lo, hi] = bulb.state.handle.to_le_bytes();
            stranger.send(&[0x0A, lo, hi]);
        }
        Timer::after(SECOND).await;
        // The server is stuck with an answer that can't leave, and does not look at this yet.
        stranger.tune_link();
        Timer::after(SECOND).await;
        stranger.vanish();
        Timer::after(radio::SUPERVISION_TIMEOUT).await;
        sim.client(2).connect_and_subscribe().await;
    });
}

/// One L2CAP packet of the kind that a stranger could think up. Most are what the protocol expects
/// in some situation, and the numbers in them are what it does not.
fn hostile_packet() -> impl Strategy<Value = Vec<u8>> {
    let number = || {
        let special = vec![
            0u16, 1, 2, 3, 22, 23, 24, 0x40, 0x41, 0x80, 247, 512, 0xFFFF,
        ];
        prop_oneof![4 => select(special), 1 => any::<u16>()]
    };
    let numbers = move |count| {
        vec(number(), count).prop_map(|all| -> Vec<u8> {
            all.iter().flat_map(|number| number.to_le_bytes()).collect()
        })
    };
    let with = |opcode: u8, fields: BoxedStrategy<Vec<u8>>| {
        fields
            .prop_map(move |fields| [&[opcode][..], &fields].concat())
            .boxed()
    };
    let handle = || prop_oneof![9 => 0..20u16, 1 => any::<u16>()].prop_map(u16::to_le_bytes);
    let value = || prop_oneof![vec(any::<u8>(), 0..4), vec(any::<u8>(), 0..140)];
    let kind = select(vec![0x2800u16, 0x2801, 0x2803, 0x2902, 0x2A00]).prop_map(u16::to_le_bytes);
    let search = (numbers(2), kind).prop_map(|(range, kind)| [&range[..], &kind].concat());

    let att = prop_oneof![
        // Exchange MTU, and the answer to it.
        3 => with(0x02, numbers(1).boxed()),
        1 => with(0x03, numbers(1).boxed()),
        // Find Information, Find By Type Value, Read By Type and Read By Group Type.
        1 => with(0x04, numbers(2).boxed()),
        1 => with(0x06, numbers(4).boxed()),
        1 => with(0x08, search.clone().boxed()),
        1 => with(0x10, search.boxed()),
        // Read and Read Blob.
        4 => with(0x0A, handle().prop_map(Vec::from).boxed()),
        1 => with(0x0C, (handle(), numbers(1)).prop_map(|(h, n)| [&h[..], &n].concat()).boxed()),
        // Write, Write Command, Prepare Write and Signed Write.
        4 => (select(vec![0x12u8, 0x52, 0x16, 0xD2]), handle(), value())
            .prop_map(|(opcode, handle, value)| [&[opcode][..], &handle, &value].concat()),
        // Anything else, including what only a server sends.
        2 => vec(any::<u8>(), 0..30),
    ];
    // Signalling commands with the number of fields that each of them has.
    let shapes = vec![
        (0x01u8, 1usize),
        (0x06, 2),
        (0x07, 2),
        (0x12, 4),
        (0x13, 1),
        (0x14, 5),
        (0x15, 5),
        (0x16, 2),
        (0x17, 6),
        (0x18, 5),
        (0x19, 4),
        (0x1A, 1),
    ];
    let signal = (select(shapes), any::<u8>()).prop_flat_map(move |((code, count), id)| {
        numbers(count)
            .prop_map(move |fields| [&[code, id, fields.len() as u8, 0][..], &fields].concat())
    });
    let signals = vec(signal, 1..3).prop_map(|signals| signals.concat());
    let packet = prop_oneof![
        6 => (Just(4u16), att),
        4 => (Just(5u16), signals),
        1 => (Just(6u16), vec(any::<u8>(), 0..20)),
        1 => (prop_oneof![0x3A..0x44u16, any::<u16>()], vec(any::<u8>(), 0..40)),
    ];
    // Some get cut off or a wrong length.
    let damage = prop_oneof![8 => Just(None), 1 => any::<Index>().prop_map(Some)];
    (packet, damage, any::<bool>()).prop_map(|((channel, mut body), damage, honest)| {
        let length = body.len() as u16;
        if let Some(cut) = damage {
            body.truncate(cut.index(body.len() + 1));
        }
        let length = if honest { body.len() as u16 } else { length };
        [&length.to_le_bytes()[..], &channel.to_le_bytes(), &body].concat()
    })
}

#[derive(Debug, Clone)]
enum Hostility {
    /// Send a packet in parts, or not all of them.
    Send(Vec<Vec<u8>>),
    /// Send the rest of a packet that never began.
    Continue(Vec<u8>),
    Wait(u64),
    GoDeaf,
    Leave,
    Vanish,
    Fail,
    /// Another stranger connects at the same time.
    Intrude,
}

fn hostility() -> impl Strategy<Value = Hostility> {
    let parts =
        (hostile_packet(), 0..12usize, any::<[Index; 2]>()).prop_map(|(packet, kind, cuts)| {
            let mut cuts = cuts.map(|cut| cut.index(packet.len() + 1));
            cuts.sort();
            let (first, rest) = packet.split_at(cuts[0]);
            let (second, third) = rest.split_at(cuts[1] - cuts[0]);
            let parts = [first, second, third].map(<[u8]>::to_vec);
            match kind {
                0 => parts[..1].to_vec(),
                1 => parts[..2].to_vec(),
                2..4 => parts.to_vec(),
                _ => vec![packet],
            }
        });
    prop_oneof![
        60 => parts.prop_map(Hostility::Send),
        2 => vec(any::<u8>(), 0..27).prop_map(Hostility::Continue),
        20 => (0..200u64).prop_map(Hostility::Wait),
        1 => Just(Hostility::GoDeaf),
        1 => Just(Hostility::Leave),
        1 => Just(Hostility::Vanish),
        1 => Just(Hostility::Fail),
        1 => Just(Hostility::Intrude),
    ]
}

#[test]
fn no_stranger_can_crash_or_hang_the_bulb() {
    simulate(|sim| async move {
        let mut runner = TestRunner::deterministic();
        let (stranger, accomplice) = (sim.client(1), sim.client(2));
        for round in 0..100 {
            stranger.connect().await;
            let plan = vec(hostility(), 1..100)
                .new_tree(&mut runner)
                .unwrap()
                .current();
            for step in &plan {
                match step {
                    Hostility::Send(parts) => {
                        let parts: Vec<_> = parts.iter().map(Vec::as_slice).collect();
                        stranger.send_in_parts(&parts);
                    }
                    Hostility::Continue(part) => stranger.send_in_parts(&[&[], part]),
                    Hostility::Wait(ms) => Timer::after(Duration::from_millis(*ms)).await,
                    Hostility::GoDeaf => stranger.go_deaf(),
                    Hostility::Leave => stranger.disconnect(),
                    Hostility::Vanish => stranger.vanish(),
                    Hostility::Fail => stranger.fail(),
                    Hostility::Intrude if !accomplice.is_connected() => accomplice.intrude(),
                    Hostility::Intrude => {}
                }
            }
            for client in [&stranger, &accomplice] {
                client.disconnect();
            }
            Timer::after(radio::SUPERVISION_TIMEOUT + SECOND).await;

            // Everything still works for the next client.
            let phone = sim.client(3);
            assert!(
                phone.scan(SECOND).await.is_some(),
                "round {round}: {plan:02x?}"
            );
            let brightness = round as u8 + 1;
            let bulb = with_timeout(SECOND * 5, phone.connect_and_subscribe()).await;
            let bulb = bulb.unwrap_or_else(|_| panic!("round {round}: {plan:02x?}"));
            phone
                .command(&bulb, Command::SetBrightness { brightness })
                .await;
            let state = phone.notifications(&bulb.state, SOON).await.pop().unwrap();
            assert_eq!(decode_state(&state).unwrap().brightness, brightness);
            phone.disconnect();
            Timer::after(SOON).await;
        }
    });
}

/// On the board this happens about 2,500 times a day.
#[test]
fn the_radio_starts_again_for_every_wake_window() {
    simulate(|sim| async move {
        let phone = sim.client(1);
        let sleep_now = Command::SleepNow { fade_out_secs: 0 };
        let bulb = phone.connect_and_subscribe().await;
        phone.command(&bulb, sleep_now).await;
        phone.disconnect();
        Timer::after(STOPS).await;
        for night in 0..30 {
            let starts = sim.radio.starts();
            Timer::after(Duration::from_millis(WAKE_INTERVAL_MS + BLE_WAKE_WINDOW_MS) * 3).await;
            assert_eq!(sim.radio.starts(), starts + 3, "night {night}");
            // Connects in the window, and the bulb sleeps on afterwards.
            assert!(phone.scan(SECOND * 40).await.is_some());
            let bulb = phone.connect_and_subscribe().await;
            phone
                .command(&bulb, Command::SetBrightness { brightness: 0 })
                .await;
            assert!(!sim.state().await.power);
            Timer::after(SECOND * 60).await;
            assert!(phone.is_connected());
            phone.disconnect();
            Timer::after(STOPS).await;
            assert!(!sim.radio.is_on());
        }
        assert!(phone.scan(SECOND * 40).await.is_some());
        let bulb = phone.connect_and_subscribe().await;
        phone.command(&bulb, Command::Wake).await;
        phone.disconnect();
        Timer::after(SECOND * 10).await;
        assert!(phone.scan(SECOND).await.is_some());
        let (reboots, (sleeps, _)) = sim
            .firmware(|app| (app.hal().reboot_count, app.light_sleep_stats()))
            .await;
        assert_eq!(reboots, 0);
        assert!(sleeps > 90 && sim.radio.starts() > 90);
    });
}

#[test]
fn unrelated_events_and_delayed_adv_stop_do_not_drop_controller_early() {
    simulate(|sim| async move {
        let phone = sim.client(1);
        assert!(phone.scan(SECOND).await.is_some());

        // Inject 3 unrelated HCI events and delay CommandComplete(0x200A) past the initial
        // 250 ms shutdown wait (350 ms) so shutdown must wait for the real matching completion.
        sim.radio.inject_unrelated_events_before_adv_stop(3);
        sim.radio.delay_adv_stop(Duration::from_millis(350));
        sim.apply(Command::SleepNow { fade_out_secs: 0 }).await;

        // Wait until linger expires and advertising stop is in progress (unrelated events already
        // arrived, real CommandComplete(0x200A) still ~200 ms away).
        Timer::after(Duration::from_millis(BLE_WAKE_WINDOW_MS + 150)).await;
        assert!(
            sim.radio.is_on(),
            "controller dropped early on unrelated events before CommandComplete(0x200A)"
        );
        assert!(!sim.radio.was_cut_off());

        // Once the delayed CommandComplete arrives, the controller shuts down cleanly without reboot.
        Timer::after(Duration::from_millis(350)).await;
        assert!(!sim.radio.is_on());
        assert!(!sim.radio.was_cut_off());
        assert_eq!(sim.firmware(|app| app.hal().reboot_count).await, 0);

        // Next wake window starts and serves clients normally.
        assert!(phone.scan(SECOND * 35).await.is_some());
    });
}

#[test]
fn stalled_adv_stop_write_triggers_controlled_restart_without_dropping_controller() {
    simulate(|sim| async move {
        let phone = sim.client(1);
        assert!(phone.scan(SECOND).await.is_some());

        sim.apply(name("Before Stall")).await;
        sim.radio.stall_adv_stop_write();
        sim.apply(Command::SleepNow { fade_out_secs: 0 }).await;

        // Allow for linger, the 250 ms shutdown wait and the recovery timeout.
        Timer::after(Duration::from_millis(
            BLE_WAKE_WINDOW_MS + RADIO_START_TIMEOUT_MS + 600,
        ))
        .await;
        assert!(
            sim.radio.is_on(),
            "controller must never be dropped while an HCI write is stalled"
        );
        assert!(!sim.radio.was_cut_off());
        assert!(
            sim.firmware(|app| app.hal().reboot_count).await > 0,
            "stalled controller shutdown must request controlled restart"
        );
        assert!(
            !sim.firmware(|app| app.storage_stats().dirty).await,
            "controlled restart must flush dirty settings before reboot"
        );
    });
}

#[test]
fn refused_vanished_second_client_does_not_reboot_awake_bulb() {
    simulate(|sim| async move {
        let first = sim.client(1);
        let bulb = first.connect_and_subscribe().await;

        // A second peer intrudes while the active client is served, is refused by the bulb, and
        // vanishes before ACKing LL_TERMINATE_IND (taking the full 4 s supervision timeout).
        let intruder = sim.client(2);
        intruder.intrude();
        intruder.vanish();
        Timer::after(Duration::from_millis(100)).await;

        // Active client disconnects cleanly while the bulb is lit/awake.
        first
            .command(&bulb, Command::SetBrightness { brightness: 180 })
            .await;
        first.disconnect();

        // Wait past the 3.25 s HCI recovery timeout AND the 4 s supervision timeout.
        // The bulb must remain awake, never reboot, and immediately serve another client.
        let third = sim.client(3);
        let bulb3 = third.connect_and_subscribe().await;
        let state = decode_state(&third.read(&bulb3.state).await.unwrap()).unwrap();
        assert_eq!(state.brightness, 180);
        Timer::after(Duration::from_secs(5)).await;
        assert_eq!(
            sim.firmware(|app| app.hal().reboot_count).await,
            0,
            "a vanished refused peer's supervision timeout must never reboot a healthy bulb"
        );
        third.disconnect();
    });
}

/// #43. Fail one read inside the virtual controller while a client is connected.
#[test]
fn controller_read_error_releases_live_link_and_restarts_advertising() {
    simulate(|sim| async move {
        let first = sim.client(1);
        let bulb = first.connect_and_subscribe().await;
        first
            .command(&bulb, Command::SetBrightness { brightness: 122 })
            .await;
        assert_eq!(sim.state().await.brightness, 122);
        sim.radio.fail_one_controller_read();
        Timer::after(SECOND).await;

        let next = sim.client(2);
        assert!(!first.is_connected());
        assert!(!sim.radio.was_cut_off());
        assert!(next.scan(SECOND * 5).await.is_some());
        assert!(!sim.firmware(|app| app.ble_stats().connected).await);
        assert_eq!(sim.firmware(|app| app.hal().reboot_count).await, 0);
        let bulb = with_timeout(SECOND * 5, next.connect_and_subscribe())
            .await
            .unwrap();
        next.command(&bulb, Command::SetBrightness { brightness: 121 })
            .await;
        assert_eq!(sim.state().await.brightness, 121);
    });
}

#[test]
fn runner_error_during_stalled_write_keeps_controller_until_reboot() {
    simulate(|sim| async move {
        assert!(sim.client(1).scan(SECOND).await.is_some());
        sim.radio.stall_adv_stop_write();
        sim.apply(Command::SleepNow { fade_out_secs: 0 }).await;
        Timer::after(STOPS).await;
        assert_eq!(sim.firmware(|app| app.hal().reboot_count).await, 0);
        sim.radio.fail_one_controller_read();
        Timer::after(SECOND).await;
        assert!(sim.radio.is_on());
        assert!(!sim.radio.was_cut_off());
        assert!(sim.firmware(|app| app.hal().reboot_count).await > 0);
    });
}

/// Only notifications flow after the first client subscribes.
#[test]
fn idle_client_makes_way_for_a_second_client() {
    simulate(|sim| async move {
        let first = sim.client(1);
        let service = first.connect_and_subscribe().await;
        Timer::after(SECOND * 590).await;
        assert!(first.is_connected());
        assert!(first
            .notification(&service.telemetry, SECOND * 2)
            .await
            .is_some());
        Timer::after(SECOND * 11).await;
        assert!(!first.is_connected());
        let next = sim.client(2);
        assert!(next.scan(SECOND * 5).await.is_some());
        let bulb = with_timeout(SECOND * 5, next.connect_and_subscribe())
            .await
            .unwrap();
        next.command(&bulb, Command::SetBrightness { brightness: 109 })
            .await;
        assert_eq!(sim.state().await.brightness, 109);
    });
}

#[test]
fn reads_and_writes_each_extend_the_idle_deadline() {
    simulate(|sim| async move {
        let first = sim.client(1);
        let bulb = first.connect_and_subscribe().await;
        Timer::after(SECOND * 400).await;
        first.read(&bulb.state).await.unwrap();
        Timer::after(SECOND * 400).await;
        assert!(first.is_connected());
        first
            .command(&bulb, Command::SetBrightness { brightness: 110 })
            .await;
        Timer::after(SECOND * 400).await;
        assert!(first.is_connected());
        Timer::after(SECOND * 201).await;
        assert!(!first.is_connected());
    });
}

#[test]
fn diagnostics_are_read_only_redacted_and_consistent_across_blobs() {
    use bulb_fw_core::{CrashKind, CrashRecord};
    use bulb_fw_sim::VirtualBoard;
    use std::fmt::Write;
    simulate(|sim| async move {
        let mut board = VirtualBoard::new();
        let mut record = CrashRecord::new(CrashKind::Exception, 17, [7; 32]);
        record.text.write_str("private panic").unwrap();
        record.push_frame(0xdeadbeef);
        for i in 1..20 {
            record.push_frame(0x42000000 + i * 2);
        }
        for _ in 0..3 {
            board = board.crash(record);
        }
        sim.firmware(|app| *app = board.app).await;
        let phone = sim.client(1);
        phone.connect().await;
        let services = phone.discover().await;
        let service = services.iter().find(|s| s.uuid == SERVICE_UUID).unwrap();
        let ch = service.characteristics.last().unwrap();
        assert!(phone.write(ch, &[1, 0, 0]).await.is_err());
        let mut raw = phone.read_start(ch).await.unwrap();
        assert_eq!(raw.len(), 22);
        sim.firmware(|app| app.clear_last_crash().unwrap()).await;
        while raw.len().is_multiple_of(22) {
            let part = phone.read_more(ch, raw.len()).await.unwrap();
            if part.is_empty() {
                break;
            }
            raw.extend(part);
        }
        assert_eq!(raw.len(), 133);
        assert_eq!(&raw[..4], &[1, 1, 2, 3]);
        assert_eq!(&raw[53..61], &[0, 0, 0, 0, 2, 0, 0, 0x42]);
        assert!(!raw.windows(7).any(|w| w == b"private"));
        assert_eq!(phone.read(ch).await.unwrap(), [1, 1, 0]);
    });
}
