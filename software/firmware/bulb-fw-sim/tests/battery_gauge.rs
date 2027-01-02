//! The battery level must follow the charge, not the voltage, for packs the gauge knows little about.

use bulb_core::{battery_mv_to_percent, estimate_led_current_ma, BuiltinPattern, Command, Rgbw};
use bulb_fw_core::{
    BatteryMonitor, FuelGauge, GaugeSample, ResetReason, BLE_WAKE_WINDOW_MS, SAVE_DEBOUNCE_MS,
};
use bulb_fw_sim::recording::{self, BATTERY_RUN, CONTACT_S, PLUGGED_S, UNPLUGGED_S};
use bulb_fw_sim::VirtualBoard;

const HOUR_S: usize = 3600;
const CUTOFF_MV: u16 = 3200;

/// Open-circuit voltages of published cells at every 5% of charge. The gauge uses their mean.
const CHEN_2020: [f64; 21] = [
    2.698, 3.109, 3.296, 3.434, 3.485, 3.529, 3.581, 3.629, 3.667, 3.705, 3.751, 3.798, 3.841,
    3.890, 3.948, 3.994, 4.042, 4.081, 4.097, 4.124, 4.200,
];
const ECKER_2015: [f64; 21] = [
    2.861, 3.294, 3.459, 3.528, 3.587, 3.657, 3.709, 3.743, 3.770, 3.781, 3.787, 3.798, 3.815,
    3.842, 3.882, 3.940, 3.987, 4.030, 4.079, 4.135, 4.200,
];
const KIM_2011: [f64; 21] = [
    3.068, 3.194, 3.247, 3.310, 3.372, 3.433, 3.492, 3.547, 3.598, 3.643, 3.685, 3.725, 3.768,
    3.816, 3.874, 3.930, 3.980, 4.030, 4.080, 4.135, 4.200,
];
const MOHTAT_2020: [f64; 21] = [
    3.167, 3.462, 3.511, 3.540, 3.585, 3.620, 3.639, 3.654, 3.671, 3.691, 3.716, 3.745, 3.797,
    3.840, 3.880, 3.923, 3.971, 4.022, 4.077, 4.136, 4.200,
];

/// A pack on the Rev A charger. Nothing here is shared with the gauge's own model.
#[derive(Clone, Copy)]
struct Pack {
    ocv: &'static [f64; 21],
    capacity_ah: f64,
    ohm: f64,
    /// Current the USB supply can provide.
    supply_a: f64,
    /// Real load relative to the modeled one, and meter reading relative to the real voltage.
    load_scale: f64,
    meter_scale: f64,
    soc: f64,
    /// Voltage left behind by recent current, after about 45 s and 30 min.
    polarization: [f64; 2],
    plugged: bool,
    finished: bool,
    noise: u32,
}

impl Pack {
    fn voltage_at(&self, soc: f64) -> f64 {
        let position = soc.clamp(0.0, 1.0) * 20.0;
        let i = (position as usize).min(19);
        self.ocv[i] + (self.ocv[i + 1] - self.ocv[i]) * (position - i as f64)
    }

    fn charge_at(&self, volts: f64) -> f64 {
        let i = self.ocv[1..20].iter().take_while(|&&v| v < volts).count();
        let part = (volts - self.ocv[i]) / (self.ocv[i + 1] - self.ocv[i]);
        ((i as f64 + part) / 20.0).clamp(0.0, 1.0)
    }

    /// Run for one second and return the measured voltage.
    fn step(&mut self, load_a: f64) -> f64 {
        let rest = self.voltage_at(self.soc) + self.polarization[0] + self.polarization[1];
        let amps = if !self.plugged {
            self.finished = false;
            load_a * self.load_scale
        } else {
            let amps = ((4.1 - rest) / self.ohm).clamp(0.0, self.supply_a);
            self.finished = (self.finished && rest > 3.94) || amps < 0.2;
            if self.finished {
                0.0
            } else {
                -amps
            }
        };
        self.soc = (self.soc - amps / 3600.0 / self.capacity_ah).clamp(0.0, 1.0);
        for (volts, (ohm, tau_s)) in self
            .polarization
            .iter_mut()
            .zip([(0.022, 45.0), (0.035, 2000.0)])
        {
            // This belongs to the cells, not the wiring. Smaller ones settle further.
            *volts += (-amps * ohm * 5.0 / self.capacity_ah - *volts) / tau_s;
        }
        self.noise = self
            .noise
            .wrapping_mul(1_664_525)
            .wrapping_add(1_013_904_223);
        let noise = f64::from(self.noise >> 16) / 32768.0 - 1.0;
        let rest = self.voltage_at(self.soc) + self.polarization[0] + self.polarization[1];
        (rest - amps * self.ohm) * self.meter_scale + 0.006 * noise
    }

    /// Real charge left before the cutoff, relative to a full charge on this board (percent).
    fn level(&self) -> f64 {
        let empty = self.charge_at(f64::from(CUTOFF_MV) / 1000.0);
        let full = self.charge_at(4.1 - 0.2 * (self.ohm + 0.285 / self.capacity_ah));
        (100.0 * (self.soc - empty) / (full - empty)).clamp(0.0, 100.0)
    }
}

