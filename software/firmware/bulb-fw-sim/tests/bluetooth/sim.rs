//! Runs the firmware's Bluetooth server on a simulated board, with the clock under control.

use std::cell::Cell;
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;

use bulb_core::{BulbState, Command};
use bulb_fw_core::ble_gatt::{
    run_ble_peripheral, signal_advertising, AdvertisingSignal, SharedApp,
};
use bulb_fw_core::FirmwareApp;
use bulb_fw_sim::VirtualPcbHal;
use embassy_futures::join::join;
use embassy_time::{Duration, Instant, MockDriver, Timer};
use futures_executor::LocalPool;
use futures_util::task::LocalSpawnExt;

use crate::client::Client;
use crate::radio::{Address, Radio, Switch};

/// Little-endian, like the rest of Bluetooth.
pub const BULB_ADDRESS: Address = [1, 2, 3, 4, 5, 0xC6];

const CLOCK_STEP: Duration = Duration::from_millis(1);
/// A scenario that takes longer on the simulated clock waits for something that never happens.
const SIMULATED_LIMIT: Duration = Duration::from_secs(2 * 3600);
/// A server that never stops working also stops the simulated clock. Scenarios take a few seconds
/// at most.
const REAL_LIMIT: std::time::Duration = std::time::Duration::from_secs(120);
/// Marks the process that runs the scenario.
const CHILD: &str = "BULB_BLUETOOTH_TEST";

/// One bulb and the clients around it.
#[derive(Clone)]
pub struct Sim {
    pub radio: Arc<Radio>,
    app: Arc<SharedApp<VirtualPcbHal>>,
    adv_ctrl: Arc<AdvertisingSignal>,
}

impl Sim {
    fn new() -> Self {
        let app = FirmwareApp::boot(VirtualPcbHal::default(), 0);
        Self {
            radio: Arc::default(),
            app: Arc::new(SharedApp::new(app)),
            adv_ctrl: Arc::new(AdvertisingSignal::new()),
        }
    }

    pub fn client(&self, id: u8) -> Arc<Client> {
        Arc::new(Client::new(self.radio.clone(), id))
    }

    /// Reach into the firmware.
    pub async fn firmware<R>(&self, f: impl FnOnce(&mut FirmwareApp<VirtualPcbHal>) -> R) -> R {
        let mut app = self.app.lock().await;
        // Nothing reaches a chip in light sleep, so this only works because it wakes the board.
        app.hal_mut().end_light_sleep();
        f(&mut app)
    }

    /// Run a command as if it came from the console.
    pub async fn apply(&self, command: Command) {
        self.firmware(|app| app.apply_command(command, Instant::now().as_millis()))
            .await;
    }

    pub async fn state(&self) -> BulbState {
        self.firmware(|app| *app.state()).await
    }

    /// The board's main loop, with `firmware_loop_task` in the device crate as its counterpart.
    async fn run_firmware(self) {
        let mut last_radio = (true, true);
        let mut last_ms = 0;
        loop {
            let now_ms = Instant::now().as_millis();
            let interval_ms = {
                let mut app = self.app.lock().await;
                app.hal_mut().advance_model(now_ms - last_ms);
                match app.hal().light_sleep_remaining_ms() {
                    Some(ms) if ms > 0 => ms.min(app.step_interval_ms()),
                    _ => {
                        let drivers = self.radio.is_on() || app.drivers_wanted();
                        app.hal_mut().end_light_sleep();
                        app.hal_mut().set_drivers(drivers);
                        let outcome = app.step(now_ms);
                        signal_advertising(&app, &outcome, &mut last_radio, &self.adv_ctrl);
                        app.step_interval_ms()
                    }
                }
            };
            last_ms = now_ms;
            Timer::after(Duration::from_millis(interval_ms)).await;
        }
    }
}

/// Run a scenario around a freshly booted bulb. Time only passes while nothing has work to do, so
/// the result does not depend on the speed of the computer.
///
/// Each scenario gets a process of its own. The server can start only once per process because its
/// buffers are statics, as on the board.
pub fn simulate<S, F>(scenario: S)
where
    S: FnOnce(Sim) -> F,
    F: Future<Output = ()> + 'static,
{
    if std::env::var_os(CHILD).is_none() {
        // The scenario is a closure in the test: "bluetooth::the_test::{{closure}}".
        let (_, test) = std::any::type_name::<S>().split_once("::").unwrap();
        let test = test.trim_end_matches("::{{closure}}");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([test, "--exact", "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let text =
            String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
        // A name that matches no test also succeeds.
        let passed = output.status.success() && text.contains("1 passed");
        assert!(passed, "{text}");
        return;
    }

    std::thread::spawn(|| {
        std::thread::sleep(REAL_LIMIT);
        eprintln!("the server is stuck in a loop");
        std::process::exit(1);
    });

    let sim = Sim::new();
    let mut pool = LocalPool::new();
    let spawner = pool.spawner();
    let server = sim.clone();
    let radio = sim.radio.clone();
    let done = Rc::new(Cell::new(false));
    let scenario = scenario(sim.clone());
    let finish = done.clone();
    spawner
        .spawn_local(async move {
            let radio = Switch(server.radio.clone());
            run_ble_peripheral(radio, &server.app, &server.adv_ctrl, BULB_ADDRESS).await;
        })
        .unwrap();
    spawner.spawn_local(sim.run_firmware()).unwrap();
    spawner
        .spawn_local(async move { join(radio.run_links(), radio.run_advertising()).await.0 })
        .unwrap();
    spawner
        .spawn_local(async move {
            scenario.await;
            finish.set(true);
        })
        .unwrap();

    loop {
        pool.run_until_stalled();
        if done.get() {
            return;
        }
        MockDriver::get().advance(CLOCK_STEP);
        assert!(
            Instant::now() < Instant::MIN + SIMULATED_LIMIT,
            "the scenario never finished"
        );
    }
}