/// Packs that differ from the gauge's assumptions in every way it cannot know.
fn packs() -> Vec<Pack> {
    let mut packs = Vec::new();
    for (i, ocv) in [&CHEN_2020, &ECKER_2015, &KIM_2011, &MOHTAT_2020]
        .into_iter()
        .enumerate()
    {
        for (capacity_ah, ohm) in [(2.6, 0.25), (5.0, 0.12)] {
            for (supply_a, load_scale, meter_scale) in
                [(0.5, 1.2, 1.005), (1.2, 1.0, 1.0), (2.0, 0.8, 0.995)]
            {
                packs.push(Pack {
                    ocv,
                    capacity_ah,
                    ohm,
                    supply_a,
                    load_scale,
                    meter_scale,
                    soc: 0.7,
                    polarization: [0.0; 2],
                    plugged: false,
                    finished: false,
                    noise: 1 + i as u32,
                });
            }
        }
    }
    packs
}

/// Load of the controller plus LEDs that average `led_a`, varying by `swing` for a pattern.
fn led_load(second: usize, led_a: f64, swing: f64) -> f64 {
    0.07 + led_a * (1.0 + swing * (second as f64 * 0.7).sin())
}

#[derive(Clone)]
struct Run {
    pack: Pack,
    gauge: FuelGauge,
    second: usize,
    swing: f64,
}

impl Run {
    /// A gauge that believes every pack holds 5 Ah.
    fn new(pack: Pack) -> Self {
        Self {
            pack,
            gauge: FuelGauge::new(5000),
            second: 0,
            swing: 0.4,
        }
    }

    fn step(&mut self, plugged: bool, led_a: f64) -> f64 {
        let load_a = led_load(self.second, led_a, self.swing);
        self.pack.plugged = plugged;
        let volts = self.pack.step(load_a);
        self.gauge.update(
            &GaugeSample {
                volts: volts as f32,
                load_a: load_a as f32,
                mean_load_a: load_a as f32,
                elapsed_s: 1.0,
                usb_host: false,
            },
            CUTOFF_MV,
        );
        self.second += 1;
        volts
    }

    fn advance(&mut self, seconds: usize, plugged: bool, led_a: f64) {
        for _ in 0..seconds {
            self.step(plugged, led_a);
        }
    }

    /// Largest change of the reading beyond the real change of charge, and the same for a plain
    /// voltage lookup, during the ten minutes after a change of supply.
    fn jump(&mut self, plugged: bool, led_a: f64) -> (f64, f64) {
        let level = self.pack.level();
        let shown = f64::from(self.gauge.percent());
        let mut lookup = None;
        let mut jump = (0.0f64, 0.0f64);
        // The first sample still shows the old supply to the voltage lookup.
        let mut volts = self.step(!plugged, led_a);
        for _ in 0..600 {
            let by_voltage = f64::from(battery_mv_to_percent((volts * 1000.0) as u16));
            let start = *lookup.get_or_insert(by_voltage);
            let real = self.pack.level() - level;
            jump.0 = jump
                .0
                .max((f64::from(self.gauge.percent()) - shown - real).abs());
            jump.1 = jump.1.max((by_voltage - start - real).abs());
            volts = self.step(plugged, led_a);
        }
        assert_eq!(self.gauge.on_usb_power(), plugged, "missed the supply");
        jump
    }
}

#[test]
fn plugging_in_or_out_does_not_move_the_level() {
    let (mut gauge, mut lookup) = (Vec::new(), Vec::new());
    for pack in packs() {
        let mut run = Run::new(pack);
        run.advance(HOUR_S / 2, false, 0.3);
        for (plugged, seconds) in [(true, HOUR_S), (false, HOUR_S / 2), (true, HOUR_S / 4)] {
            let jump = run.jump(plugged, 0.3);
            gauge.push(jump.0);
            lookup.push(jump.1);
            run.advance(seconds, plugged, 0.3);
        }
    }
    let mean = |jumps: &[f64]| jumps.iter().sum::<f64>() / jumps.len() as f64;
    let worst = gauge.iter().copied().fold(0.0, f64::max);
    assert!(worst <= 6.0, "level jumped by {worst:.1} points");
    assert!(mean(&gauge) <= 2.0, "mean jump {:.1} points", mean(&gauge));
    // Guards the test itself: these packs do upset a meter that only reads the voltage.
    assert!(mean(&lookup) > 10.0, "mean {:.1}", mean(&lookup));
}

#[test]
fn level_tracks_the_charge_and_only_moves_with_the_current() {
    for (i, pack) in packs().into_iter().enumerate() {
        let mut run = Run::new(pack);
        run.advance(HOUR_S / 2, false, 0.3);
        for (plugged, led_a, hours) in [(false, 0.3, 1), (true, 0.3, 2), (false, 0.2, 2)] {
            let mut turn = run.gauge.percent();
            for _ in 0..hours * HOUR_S {
                run.step(plugged, led_a);
                let shown = run.gauge.percent();
                let error = (f64::from(shown) - run.pack.level()).abs();
                assert!(error < 20.0, "pack {i} is {error:.0} points off");
                turn = if plugged {
                    turn.max(shown)
                } else {
                    turn.min(shown)
                };
                assert!(shown.abs_diff(turn) <= 4, "pack {i} moved backwards");
            }
        }
    }
}

#[test]
fn a_finished_charge_reads_full_and_stays_on_usb_power() {
    for (i, pack) in packs().into_iter().enumerate().step_by(5) {
        let mut run = Run::new(pack);
        run.advance(HOUR_S / 2, false, 0.3);
        while !run.pack.finished {
            run.step(true, 0.3);
        }
        // The LEDs now run from the charger, so the level must not fall.
        run.advance(4 * HOUR_S, true, 0.3);
        let shown = run.gauge.percent();
        assert!(shown >= 99, "pack {i} fell to {shown}%");
        assert!(run.gauge.on_usb_power(), "pack {i}");
        assert!(run.gauge.charge_current_ma() < 150, "pack {i}");
    }
}

#[test]
fn waiting_on_the_charger_does_not_change_the_learned_capacity() {
    // Neither a steady color nor dark LEDs show which supply carries the load.
    for led_a in [0.0, 0.2] {
        let mut run = Run::new(packs()[4]);
        run.swing = 0.0;
        run.advance(HOUR_S / 2, false, 0.3);
        run.advance(24 * HOUR_S, true, led_a);
        let learned = run.gauge.learned_capacity_mah();
        assert!(
            (4000..6500).contains(&learned),
            "5000 mAh read as {learned} with LEDs at {led_a} A"
        );
        assert!(run.gauge.percent() >= 97);
    }
}

#[test]
fn time_to_full_is_close_once_the_pack_is_known() {
    let mut errors = Vec::new();
    for (i, pack) in packs().into_iter().enumerate().step_by(5) {
        let mut run = Run::new(pack);
        run.pack.soc = 0.85;
        while run.pack.soc > 0.4 {
            run.step(false, 0.3);
        }
        assert_eq!(run.gauge.full_in_mins(), None, "pack {i} is on battery");

        let mut shown = Vec::new();
        while !run.pack.finished {
            run.advance(60, true, 0.3);
            shown.push(run.gauge.full_in_mins());
        }
        let total = shown.len();
        for minute in [total / 10, total / 4, total / 2, total * 3 / 4] {
            let left = (total - minute) as f64;
            let mins = shown[minute].unwrap_or_else(|| panic!("pack {i}: unknown at {minute} min"));
            errors.push((f64::from(mins) - left).abs() / left);
        }
        run.advance(HOUR_S / 2, true, 0.3);
        assert_eq!(run.gauge.full_in_mins(), Some(0), "pack {i} is full");
    }
    errors.sort_by(f64::total_cmp);
    let share = |part: usize| 100.0 * errors[errors.len() * part / 10];
    assert!(share(5) < 45.0, "off by {:.0}% (median)", share(5));
    assert!(share(9) < 110.0, "off by {:.0}% (9 of 10)", share(9));
}

#[test]
fn a_loose_battery_contact_changes_neither_level_nor_capacity() {
    let mut run = Run::new(packs()[4]);
    run.pack.soc = 0.85;
    run.advance(2 * HOUR_S, false, 0.4);
    let learned = run.gauge.learned_capacity_mah();
    let off = f64::from(run.gauge.percent()) - run.pack.level();

    run.pack.ohm += 0.15;
    run.advance(HOUR_S, false, 0.4);
    let moved = f64::from(run.gauge.percent()) - run.pack.level() - off;
    assert!(moved.abs() < 3.0, "moved by {moved:.1} points");
    let now = run.gauge.learned_capacity_mah();
    assert!(
        now.abs_diff(learned) < learned / 8,
        "{learned} became {now} mAh"
    );

    // Plugging the bulb in moves the contact again.
    run.pack.ohm -= 0.15;
    run.advance(HOUR_S / 2, true, 0.4);
    let amps = f64::from(run.gauge.charge_current_ma()) / 1000.0;
    assert!((0.8..2.0).contains(&amps), "1.2 A read as {amps:.1} A");
}

#[test]
fn a_real_bulb_reads_close_to_its_charge_for_a_whole_discharge() {
    // The level after every hour on battery, from a fit of a cell model to the whole recording and
    // to the metered charge after it. The fit found 5.1 Ah.
    const LEVEL: [f64; 10] = [100.0, 93.0, 85.3, 77.4, 69.5, 61.5, 53.3, 45.1, 36.7, 28.1];
    let mut monitor = BatteryMonitor::default();
    for (second, sample) in recording::samples(BATTERY_RUN).enumerate() {
        let led_ma = estimate_led_current_ma(&sample.frame);
        monitor.record_load(led_ma, 1000);
        let now_ms = second as u64 * 1000;
        let reading = monitor.push_sample(sample.adc_mv, now_ms, CUTOFF_MV, sample.usb_host);
        if second < UNPLUGGED_S || second == PLUGGED_S {
            assert_eq!(monitor.full_in_mins(), None, "at {second}s");
            assert_eq!(monitor.gauge().reported_charge_ma(), None, "at {second}s");
        }
        if second == PLUGGED_S + 50 {
            assert!(monitor.full_in_mins().is_some());
            assert!(monitor.gauge().reported_charge_ma().is_some());
        }
        // The gauge starts with a full battery that it knows nothing about, so it takes until the
        // LEDs turn on to notice that the bulb was unplugged.
        if !(UNPLUGGED_S + 900..PLUGGED_S).contains(&second) {
            continue;
        }
        let on_battery = second - UNPLUGGED_S;
        let hour = on_battery / HOUR_S;
        let part = (on_battery % HOUR_S) as f64 / HOUR_S as f64;
        let next = LEVEL.get(hour + 1).unwrap_or(&20.0);
        let real = LEVEL[hour] + (next - LEVEL[hour]) * part;
        let off = f64::from(reading.battery_pct) - real;
        assert!(off.abs() < 7.0, "{off:+.0} points after {hour} h");
        assert!(!reading.charging_detected, "on USB after {hour} h");

        let mohm = monitor.gauge().resistance_mohm();
        if second > CONTACT_S + 1_800 {
            assert!((250..340).contains(&mohm), "{mohm} mohm after {hour} h");
        } else if hour > 1 && second < CONTACT_S {
            assert!((130..210).contains(&mohm), "{mohm} mohm after {hour} h");
        }
        if hour > 1 {
            let learned = monitor.gauge().learned_capacity_mah();
            assert!((4_500..6_200).contains(&learned), "{learned} mAh");
        }
    }
}

#[test]
fn a_smaller_pack_than_configured_is_noticed() {
    let mut pack = packs()[1];
    pack.soc = 0.85;
    let mut run = Run::new(pack);
    run.advance(4 * HOUR_S, false, 0.35);
    let learned = run.gauge.learned_capacity_mah();
    assert!(
        (2100..3300).contains(&learned),
        "2600 mAh read as {learned}"
    );
}

#[test]
fn a_checkpoint_keeps_the_level_but_not_for_another_pack() {
    let mut run = Run::new(packs()[4]);
    run.advance(HOUR_S, false, 0.3);
    let before = run.gauge.percent();
    let checkpoint = run.gauge.checkpoint();

    run.gauge = FuelGauge::restore(5000, &checkpoint).unwrap();
    run.advance(60, false, 0.3);
    assert!(run.gauge.percent().abs_diff(before) <= 2);

    // Plugged in while the power is off.
    let mut plugged = run.clone();
    plugged.gauge = FuelGauge::restore(5000, &checkpoint).unwrap();
    plugged.advance(5, true, 0.3);
    assert!(plugged.gauge.percent().abs_diff(before) <= 3);
    assert!(plugged.gauge.on_usb_power());

    // Saved on the charger, but unplugged before the restart.
    run.advance(HOUR_S / 2, true, 0.3);
    let charging = run.gauge.checkpoint();
    run.advance(60, false, 0.3);
    let before = run.gauge.percent();
    run.gauge = FuelGauge::restore(5000, &charging).unwrap();
    run.advance(60, false, 0.3);
    assert!(run.gauge.percent().abs_diff(before) <= 3);
    assert!(!run.gauge.on_usb_power());

    // Swap in an emptier or fuller pack while the power is off.
    for (checkpoint, soc) in [
        (checkpoint, 0.15),
        (checkpoint, 0.85),
        (charging, 0.15),
        (charging, 0.85),
    ] {
        run.gauge = FuelGauge::restore(5000, &checkpoint).unwrap();
        run.pack.soc = soc;
        run.pack.polarization = [0.0; 2];
        // A fuller pack looks like a charger at first.
        run.advance(300, false, 0.3);
        let error = f64::from(run.gauge.percent()) - run.pack.level();
        assert!(error.abs() < 12.0, "off by {error:.0} points at {soc}");
        assert!(!run.gauge.on_usb_power());
    }

    // Near empty, the voltage of a half full pack is within the error of the old one.
    let mut run = Run::new(packs()[4]);
    run.swing = 0.0;
    run.pack.soc = 0.08;
    run.advance(HOUR_S / 2, false, 0.2);
    run.gauge = FuelGauge::restore(5000, &run.gauge.checkpoint()).unwrap();
    run.pack.soc = 0.6;
    run.advance(600, false, 0.3);
    let error = f64::from(run.gauge.percent()) - run.pack.level();
    assert!(error.abs() < 12.0, "off by {error:.0} points");
}

/// The bulb lit in warm white on a pack at `mv`, after a few minutes on battery.
fn lit_board(mv: u16) -> VirtualBoard {
    let mut board = VirtualBoard::new();
    board.app.hal_mut().set_battery_ocv_mv(mv);
    let mut board = board.reboot(ResetReason::PowerOn);
    board
        .send_ble_command(&Command::SetSolidColor {
            color: Rgbw::WARM_WHITE,
        })
        .unwrap();
    board.advance(300_000, 100);
    board
}

#[test]
fn firmware_reports_a_steady_level_around_a_charge() {
    let mut board = lit_board(3_800);
    let before = board.read_ble_telemetry().unwrap();
    assert!(!before.charging);
    assert!(before.estimated_runtime_mins > 60);
    assert_eq!((before.charge_ma, before.full_in_mins), (None, None));

    // A wall charger: USB power without a computer.
    board.app.hal_mut().usb_vbus_present = true;
    board.advance(15_000, 100);
    let plugged = board.read_ble_telemetry().unwrap();
    assert!(plugged.charging);
    assert!(plugged.battery_mv > before.battery_mv + 100);
    assert!(plugged.battery_pct.abs_diff(before.battery_pct) <= 2);
    assert_eq!((plugged.charge_ma, plugged.full_in_mins), (None, None));
    board.advance(300_000, 100);
    let plugged = board.read_ble_telemetry().unwrap();
    assert!((1_200..=2_500).contains(&plugged.charge_ma.unwrap()));
    let full_in = plugged.full_in_mins.unwrap();
    assert!((60..=300).contains(&full_in), "{full_in} min");

    board.advance(3_600_000, 100);
    let charged = board.read_ble_telemetry().unwrap();
    assert!(charged.full_in_mins.unwrap() < full_in - 20);
    assert!(charged.battery_pct > before.battery_pct + 15);

    board.app.hal_mut().usb_vbus_present = false;
    board.advance(15_000, 100);
    let unplugged = board.read_ble_telemetry().unwrap();
    assert!(!unplugged.charging);
    assert!(unplugged.battery_mv + 50 < charged.battery_mv);
    assert!(unplugged.battery_pct.abs_diff(charged.battery_pct) <= 2);
}

/// It used to climb for more than a minute after switching off, and follow slow patterns.
#[test]
fn firmware_runtime_settles_at_once_and_stays() {
    let mut board = lit_board(3_800);
    let breathe = Command::SetBuiltinPattern {
        pattern: BuiltinPattern::Breathe,
        params: BuiltinPattern::Breathe.default_params(),
    };
    let mut last = board.app.telemetry().estimated_runtime_mins;
    for (cmd, longer) in [
        (Command::SetPower { on: false }, true),
        (breathe, false),
        (Command::SleepNow { fade_out_secs: 60 }, false),
    ] {
        board.send_ble_command(&cmd).unwrap();
        board.advance(1_100, 16);
        let first = board.read_ble_telemetry().unwrap().estimated_runtime_mins;
        assert!(!longer || first > 2 * last, "{last} -> {first} min");
        for _ in 0..50 {
            board.advance(1_000, 16);
            let now = board.read_ble_telemetry().unwrap().estimated_runtime_mins;
            assert!(now.abs_diff(first) <= first / 20, "{first} -> {now} min");
        }
        last = first;
    }
}

#[test]
fn firmware_knows_a_sleeping_computer_still_supplies_power() {
    let mut board = lit_board(3_800);
    let level = board.app.telemetry().battery_pct;
    let set_usb = |board: &mut VirtualBoard, vbus, host| {
        board.app.hal_mut().usb_vbus_present = vbus;
        board.app.hal_mut().usb_host_attached = host;
        board.advance(15_000, 100);
        let telemetry = board.app.telemetry();
        assert!(telemetry.battery_pct.abs_diff(level) <= 3);
        telemetry.charging
    };
    assert!(set_usb(&mut board, true, true));
    assert!(
        set_usb(&mut board, true, false),
        "host asleep, still charging"
    );
    assert!(!set_usb(&mut board, false, false), "unplugged");
}

#[test]
fn firmware_remembers_the_pack_across_resets() {
    let mut board = lit_board(3_800);
    board.app.hal_mut().battery_capacity_mah = 2_500;
    board.advance(4 * 3_600_000, 100);
    let level = board.app.telemetry().battery_pct;
    let learned = board.app.fuel_gauge().learned_capacity_mah();
    assert!(learned < 3_800, "2500 mAh pack read as {learned}");

    for reason in [ResetReason::Software, ResetReason::PowerOn] {
        board.app.flush_storage_now(true).unwrap();
        board = board.reboot(reason);
        board.advance(5_000, 100);
        let now = board.app.telemetry().battery_pct;
        assert!(now.abs_diff(level) <= 3, "{level}% became {now}%");
        assert!(board.app.fuel_gauge().learned_capacity_mah() < 3_800);
    }

    let (ok, line) = board.console_cmd("hw batt");
    assert!(ok && line.contains("rated_mah=5000"), "{line}");
}

#[test]
fn a_full_battery_is_still_full_after_a_power_loss() {
    let mut board = lit_board(4_000);
    board.app.hal_mut().usb_vbus_present = true;
    board.advance(4 * 3_600_000, 100);
    assert_eq!(board.app.telemetry().battery_pct, 100);
    let mut board = board.reboot(ResetReason::PowerOn);
    board.advance(5_000, 100);
    let telemetry = board.app.telemetry();
    assert!(telemetry.battery_pct >= 97, "{}%", telemetry.battery_pct);
}

#[test]
fn a_level_change_does_not_postpone_saving_settings() {
    let mut board = VirtualBoard::new();
    board.advance(SAVE_DEBOUNCE_MS + 100, 50);
    // A higher cutoff also lowers the level by far more than the step that is worth saving.
    let mut sleep = board.app.state().sleep;
    sleep.low_battery_mv = 3_950;
    board
        .send_ble_command(&Command::SetSleepConfig { sleep })
        .unwrap();
    board.advance(SAVE_DEBOUNCE_MS + 100, 50);
    let board = board.reboot(ResetReason::PowerOn);
    assert_eq!(board.app.state().sleep, sleep);
}

/// Every save stores the level. What flash says must not be further off than the next ten points.
#[test]
fn the_level_is_saved_ten_points_from_the_last_save() {
    let mut board = lit_board(3_900);
    board.app.hal_mut().battery_capacity_mah = 500;
    let small = Command::SetBatteryCapacity { capacity_mah: 500 };
    board.send_ble_command(&small).unwrap();
    board.advance(SAVE_DEBOUNCE_MS + 1_000, 100);
    let level = |board: &VirtualBoard| board.app.telemetry().battery_pct;
    let first = level(&board);
    while level(&board) > first - 6 {
        board.advance(1_000, 1_000);
    }
    board.app.flush_storage_now(true).unwrap();
    let (saved, writes) = (level(&board), board.app.hal().flash_ref().write_ops());
    board.app.hal_mut().usb_vbus_present = true;
    while level(&board) < saved + 9 {
        board.advance(1_000, 1_000);
    }
    assert_eq!(board.app.hal().flash_ref().write_ops(), writes);
    while level(&board) < saved + 11 {
        board.advance(1_000, 1_000);
    }
    assert_eq!(board.app.hal().flash_ref().write_ops(), writes + 1);
}

fn enter_timed_deep_sleep(board: &mut VirtualBoard) {
    assert!(board.console_cmd("hw sleep deep 30").0);
    for _ in 0..100 {
        if let Some(mode) = board.advance(20, 20).sleep_entered {
            assert!(matches!(
                mode,
                bulb_fw_core::SleepMode::Deep {
                    wake_after_ms: Some(30_000),
                    low_battery_cutoff: false,
                }
            ));
            return;
        }
    }
    panic!("the bulb didn't enter timed deep sleep within two seconds");
}

#[test]
fn firmware_keeps_the_level_through_timed_deep_sleep() {
    let mut board = lit_board(3_800);
    let level = board.app.telemetry().battery_pct;
    for _ in 0..20 {
        board.advance(BLE_WAKE_WINDOW_MS, 100);
        enter_timed_deep_sleep(&mut board);
        assert!(board.app.hal().rtc_retention.unwrap().battery.is_some());
        board = board.reboot(ResetReason::DeepSleepWakeTimer);
    }
    assert!(board.app.telemetry().battery_pct.abs_diff(level) <= 2);
}

#[test]
fn a_finished_charge_does_not_dirty_flash_on_timer_wakes() {
    let mut board = lit_board(4000);
    board.app.hal_mut().usb_vbus_present = true;
    board.advance(4 * 3_600_000, 100);
    assert!(board.app.fuel_gauge().charge_finished());
    // A normal standby window now uses light sleep. Exercise the timed deep
    // sleep path explicitly, so each wake must restore the retained gauge.
    for _ in 0..3 {
        enter_timed_deep_sleep(&mut board);
        assert!(board.app.hal().rtc_retention.unwrap().stop_timer > 0);
        board = board.reboot(ResetReason::DeepSleepWakeTimer);
        board.advance(2000, 100);
        assert!(board.app.fuel_gauge().charge_finished());
        let stats = board.app.storage_stats();
        assert!(!stats.dirty);
        assert_eq!(stats.commits_this_boot, 0);
    }
}

#[test]
fn a_charge_finishing_during_timer_wake_is_saved() {
    let mut board = lit_board(4000);
    board.app.hal_mut().usb_vbus_present = true;
    for _ in 0..4 * HOUR_S {
        let checkpoint = board.app.fuel_gauge().checkpoint();
        board.advance(1000, 100);
        if board.app.fuel_gauge().charge_finished() {
            // Replay the final interval as a timed sleep with 59 seconds already observed.
            board.app.hal_mut().rtc_retention = Some(bulb_fw_core::SleepRetention {
                is_sleeping: true,
                sleep_duration_ms: 30_000,
                stop_timer: 591,
                battery: Some(checkpoint),
                ..Default::default()
            });
            board = board.reboot(ResetReason::DeepSleepWakeTimer);
            assert!(board.app.fuel_gauge().charge_finished());
            // The first periodic ADC sample notices the completed charge.
            board.advance(1_000, 20);
            assert!(board.app.storage_stats().dirty);
            board.advance(SAVE_DEBOUNCE_MS - 20, 20);
            assert_eq!(board.app.storage_stats().commits_this_boot, 0);
            assert!(!board.is_light_sleeping());
            board.advance(20, 20);
            assert_eq!(board.app.storage_stats().commits_this_boot, 1);
            board.advance(BLE_WAKE_WINDOW_MS, 20);
            assert!(board.is_light_sleeping());
            assert_eq!(board.app.storage_stats().commits_this_boot, 1);
            return;
        }
    }
    panic!("charger never stopped");
}

/// None switches off with a deliberately different sleep setting. Some(0) disables BLE wake.
fn dark(board: &mut VirtualBoard, interval: Option<u16>) {
    let sleep = bulb_core::SleepConfig {
        ble_wake_interval_secs: interval.unwrap_or(600),
        ..Default::default()
    };
    board
        .send_ble_command(&Command::SetSleepConfig { sleep })
        .unwrap();
    let cmd = match interval {
        Some(_) => Command::SleepNow { fade_out_secs: 0 },
        None => Command::SetPower { on: false },
    };
    board.send_ble_command(&cmd).unwrap();
    board.advance(2000, 100);
}

fn assert_unknown_runtime(board: &mut VirtualBoard) {
    let t = board.app.telemetry();
    assert!(t.is_sleeping);
    assert!(!t.standby_runtime);
    assert_eq!(t.estimated_runtime_mins, u16::MAX);
    let (ok, line) = board.console_cmd("hw batt");
    assert!(ok && line.contains(" runtime_min=65535 "), "{line}");
}

#[test]
fn cutoff_hides_active_runtime_even_after_voltage_rebounds() {
    let mut board = VirtualBoard::new();
    board.app.hal_mut().set_battery_ocv_mv(3200);
    board.advance(30_000, 250);
    assert!(board.app.battery_reading().low_battery_cutoff);
    assert_unknown_runtime(&mut board);

    // Above the 3200 mV cutoff but below the 3320 mV recovery threshold.
    board.app.hal_mut().set_battery_ocv_mv(3310);
    // Repeated samples let the gauge recover while the cutoff stays latched.
    for _ in 0..4 {
        board = board.reboot(ResetReason::DeepSleepWakeTimer);
        let reading = board.app.battery_reading();
        assert!((3200..3320).contains(&reading.battery_mv));
        assert!(reading.low_battery_cutoff);
        assert_unknown_runtime(&mut board);
        board.step_now();
    }
    assert!(board.app.battery_reading().runtime_mins > 0);
}

#[test]
fn sleeping_with_test_leds_hides_active_runtime() {
    let mut board = VirtualBoard::new();
    dark(&mut board, Some(300));
    assert!(board.app.telemetry().standby_runtime);
    assert!(board.console_cmd("hw led red").0);
    assert!(board.app.battery_reading().runtime_mins > 0);
    assert_unknown_runtime(&mut board);
    assert!(board.console_cmd("hw led resume").0);
    assert!(board.app.telemetry().standby_runtime);
}

/// Let the firmware run its own wake windows and skip only the time it actually sleeps.
fn standby_step(board: &mut VirtualBoard) {
    let step = board.app.hal().light_sleep_remaining_ms().unwrap_or(100);
    board.advance(step, step);
}

fn full_dark_board(interval: Option<u16>, noise_mv: u16) -> VirtualBoard {
    let mut board = lit_board(3800);
    board.app.hal_mut().adc_noise_mv = noise_mv;
    board.app.hal_mut().usb_vbus_present = true;
    board.advance(5 * 3_600_000, 1000);
    dark(&mut board, interval);
    board.advance(700_000, 1000);
    assert!(board.is_light_sleeping());
    assert!(!board.app.hal().usb_host_attached);
    assert!(board.app.fuel_gauge().charge_finished());
    board
}

fn charging_low_resistance_pack() -> VirtualBoard {
    let mut board = VirtualBoard::new();
    board.app.hal_mut().battery_internal_mohm = 80;
    board.app.hal_mut().set_battery_ocv_mv(3800);
    let mut board = board.reboot(ResetReason::PowerOn);
    board.advance(300_000, 100);
    board.app.hal_mut().adc_noise_mv = 8;
    board.app.hal_mut().usb_vbus_present = true;
    board
}

fn sleep_with_bright_color(board: &mut VirtualBoard, interval: u16) {
    // Waking just the controller drops less voltage than the ADC noise on
    // this pack. Resume a bright solid color so the LEDs give a clear load step.
    board
        .send_ble_command(&Command::SetBrightness { brightness: 255 })
        .unwrap();
    board
        .send_ble_command(&Command::SetSolidColor {
            color: Rgbw::new(255, 255, 255, 255),
        })
        .unwrap();
    dark(board, Some(interval));
}

fn check_bright_wake(board: &mut VirtualBoard, interval: u16, attached: bool) {
    assert!(board.is_light_sleeping());
    assert!(board.app.telemetry().standby_runtime);

    board.app.hal_mut().button_pressed = true;
    board.advance(150, 20);
    board.app.hal_mut().button_pressed = false;
    board.advance(60_000, 100);
    assert!(board.connect_ble());
    let t = board.read_ble_telemetry().unwrap();
    assert!(board.app.boost_enabled());
    assert!(!t.is_sleeping && !t.standby_runtime);
    assert_eq!(t.charging, attached, "{interval}s: {t:?}");
    assert_eq!(t.charge_ma, attached.then_some(0));
    assert_eq!(t.full_in_mins, attached.then_some(0));
}

#[test]
fn button_wake_distinguishes_a_removed_charger_from_a_finished_charge() {
    for interval in [300, 0] {
        for attached in [false, true] {
            let mut board = charging_low_resistance_pack();
            board.advance(5 * 3_600_000, 1000);
            assert!(board.app.fuel_gauge().charge_finished());

            sleep_with_bright_color(&mut board, interval);
            board.advance(130_000, 100);
            assert!(board.is_light_sleeping());
            assert!(board.app.telemetry().charging);
            board.app.hal_mut().usb_vbus_present = attached;
            board.advance(210 * 60_000, 100);
            check_bright_wake(&mut board, interval, attached);
        }
    }
}

#[test]
fn button_wake_distinguishes_unplugging_during_taper_from_natural_termination() {
    for interval in [300, 0] {
        for attached in [false, true] {
            let mut board = charging_low_resistance_pack();
            board.advance(10 * 60_000, 1000);
            sleep_with_bright_color(&mut board, interval);
            board.advance(50 * 60_000, 100);
            assert!(board.is_light_sleeping());
            assert!(board.app.telemetry().charging);
            // Both packs are still at regulation voltage before the cut.
            assert_eq!(
                board.app.hal().battery_terminal_mv(),
                bulb_core::CHARGE_VOLTAGE_MV
            );
            assert!(!board.app.fuel_gauge().charge_finished());
            board.app.hal_mut().usb_vbus_present = attached;
            board.advance(4 * 3_600_000, 100);
            // The dark samples alone may be ambiguous. Check only after the load step.
            check_bright_wake(&mut board, interval, attached);
        }
    }
}

#[test]
fn a_low_resistance_pack_finishes_charging_during_sparse_wakes() {
    for interval in [300, 600, 0] {
        let mut board = charging_low_resistance_pack();
        board.advance(600_000, 1000);
        assert!(board.app.telemetry().charging);
        assert!(!board.app.fuel_gauge().charge_finished());

        // Stay on a wall charger through taper, termination and a long idle period.
        dark(&mut board, Some(interval));
        let start = board.now_ms();
        let slept = board.app.hal().light_sleep_ms;
        while board.now_ms() - start < 12 * 3_600_000 {
            standby_step(&mut board);
            let t = board.app.telemetry();
            assert!(t.charging, "{interval}s");
            if board.now_ms() - start >= 5 * 3_600_000 {
                assert_eq!((t.charge_ma, t.full_in_mins), (Some(0), Some(0)));
            }
        }
        assert!(board.app.hal().light_sleep_ms - slept > 11 * 3_600_000);
    }
}

#[test]
fn sparse_wakes_distinguish_unplugging_from_a_finished_wall_charger() {
    // On this 170 mohm pack waking costs about 12 mV on battery. One sample
    // can be noisier than that. Allow two dozen windows to accumulate evidence.
    for interval in [300, 0] {
        for attached in [false, true] {
            let mut board = full_dark_board(Some(interval), 8);
            board.app.hal_mut().usb_vbus_present = attached;
            let mut wakes = 0;
            let start = board.now_ms();
            while board.now_ms() - start < 24 * 3_600_000 {
                if board.is_light_sleeping() {
                    wakes += 1;
                }
                standby_step(&mut board);
                if attached || wakes > 24 {
                    let t = board.app.telemetry();
                    assert_eq!(t.charging, attached, "{interval}s, wake {wakes}");
                    assert_eq!(t.full_in_mins, attached.then_some(0));
                    assert_eq!(t.charge_ma, attached.then_some(0));
                }
            }
            assert!(wakes > 24);
        }
    }
}

#[test]
fn unplugging_a_full_dark_bulb_eventually_clears_usb() {
    for interval in [Some(300), Some(0), None] {
        let mut board = full_dark_board(interval, 0);
        let full = board.app.telemetry();
        assert_eq!((full.battery_pct, full.full_in_mins), (100, Some(0)));
        assert_eq!(full.estimated_runtime_mins == u16::MAX, interval.is_some());
        board.app.hal_mut().usb_vbus_present = false;
        let start = board.now_ms();
        let slept = board.app.hal().light_sleep_ms;
        for hour in 1..=if interval.is_some() { 168 } else { 24 } {
            while board.now_ms() < start + hour * 3_600_000 {
                standby_step(&mut board);
            }
            let t = board.app.telemetry();
            // Even when USB looks plausible, a finished charge should not show current.
            assert_eq!(t.charge_ma.unwrap_or(0), 0);
            // With a quiet ADC this pack should be recognized within the first
            // few hourly samples. An earlier detection is fine.
            let latest = match interval {
                Some(0) => 3,
                Some(_) => 2,
                None => 1,
            };
            if hour >= latest {
                assert!(!t.charging, "{interval:?} after {hour} h: {t:?}");
                assert_eq!((t.charge_ma, t.full_in_mins), (None, None));
            }
            let sleep_ms = board.app.hal().light_sleep_ms - slept;
            let active_ms = board.now_ms() - start - sleep_ms;
            let used_mah = (active_ms as f64 * 70.0 + sleep_ms as f64 * 0.25) / 3_600_000.0;
            // Rough reference from rated capacity. Cutoff leaves some of it unused.
            let expected = 100.0 - 100.0 * used_mah / 5000.0;
            assert!(
                (f64::from(t.battery_pct) - expected).abs() < 4.0,
                "{interval:?} after {hour} h: {t:?}, expected {expected}"
            );
        }
    }
}

#[test]
fn reconnecting_at_100_percent_needs_a_new_charge_stop() {
    for interval in [300, 0] {
        let mut board = full_dark_board(Some(interval), 0);
        board.app.hal_mut().usb_vbus_present = false;
        let start = board.now_ms();
        while board.app.fuel_gauge().on_usb_power() {
            assert!(board.now_ms() - start < 4 * 3_600_000);
            standby_step(&mut board);
        }
        assert_eq!(board.app.telemetry().battery_pct, 100);

        // A computer confirms the supply, but the old stop belongs to the previous charge.
        board.app.hal_mut().usb_vbus_present = true;
        board.app.hal_mut().usb_host_attached = true;
        let start = board.now_ms();
        while !board.app.fuel_gauge().on_usb_power() {
            assert!(board.now_ms() - start < 610_000);
            standby_step(&mut board);
        }
        let t = board.app.telemetry();
        assert_eq!(t.battery_pct, 100);
        assert!(!board.app.fuel_gauge().charge_finished());
        assert_eq!((t.charge_ma, t.full_in_mins), (None, None));

        board.advance(3_600_000, 1000);
        assert!(board.app.fuel_gauge().charge_finished());
        let t = board.app.telemetry();
        assert_eq!((t.charge_ma, t.full_in_mins), (Some(0), Some(0)));
    }
}

#[test]
fn disconnected_standby_prediction_tracks_time_to_cutoff() {
    // Shorter windows extend the longest run and increase the cost, in
    // standby minutes, of the initial five minutes awake when switched off.
    let (max_hours, off_cost_mins) = match BLE_WAKE_WINDOW_MS {
        5_000 => (700, 25..=32),
        2_000 => (900, 65..=75),
        _ => panic!("check standby predictions for the new wake window"),
    };
    let mut predictions = Vec::new();
    for interval in [None, Some(10), Some(30), Some(300), Some(600), Some(0)] {
        let mut board = VirtualBoard::new();
        // Small enough for even the longest prediction to fit in the packet.
        board.app.hal_mut().battery_capacity_mah = 500;
        board
            .send_ble_command(&Command::SetBatteryCapacity { capacity_mah: 500 })
            .unwrap();
        board.advance(30_000, 100);
        assert!(board.connect_ble());
        dark(&mut board, interval);
        let t = board.read_ble_telemetry().unwrap();
        assert!(t.standby_runtime);
        assert_eq!(t.is_sleeping, interval.is_some());
        if interval.is_none() {
            assert_eq!(t.estimated_ma, bulb_core::CONTROLLER_ACTIVE_MA);
        }
        let start = board.now_ms();
        board.disconnect_ble();
        while !board.app.battery_reading().low_battery_cutoff {
            standby_step(&mut board);
            assert!(board.now_ms() - start < max_hours * 3_600_000);
        }
        let actual = (board.now_ms() - start) / 60_000;
        let predicted = u64::from(t.estimated_runtime_mins);
        assert!(
            predicted.abs_diff(actual) < actual / 5,
            "{interval:?}: {predicted} vs {actual} min"
        );
        predictions.push(predicted);
    }
    // Same 30 s cycle, but off spends five minutes awake before the first sleep.
    assert!(off_cost_mins.contains(&(predictions[2] - predictions[0])));
    assert_eq!(predictions[4], predictions[5]);
}
