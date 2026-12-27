//! Battery fuel gauge: a small Kalman filter that knows how the pack, load and charger behave.
//!
//! Rev A measures battery voltage but not current, and voltage alone makes a poor meter. It sags
//! under load, rises by 100 mV or more while charging, and takes many minutes to settle after
//! either. The gauge predicts those effects, so only what is left over changes the estimate:
//!
//! ```text
//! terminal voltage = open-circuit voltage(charge) + polarization - current * resistance
//! ```
//!
//! Between samples it counts charge using the modeled LED current. Each sample then corrects every
//! unknown in proportion to its uncertainty. This is also how it learns the resistance, charge
//! current and real capacity of the pack, so one or two cells of any common size work without
//! being told apart.
//!
//! The charger's status pin is not connected on Rev A. The gauge keeps one estimate for "on
//! battery" and one for "on USB power", scores both by how well they predict the voltage, and
//! reports the likelier one.

use crate::adc::{ACTIVE_A, ADC_SAMPLE_INTERVAL_MS, LIGHT_SLEEP_A};
use crate::runtime::BLE_WAKE_WINDOW_MS;
use bulb_core::{CHARGE_TERMINATION_MA, CHARGE_VOLTAGE_MV};

/// State of charge, `0..=1` of the rated capacity.
const SOC: usize = 0;
/// Slow voltage offset that builds up with current and fades over minutes (V).
const POL: usize = 1;
/// Resistance of the cells, holder, wiring and protection switch (ohm).
const RES: usize = 2;
/// Voltage that the charge current adds across the resistance (V). It is zero once the charger has
/// finished. The voltage only shows this product. Tracking the current itself would make the filter
/// sure of both factors after a few samples, right or wrong.
const CHG: usize = 3;
/// How fast the pack empties compared with the configured capacity and modeled load.
const DRAIN: usize = 4;
const N: usize = 5;

type Vector = [f32; N];
type Matrix = [[f32; N]; N];

/// Plausible range of each state.
const LIMITS: [(f32, f32); N] = [(0.0, 1.0), (-0.2, 0.2), (0.08, 0.5), (0.0, 1.2), (0.4, 2.5)];
/// Value and standard deviation of each state for an unknown pack.
const PRIOR: [(f32, f32); N] = [
    (0.5, 0.08),
    (0.0, 0.015),
    (0.2, 0.1),
    (0.0, 0.0),
    (1.0, 0.25),
];
/// Charge current of an unknown supply and its standard deviation (A). The charger asks for 2 A.
const CHARGE_A: (f32, f32) = (2.0, 0.4);
/// Random drift of each state, as the standard deviation after one hour.
const DRIFT: Vector = [0.002, 0.0, 0.005, 0.02, 0.01];

/// Open-circuit voltage at every 5% of charge: the mean of three cells that people put in holders
/// like this one, the LG M50 (Chen 2020), Samsung 50E (Popp 2024) and Panasonic NCR18650B (von
/// Bülow 2023). They differ by about 45 mV near full and 90 mV near empty, which limits the
/// absolute accuracy.
const OCV: [f32; 21] = [
    2.649, 3.148, 3.298, 3.400, 3.472, 3.517, 3.565, 3.604, 3.641, 3.677, 3.720, 3.768, 3.813,
    3.862, 3.909, 3.958, 4.005, 4.047, 4.080, 4.122, 4.191,
];

/// Time constant of the polarization (s), and the resistance it adds in the end. It belongs to the
/// cells. The wiring and contacts, most of [`RES`], have none.
const POL_TAU_S: f32 = 1500.0;
const POL_OHM: f32 = 0.05;
/// Slowly varying error of the cell model (V). The polarization state absorbs it.
const MODEL_ERROR_V: f32 = 0.015;
/// Noise of one voltage sample, after the 2:1 divider (V).
const SAMPLE_NOISE_V: f32 = 0.01;
/// Relative error of a modeled current, and how long it stays wrong in the same direction (s).
const CURRENT_ERROR: f32 = 0.15;
const CURRENT_ERROR_TAU_S: f32 = 600.0;

const CHARGE_V: f32 = CHARGE_VOLTAGE_MV as f32 / 1000.0;
/// While charging above this voltage, the current falls by about this much per square-root second.
const TAPER_V: f32 = CHARGE_V - 0.05;
const TAPER_DRIFT_A: f32 = 0.02;
/// Resting voltage once the charger stops at its termination current.
const FULL_REST_V: f32 = CHARGE_V - 0.03;
const TERMINATION_A: f32 = CHARGE_TERMINATION_MA as f32 / 1000.0;
/// The charger never holds less than its termination current. After this many seconds at half of
/// it, charging has finished.
const FINISHED_A: f32 = TERMINATION_A / 2.0;
const FINISHED_S: f32 = 60.0;
const SAMPLE_S: f32 = ADC_SAMPLE_INTERVAL_MS as f32 / 1000.0;
/// For this long after that, the voltage still settles and takes the estimate of the charge along.
const SETTLED_S: f32 = 3600.0;
/// A larger change than this is no settling. The bulb must have run on battery for a while.
const SETTLING: f32 = 0.03;
/// Range in which a finished charge may redefine "full", which absorbs meter and cell error.
const FULL_SOC: (f32, f32) = (0.65, 0.96);

/// This close to full, an idle battery and a finished charger look alike.
const FULL_MARGIN: f32 = 0.1;
/// A charger can stop from this far below the expected full charge, which cells differ in.
const STOP_MARGIN: f32 = 0.2;

/// Squared error, relative to the expected variance, beyond which a sample does not fit (4 sigma).
const MISFIT: f32 = 16.0;
/// Samples in a row that fit neither supply before the charge is read from the voltage again.
const MISFIT_SAMPLES: u8 = 10;
/// Log-likelihood a change of supply has to earn before it is believed.
const SWITCH_COST: f32 = 15.0;
/// The same for a charger that stops, which every charge ends with. It only happens near full.
const STOP_COST: f32 = 4.0;
/// The same for a charger that starts, or whose supply suddenly provides another current. It has to
/// cost something, or it would explain every step that the LEDs cause on battery.
const CHARGER_COST: f32 = 8.0;
const SUPPLY_CHANGE_A: f32 = 0.7;
/// The same for a charge level that was wrong all along, once a computer disappears.
const REREAD_COST: f32 = 4.0;
/// The charger stops at its termination current, which the estimate can be this far above (A).
/// With more current than that, a sudden drop of the voltage means that it was unplugged.
const STOP_BELOW_A: f32 = 2.0 * TERMINATION_A;
/// Uncertainty of the current of a charger that has stopped (A).
const STOPPED_A: f32 = 0.02;
/// The same for a battery contact that suddenly gets better or worse.
const CONTACT_COST: f32 = 5.0;
/// Added uncertainty of the resistance when somebody plugs the bulb in, because handling it moves
/// the battery contacts (ohm).
const HANDLING_OHM: f32 = 0.09;
/// Added uncertainty of the charge after an unknown time without power.
const RESTART_ERROR: f32 = 0.05;
/// Voltage error of the charger and meter. This close to [`CHARGE_V`] the current already falls.
const METER_ERROR_V: f32 = 0.015;
/// Uncertainty of the charge current above which there is no time to full, in A or relative to it.
const CHARGE_CURRENT_DOUBT: f32 = 0.35;
/// Error left after the first correction that means the cells were swapped. Near empty the voltage
/// curve is so steep that very different cells can still pass for the old ones.
const RESTART_MISMATCH_V: f32 = 0.03;
/// Error left after a correction that means that a change of supply or contacts does not explain the
/// sample. Small cells settle by almost as much in the first minute.
const EXPLAINED_V: f32 = 0.06;

const BATTERY: usize = 0;
const USB: usize = 1;

/// Size of an encoded [`GaugeCheckpoint`].
pub const GAUGE_CHECKPOINT_BYTES: usize = 4 * (N + N * (N + 1) / 2 + 1) + 2;

/// Flags in the second to last byte of a checkpoint.
const ON_USB: u8 = 1;
const FINISHED: u8 = 2;
/// Set since the load model uses measured currents. It used to assume about twice as much, which
/// makes the older resistance and capacity useless.
const MEASURED_LOAD: u8 = 4;
/// The upper five bits hold the remaining rise in mV, zero when no rise is required.
const RISE_SHIFT: u8 = 3;

/// Everything the gauge has learned, for storage in RTC memory or flash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GaugeCheckpoint(pub [u8; GAUGE_CHECKPOINT_BYTES]);

/// One voltage sample and what the bulb drew around it.
#[derive(Debug, Clone, Copy)]
pub struct GaugeSample {
    /// Battery voltage (V).
    pub volts: f32,
    /// Load at the moment of the sample (A).
    pub load_a: f32,
    /// Mean load since the previous sample (A).
    pub mean_load_a: f32,
    /// Time since the previous sample (s).
    pub elapsed_s: f32,
    /// A computer is attached, so USB power is certainly present.
    pub usb_host: bool,
}

/// One estimate of the pack and its covariance.
#[derive(Debug, Clone, Copy)]
struct Estimate {
    x: Vector,
    p: Matrix,
}

impl Estimate {
    fn new() -> Self {
        let mut estimate = Self {
            x: PRIOR.map(|(value, _)| value),
            p: [[0.0; N]; N],
        };
        for i in 0..N {
            estimate.loosen(i);
        }
        estimate.start_charging();
        estimate
    }

    /// False if rounding or a bad checkpoint broke the estimate. It would not recover by itself.
    fn is_usable(&self) -> bool {
        (0..N).all(|i| {
            let (min, max) = LIMITS[i];
            (min..=max).contains(&self.x[i]) && self.p[i][i] >= 0.0
        })
    }

    /// Keep the value of state `i` but not the confidence in it.
    fn loosen(&mut self, i: usize) {
        for j in 0..N {
            self.p[i][j] = 0.0;
            self.p[j][i] = 0.0;
        }
        self.p[i][i] = PRIOR[i].1 * PRIOR[i].1;
    }

    fn forget(&mut self, i: usize) {
        self.x[i] = PRIOR[i].0;
        self.loosen(i);
    }

    /// An unknown current now flows into the cells.
    fn start_charging(&mut self) {
        let (amps, error) = CHARGE_A;
        self.x[CHG] = amps * self.x[RES];
        for j in 0..N {
            let shared = amps * self.p[RES][j];
            self.p[CHG][j] = shared;
            self.p[j][CHG] = shared;
        }
        let own = error * self.x[RES];
        self.p[CHG][CHG] = amps * amps * self.p[RES][RES] + own * own;
    }

    /// The supply provides a different current than before.
    fn change_charging(&mut self) {
        self.loosen(CHG);
        let error = SUPPLY_CHANGE_A * self.x[RES];
        self.p[CHG][CHG] = error * error;
    }

    /// The charger has just stopped. The voltage falls by the drop across the resistance at once.
    fn stop_charging(&mut self) {
        self.forget(CHG);
        let error = STOPPED_A * self.x[RES];
        self.p[CHG][CHG] = error * error;
    }

    /// Somebody has just plugged the bulb in.
    fn plug_in(&mut self) {
        self.p[RES][RES] += HANDLING_OHM * HANDLING_OHM;
        self.start_charging();
    }

    /// Current into the cells on USB power (A).
    fn charge_current(&self) -> f32 {
        self.x[CHG] / self.x[RES]
    }

    /// Variance of [`Self::charge_current`].
    fn charge_current_variance(&self) -> f32 {
        let amps = self.charge_current();
        let volts_squared =
            self.p[CHG][CHG] - 2.0 * amps * self.p[CHG][RES] + amps * amps * self.p[RES][RES];
        volts_squared.max(0.0) / (self.x[RES] * self.x[RES])
    }

    /// Take the charge from the voltage alone. The pack may be a different one.
    fn read_from_voltage(&mut self, supply: usize, sample: &GaugeSample) {
        for i in [SOC, POL] {
            self.forget(i);
        }
        for i in [RES, DRAIN] {
            self.loosen(i);
        }
        self.start_charging();
        self.x[SOC] = charge_at(sample.volts + self.drop(supply, sample.load_a));
    }

    /// Voltage lost across the resistance, negative while charging. USB power takes over the load.
    fn drop(&self, supply: usize, load_a: f32) -> f32 {
        if supply == USB {
            -self.x[CHG]
        } else {
            load_a * self.x[RES]
        }
    }

    /// Advance the model by the time since the previous sample.
    fn predict(&mut self, supply: usize, sample: &GaugeSample, capacity_ah: f32) {
        let dt = sample.elapsed_s;
        let [_, pol, res, _, drain] = self.x;
        let per_amp = dt / (3600.0 * capacity_ah);
        let settle = dt / (POL_TAU_S + dt);
        let drop = self.drop(supply, sample.mean_load_a);
        let amps = drop / res;

        self.x[SOC] -= drain * amps * per_amp;
        self.x[POL] += settle * (-amps * POL_OHM - pol);

        let mut f: Matrix = from_fn(|i, j| if i == j { 1.0 } else { 0.0 });
        f[SOC][DRAIN] = -amps * per_amp;
        f[POL][POL] = 1.0 - settle;
        if supply == USB {
            f[SOC][CHG] = drain * per_amp / res;
            f[SOC][RES] = drain * per_amp * amps / res;
            f[POL][CHG] = settle * POL_OHM / res;
            f[POL][RES] = settle * POL_OHM * amps / res;
        }
        let fp: Matrix = from_fn(|i, j| (0..N).map(|k| f[i][k] * self.p[k][j]).sum());
        self.p = from_fn(|i, j| (0..N).map(|k| fp[i][k] * f[j][k]).sum());

        for (i, drift) in DRIFT.iter().enumerate() {
            // A charger that has stopped stays that way. Doubting it would slowly favor the
            // battery, which fits a steady voltage just as well.
            if i != CHG || self.charge_current() > FINISHED_A {
                self.p[i][i] += drift * drift * dt / 3600.0;
            }
        }
        let soc_error = CURRENT_ERROR * amps * per_amp;
        self.p[SOC][SOC] += soc_error * soc_error * (1.0 + CURRENT_ERROR_TAU_S / dt.max(1.0));
        self.p[POL][POL] += MODEL_ERROR_V * MODEL_ERROR_V * settle * (2.0 - settle);
        if sample.volts > TAPER_V && self.charge_current() > FINISHED_A {
            let drift = TAPER_DRIFT_A * res;
            self.p[CHG][CHG] += drift * drift * dt;
        }
        self.clamp();
    }

    fn usb_voltage(&self) -> f32 {
        open_circuit(self.x[SOC]).0 + self.x[POL] + self.x[CHG]
    }

    /// Difference between the sample and the voltage this estimate expects.
    fn error(&self, supply: usize, sample: &GaugeSample) -> f32 {
        sample.volts
            - (open_circuit(self.x[SOC]).0 + self.x[POL] - self.drop(supply, sample.load_a))
    }

    /// Correct the estimate with the sample, unless it is a [`MISFIT`]. Returns its log-likelihood
    /// and squared error relative to the expected variance.
    fn correct(&mut self, supply: usize, sample: &GaugeSample, full_soc: f32) -> (f32, f32) {
        let slope = open_circuit(self.x[SOC]).1;
        let gradient = if supply == USB {
            [slope, 1.0, 0.0, 1.0, 0.0]
        } else {
            [slope, 1.0, -sample.load_a, 0.0, 0.0]
        };
        let error = self.error(supply, sample);
        let (change, variance) = self.sensitivity(&gradient, SAMPLE_NOISE_V * SAMPLE_NOISE_V);
        let misfit = error * error / variance;
        if misfit <= MISFIT {
            let drain = (self.x[DRAIN], self.p[DRAIN][DRAIN]);
            self.shift(&change, variance, error);
            if supply == BATTERY && self.x[SOC] > full_soc - FULL_MARGIN {
                // On a finished charger the voltage would teach it a pack that never empties.
                (self.x[DRAIN], self.p[DRAIN][DRAIN]) = drain;
            }
        }
        if supply == USB && self.x[CHG] < 0.0 {
            // The charger cannot discharge the cells. Hold its current at zero and let the other
            // states explain the rest.
            let (change, variance) = self.sensitivity(&[0.0, 0.0, 0.0, 1.0, 0.0], 1e-6);
            self.shift(&change, variance, -self.x[CHG]);
        }
        self.clamp();
        (-0.5 * (misfit.min(MISFIT) + ln(variance)), misfit)
    }

    /// Covariance of every state with a measurement, and the variance of that measurement.
    fn sensitivity(&self, gradient: &Vector, noise: f32) -> (Vector, f32) {
        let change: Vector =
            core::array::from_fn(|i| (0..N).map(|j| self.p[i][j] * gradient[j]).sum());
        let variance = noise + (0..N).map(|i| change[i] * gradient[i]).sum::<f32>();
        (change, variance)
    }

    fn shift(&mut self, change: &Vector, variance: f32, error: f32) {
        for i in 0..N {
            self.x[i] += change[i] * error / variance;
            for j in 0..N {
                self.p[i][j] -= change[i] * change[j] / variance;
            }
        }
    }

    fn clamp(&mut self) {
        for (x, (min, max)) in self.x.iter_mut().zip(LIMITS) {
            *x = x.clamp(min, max);
        }
    }
}

/// Tracks the charge of the pack from one voltage sample per second.
#[derive(Debug, Clone)]
pub struct FuelGauge {
    /// The best estimate assuming [`BATTERY`] or [`USB`] power.
    estimates: [Estimate; 2],
    /// Log-likelihood of each supply relative to the leader.
    scores: [f32; 2],
    leader: usize,
    usb_host: bool,
    started: bool,
    /// The next sample is the first after an unknown time without power.
    restored: bool,
    misfits: u8,
    /// The last sample looked like a change of the battery contacts.
    odd: bool,
    capacity_ah: f32,
    /// State of charge at which the charger stops.
    full_soc: f32,
    /// Seconds between observations below the finish threshold.
    stopped_s: Option<f32>,
    /// Starting on USB, a steady voltage could equally well be a full, resting pack.
    usb_target_v: Option<f32>,
    percent: Option<u8>,
}

impl FuelGauge {
    pub fn new(capacity_mah: u16) -> Self {
        Self {
            estimates: [Estimate::new(); 2],
            scores: [0.0, -SWITCH_COST],
            leader: BATTERY,
            usb_host: false,
            started: false,
            restored: false,
            misfits: 0,
            odd: false,
            capacity_ah: amp_hours(capacity_mah),
            full_soc: charge_at(FULL_REST_V),
            stopped_s: None,
            usb_target_v: None,
            percent: None,
        }
    }

    /// Continue from `checkpoint` right after a timed sleep. `None` if it is not usable.
    pub fn resume(capacity_mah: u16, checkpoint: &GaugeCheckpoint) -> Option<Self> {
        let (values, flags) = checkpoint.0.split_at(GAUGE_CHECKPOINT_BYTES - 2);
        let mut values = values
            .as_chunks()
            .0
            .iter()
            .map(|&bytes| f32::from_le_bytes(bytes));
        let mut next = || values.next().filter(|v| v.is_finite());

        let mut gauge = Self::new(capacity_mah);
        let mut estimate = Estimate::new();
        for x in &mut estimate.x {
            *x = next()?;
        }
        for i in 0..N {
            for j in 0..=i {
                let value = next()?;
                estimate.p[i][j] = value;
                estimate.p[j][i] = value;
            }
        }
        if flags[0] & MEASURED_LOAD == 0 {
            for i in [POL, RES, DRAIN] {
                estimate.forget(i);
            }
            estimate.start_charging();
        }
        if !estimate.is_usable() {
            return None;
        }
        gauge.full_soc = next().filter(|v| (FULL_SOC.0..=FULL_SOC.1).contains(v))?;
        gauge.leader = usize::from(flags[0] & ON_USB);
        if flags[0] & FINISHED != 0 {
            gauge.stopped_s = Some(FINISHED_S);
        }
        let remaining_mv = flags[0] >> RISE_SHIFT;
        if remaining_mv != 0 {
            gauge.usb_target_v = Some(estimate.usb_voltage() + f32::from(remaining_mv) / 1000.0);
        }
        gauge.percent = Some(flags[1]).filter(|&percent| percent <= 100);
        gauge.estimates = [estimate; 2];
        gauge.scores = [-SWITCH_COST; 2];
        gauge.scores[gauge.leader] = 0.0;
        gauge.started = true;
        Some(gauge)
    }

    /// Continue from `checkpoint` after an unknown time without power, in which the cells may
    /// have been used, charged or replaced. The first sample decides whether it still applies.
    pub fn restore(capacity_mah: u16, checkpoint: &GaugeCheckpoint) -> Option<Self> {
        let mut gauge = Self::resume(capacity_mah, checkpoint)?;
        for estimate in &mut gauge.estimates {
            estimate.p[SOC][SOC] += RESTART_ERROR * RESTART_ERROR;
            estimate.loosen(POL);
        }
        // The bulb may have been plugged in or unplugged while it was off.
        gauge.scores = [0.0; 2];
        if !gauge.charge_finished() {
            gauge.estimates[USB].plug_in();
        }
        gauge.restored = true;
        gauge.misfits = MISFIT_SAMPLES - 1;
        Some(gauge)
    }

    pub fn checkpoint(&self) -> GaugeCheckpoint {
        let Estimate { x, p } = &self.estimates[self.leader];
        let lower = (0..N).flat_map(|i| p[i][..=i].iter());
        let values = x.iter().chain(lower).chain([&self.full_soc]);
        let mut bytes = [0; GAUGE_CHECKPOINT_BYTES];
        for (slot, value) in bytes.as_chunks_mut().0.iter_mut().zip(values) {
            *slot = value.to_le_bytes();
        }
        let finished = if self.charge_finished() { FINISHED } else { 0 };
        bytes[GAUGE_CHECKPOINT_BYTES - 2] = self.leader as u8 | finished | MEASURED_LOAD;
        if let Some(target) = self.usb_target_v {
            let remaining_mv = (target - self.estimates[USB].usb_voltage()) * 1000.0;
            bytes[GAUGE_CHECKPOINT_BYTES - 2] |=
                ((remaining_mv + 0.5) as u8).clamp(1, 31) << RISE_SHIFT;
        }
        bytes[GAUGE_CHECKPOINT_BYTES - 1] = self.percent.unwrap_or(u8::MAX);
        GaugeCheckpoint(bytes)
    }

    /// Use a new rated capacity, and learn again how it compares with the real one.
    pub fn set_capacity(&mut self, capacity_mah: u16) {
        self.capacity_ah = amp_hours(capacity_mah);
        for estimate in &mut self.estimates {
            estimate.forget(DRAIN);
        }
    }

    /// Read the charge from the next sample's voltage, because the voltage scale changed.
    pub fn recalibrate(&mut self) {
        self.started = false;
        self.full_soc = charge_at(FULL_REST_V);
        self.stopped_s = None;
        self.odd = false;
    }

    /// Process one sample. `empty_mv` is the voltage at which the bulb shuts down.
    pub fn update(&mut self, sample: &GaugeSample, empty_mv: u16) {
        if !self.estimates.iter().all(Estimate::is_usable) {
            let capacity_ah = self.capacity_ah;
            *self = Self::new(0);
            self.capacity_ah = capacity_ah;
        }
        // An inconclusive current pauses an unconfirmed stop. The next low reading
        // counts for one normal sample, since we cannot date the fall during sleep.
        let paused = sample.elapsed_s > SAMPLE_S
            && self.stopped_s.is_some()
            && !self.charge_finished()
            && self.estimates[USB].charge_current() >= FINISHED_A;
        let host_left = self.usb_host && !sample.usb_host;
        self.follow_usb_host(sample.usb_host);
        if !self.started {
            self.started = true;
            self.read_from_voltage(sample);
        }

        // Each supply keeps the likelier of two histories: it was already in use, or the bulb
        // switched to it from the leader just now.
        let mut switched = self.estimates[self.leader];
        if self.leader == BATTERY {
            switched.plug_in();
        }
        // What it costs to read the charge on battery from the voltage again.
        let reread = if core::mem::take(&mut self.restored) {
            Some(0.0)
        } else if host_left {
            Some(REREAD_COST)
        } else {
            None
        };
        let mut fits = false;
        for supply in [BATTERY, USB] {
            if supply == BATTERY && sample.usb_host {
                continue;
            }
            let run = |mut estimate: Estimate, score: f32| {
                estimate.predict(supply, sample, self.capacity_ah);
                let (likelihood, misfit) = estimate.correct(supply, sample, self.full_soc);
                (estimate, score + likelihood, misfit)
            };
            let mut best = run(self.estimates[supply], self.scores[supply]);
            // Something happened just now. That has to explain the sample, not only come closer.
            let better = |estimate: Estimate, score: f32, best: &(Estimate, f32, f32)| {
                let new = run(estimate, score);
                let explains = new.0.error(supply, sample).abs() < EXPLAINED_V;
                (explains && new.1 > best.1).then_some(new)
            };
            if supply != self.leader {
                // A full bulb could have been unplugged at any point in sleep.
                // For a rare event, the odds grow with the number of missed sample
                // periods. Apply that prior only to a new transition, never to an
                // existing battery history or to the voltage evidence itself.
                let mut score = -SWITCH_COST;
                if supply == BATTERY && self.charge_finished() && sample.elapsed_s > SAMPLE_S {
                    let gap = sample
                        .elapsed_s
                        .min(crate::MAX_WAKE_INTERVAL_MS as f32 / 1000.0);
                    score += ln(gap / SAMPLE_S);
                }
                best = better(switched, score, &best).unwrap_or(best);
            } else if supply == BATTERY {
                // The rest voltage stays the same, so the charge did not change either. This cannot be
                // better, and need not be tried, unless the sample fits badly.
                let mut contact = self.estimates[BATTERY];
                contact.loosen(RES);
                let new = (best.2 > 2.0 * CONTACT_COST)
                    .then(|| better(contact, self.scores[BATTERY] - CONTACT_COST, &best))
                    .flatten();
                // A single odd sample is noise.
                let odd_before = core::mem::replace(&mut self.odd, new.is_some());
                best = new.filter(|_| odd_before).unwrap_or(best);
            }
            let charging = self.estimates[USB];
            if supply == USB
                && (FINISHED_A..STOP_BELOW_A).contains(&charging.charge_current())
                && charging.x[SOC] > self.full_soc - STOP_MARGIN
            {
                let mut stopped = charging;
                stopped.stop_charging();
                best = better(stopped, self.scores[USB] - STOP_COST, &best).unwrap_or(best);
            }
            if supply == USB && best.2 > MISFIT {
                let mut changed = charging;
                changed.change_charging();
                best = better(changed, self.scores[USB] - CHARGER_COST, &best).unwrap_or(best);
            }
            // Other cells, or a level that was wrong before, explain the voltage as well as a
            // charger does. Let both compete.
            let off = best.2 > MISFIT || best.0.error(BATTERY, sample).abs() > RESTART_MISMATCH_V;
            if let (Some(cost), BATTERY, true) = (reread, supply, off) {
                best = (best.0, -cost, 0.0);
                best.0.read_from_voltage(BATTERY, sample);
                self.odd = false;
            }
            (self.estimates[supply], self.scores[supply]) = (best.0, best.1);
            fits |= best.2 <= MISFIT;
        }
        self.leader = usize::from(self.scores[USB] > self.scores[BATTERY]);
        if self.leader == USB {
            self.odd = false;
        }
        let top = self.scores[self.leader];
        self.scores = self.scores.map(|score| score - top);

        self.misfits = if fits { 0 } else { self.misfits + 1 };
        if self.misfits >= MISFIT_SAMPLES {
            self.read_from_voltage(sample);
        }
        // Without a preceding battery reading there was no observable plug-in step. Require
        // a rise above sample noise in the filtered voltage before trusting the current.
        if self.leader == BATTERY
            || self
                .usb_target_v
                .is_some_and(|v| self.estimates[USB].usb_voltage() >= v)
        {
            self.usb_target_v = None;
        }
        self.note_finished_charge(if paused { SAMPLE_S } else { sample.elapsed_s });
        self.refresh_percent(empty_mv);
    }

    fn follow_usb_host(&mut self, usb_host: bool) {
        if usb_host {
            if self.leader == BATTERY {
                self.estimates[USB] = self.estimates[BATTERY];
                self.estimates[USB].plug_in();
                self.leader = USB;
            }
            self.scores = [f32::MIN, 0.0];
        } else if self.usb_host {
            // Most likely unplugged, but a sleeping computer still supplies power.
            self.estimates[BATTERY] = self.estimates[USB];
            self.scores = [0.0, -1.0];
            self.leader = BATTERY;
        }
        self.usb_host = usb_host;
    }

    /// Start over from the voltage alone.
    fn read_from_voltage(&mut self, sample: &GaugeSample) {
        self.odd = false;
        self.stopped_s = None;
        self.usb_target_v = (self.leader == USB).then_some(sample.volts + 3.0 * SAMPLE_NOISE_V);
        self.estimates[1 - self.leader] = self.estimates[self.leader];
        for supply in [BATTERY, USB] {
            self.estimates[supply].read_from_voltage(supply, sample);
        }
        self.scores[1 - self.leader] = if self.usb_host {
            f32::MIN
        } else {
            -SWITCH_COST
        };
        self.misfits = 0;
    }

    /// The charge at which the charger stops is 100%, whatever the voltage reads there.
    fn note_finished_charge(&mut self, elapsed_s: f32) {
        let estimate = &self.estimates[self.leader];
        let amps = estimate.charge_current();
        if self.leader == BATTERY || amps > TERMINATION_A {
            self.stopped_s = None;
        } else if amps < FINISHED_A || self.charge_finished() {
            // The first low reading tells us nothing about when during sleep charging stopped.
            let Some(previous) = self.stopped_s else {
                self.stopped_s = Some(0.0);
                return;
            };
            let seconds = previous + elapsed_s;
            self.stopped_s = Some(seconds.min(SETTLED_S));
            let soc = estimate.x[SOC];
            let just_now = previous < FINISHED_S && seconds >= FINISHED_S;
            let settling = previous >= FINISHED_S
                && seconds <= SETTLED_S
                && previous < SETTLED_S
                && soc > self.full_soc - SETTLING;
            if (just_now || settling) && soc > FULL_SOC.0 {
                self.full_soc = soc.min(FULL_SOC.1);
            }
        }
    }

    /// RTC stores tenths of a second plus one, reserving zero for old records or no observation.
    pub(crate) fn stop_timer(&self) -> u16 {
        self.stopped_s.map_or(0, |s| (s * 10.0) as u16 + 1)
    }

    pub(crate) fn resume_stop_timer(&mut self, timer: u16) {
        if let Some(ticks) = timer.checked_sub(1).filter(|_| self.on_usb_power()) {
            self.stopped_s = Some((f32::from(ticks) / 10.0).min(SETTLED_S));
        }
    }

    fn usable_charge(&self, empty_mv: u16) -> (f32, f32) {
        let empty = charge_at(f32::from(empty_mv) / 1000.0).min(self.full_soc - 0.05);
        (
            (self.estimates[self.leader].x[SOC] - empty).max(0.0),
            self.full_soc - empty,
        )
    }

    fn refresh_percent(&mut self, empty_mv: u16) {
        let (left, full) = self.usable_charge(empty_mv);
        let exact = (100.0 * left / full).min(100.0);
        // Without some hysteresis the display flickers between two values.
        if self
            .percent
            .is_none_or(|shown| !(-0.75..=0.75).contains(&(exact - f32::from(shown))))
        {
            self.percent = Some((exact + 0.5) as u8);
        }
    }

    /// Charge left before the bulb shuts down, as a share of what a full charge provides.
    pub fn percent(&self) -> u8 {
        self.percent.unwrap_or(0)
    }

    /// True once the charger has stopped, until the bulb runs on battery or charges again.
    pub fn charge_finished(&self) -> bool {
        self.stopped_s.is_some_and(|s| s >= FINISHED_S)
    }

    /// True while USB powers the bulb, whether or not the battery is still charging.
    pub fn on_usb_power(&self) -> bool {
        self.leader == USB
    }

    /// Minutes until the bulb shuts down at a steady `load_a`.
    pub fn runtime_mins(&self, empty_mv: u16, load_a: f32) -> u16 {
        let load_a = load_a.max(ACTIVE_A);
        (60.0 * self.remaining_ah(empty_mv, load_a, load_a) / load_a) as u16
    }

    fn remaining_ah(&self, empty_mv: u16, load_a: f32, mean_a: f32) -> f32 {
        let [soc, _, res, _, drain] = self.estimates[self.leader].x;
        // The bulb watches the voltage under load, so a heavy load leaves more charge unused.
        let empty = charge_at(f32::from(empty_mv) / 1000.0 + load_a * res + mean_a * POL_OHM);
        (soc - empty).max(0.0) * self.capacity_ah / drain
    }

    /// Assume no further use after disconnect. Voltage is sampled awake, but slow
    /// polarization follows the average current over many wake windows.
    pub(crate) fn standby_mins(&self, empty_mv: u16, grace_ms: u64, interval_ms: u64) -> u16 {
        let duty = BLE_WAKE_WINDOW_MS as f32 / (interval_ms + BLE_WAKE_WINDOW_MS) as f32;
        let mean_a = LIGHT_SLEEP_A + duty * (ACTIVE_A - LIGHT_SLEEP_A);
        let left = self.remaining_ah(empty_mv, ACTIVE_A, mean_a) * 60.0;
        let grace = grace_ms as f32 / 60_000.0;
        // A nearly empty pack may not last through the initial active period.
        let active = grace.min(left / ACTIVE_A);
        (active + (left - active * ACTIVE_A).max(0.0) / mean_a) as u16
    }

    /// Minutes until the charger stops, `0` once it has. `None` on battery, and while the charge
    /// current is still uncertain.
    pub fn full_in_mins(&self) -> Option<u16> {
        const STEPS: u8 = 12;
        if self.leader != USB {
            return None;
        }
        // The displayed level can still round to 100% when a new charge starts.
        if self.charge_finished() {
            return Some(0);
        }
        let charging = &self.estimates[USB];
        let [soc, pol, res, _, drain] = charging.x;
        let amps = self.known_charge_current()?;
        // The current stays the same until the cells reach the charge voltage, then falls as they
        // fill up. Both depend on how much the voltage still rises, not on its absolute value,
        // which differs between cells by more than what is left at the end.
        let start_v = open_circuit(soc).0;
        let constant_v = (CHARGE_V - METER_ERROR_V - (start_v + pol + amps * res)).max(0.0);
        let settled_res = res + POL_OHM;
        let taper_v = (amps - TERMINATION_A) * settled_res;
        let step = (charge_at(start_v + constant_v + taper_v) - soc).max(0.0) / f32::from(STEPS);
        let hours: f32 = (0..STEPS)
            .map(|i| {
                let risen_v = open_circuit(soc + step * (f32::from(i) + 0.5)).0 - start_v;
                let fallen_a = (risen_v - constant_v).max(0.0) / settled_res;
                step / (amps - fallen_a).max(TERMINATION_A)
            })
            .sum::<f32>()
            * self.capacity_ah
            / drain;
        // Not full yet, whatever the rounding says. The cast saturates.
        Some(((60.0 * hours) as u16).clamp(1, u16::MAX - 1))
    }

    /// Learned resistance of the pack and its wiring.
    pub fn resistance_mohm(&self) -> u16 {
        (1000.0 * self.estimates[self.leader].x[RES]) as u16
    }

    // Require both limits. The absolute one rejects the charger's rated-current prior,
    // and the relative one matters most as the current tapers toward termination.
    fn known_charge_current(&self) -> Option<f32> {
        let estimate = &self.estimates[USB];
        let amps = estimate.charge_current();
        let limit = CHARGE_CURRENT_DOUBT * amps.min(1.0);
        (self.on_usb_power()
            && self.usb_target_v.is_none()
            && amps >= TERMINATION_A
            && estimate.charge_current_variance() <= limit * limit)
            .then_some(amps)
    }

    /// Report zero only for a confirmed stop. The raw model also carries an unobserved prior.
    pub fn reported_charge_ma(&self) -> Option<u16> {
        if self.charge_finished() {
            Some(0)
        } else {
            self.known_charge_current()
                .map(|amps| (1000.0 * amps) as u16)
        }
    }

    /// Learned charge current, zero on battery power.
    pub fn charge_current_ma(&self) -> u16 {
        if self.leader == USB {
            (1000.0 * self.estimates[USB].charge_current()) as u16
        } else {
            0
        }
    }

    /// Learned capacity. It includes any error of the load model, which is what runtime needs.
    pub fn learned_capacity_mah(&self) -> u16 {
        (1000.0 * self.capacity_ah / self.estimates[self.leader].x[DRAIN]) as u16
    }
}

fn amp_hours(capacity_mah: u16) -> f32 {
    f32::from(capacity_mah.max(500)) / 1000.0
}

/// Open-circuit voltage at `soc` and its slope (V per unit of charge).
fn open_circuit(soc: f32) -> (f32, f32) {
    let last = OCV.len() - 1;
    let position = soc * last as f32;
    let i = (position as usize).min(last - 1);
    let rise = OCV[i + 1] - OCV[i];
    (OCV[i] + rise * (position - i as f32), rise * last as f32)
}

/// State of charge at which the open-circuit voltage is `volts`.
fn charge_at(volts: f32) -> f32 {
    let last = OCV.len() - 1;
    let i = OCV[1..last].iter().take_while(|&&v| v < volts).count();
    let part = (volts - OCV[i]) / (OCV[i + 1] - OCV[i]);
    ((i as f32 + part) / last as f32).clamp(0.0, 1.0)
}

/// Natural logarithm of a positive number within 0.06, from the exponent bits of the float.
/// `core` has no logarithm, and comparing likelihoods does not need a better one.
fn ln(x: f32) -> f32 {
    (x.to_bits() as f32 / (1u32 << 23) as f32 - 127.0) * core::f32::consts::LN_2
}

fn from_fn(value: impl Fn(usize, usize) -> f32) -> Matrix {
    core::array::from_fn(|i| core::array::from_fn(|j| value(i, j)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(volts: f32, usb_host: bool) -> GaugeSample {
        GaugeSample {
            volts,
            usb_host,
            elapsed_s: 1.0,
            load_a: 0.2,
            mean_load_a: 0.2,
        }
    }

    #[test]
    fn usb_start_needs_evidence_of_charging_even_across_a_restart() {
        let mut gauge = FuelGauge::new(5000);
        for _ in 0..300 {
            gauge.update(&sample(3.8, true), 3200);
        }
        let mut gauge = FuelGauge::resume(5000, &gauge.checkpoint()).unwrap();
        assert_eq!(
            (gauge.reported_charge_ma(), gauge.full_in_mins()),
            (None, None)
        );
        for second in 1..=600 {
            if second % 30 == 0 {
                gauge = FuelGauge::resume(5000, &gauge.checkpoint()).unwrap();
            }
            gauge.update(&sample(3.8 + second as f32 * 0.0001, true), 3200);
        }
        assert!(gauge.reported_charge_ma().is_some());
        assert!(gauge.full_in_mins().is_some());
    }

    #[test]
    fn uncertain_taper_is_not_a_time_or_current_reading() {
        let mut gauge = FuelGauge::new(5000);
        gauge.leader = USB;
        let e = &mut gauge.estimates[USB];
        e.loosen(CHG);
        e.x[CHG] = 0.25 * e.x[RES];
        e.p[CHG][CHG] = (0.15 * e.x[RES]).powi(2);
        e.p[RES][RES] = 0.0;
        assert_eq!(
            (gauge.reported_charge_ma(), gauge.full_in_mins()),
            (None, None)
        );
        gauge.estimates[USB].p[CHG][CHG] = 0.000001;
        assert_eq!(gauge.reported_charge_ma(), Some(250));
        assert!(gauge.full_in_mins().is_some());
    }

    #[test]
    fn sparse_samples_time_a_stop_only_after_the_first_low_reading() {
        let mut gauge = FuelGauge::new(5000);
        gauge.leader = USB;
        gauge.estimates[USB].stop_charging();
        gauge.estimates[USB].x[SOC] = 0.9;
        gauge.note_finished_charge(7200.0);
        gauge.note_finished_charge(29.5);
        let timer = gauge.stop_timer();
        let mut gauge = FuelGauge::resume(5000, &gauge.checkpoint()).unwrap();
        gauge.resume_stop_timer(timer);
        gauge.note_finished_charge(30.0);
        assert!(!gauge.charge_finished());
        gauge.note_finished_charge(1.0);
        assert_eq!(
            (gauge.reported_charge_ma(), gauge.full_in_mins()),
            (Some(0), Some(0))
        );
        assert_eq!(gauge.full_soc, 0.9);
        gauge.estimates[USB].x[SOC] = 0.89;
        gauge.note_finished_charge(1800.0);
        assert_eq!(gauge.full_soc, 0.89);
        gauge.estimates[USB].x[SOC] = 0.88;
        gauge.note_finished_charge(1800.0);
        assert_eq!(gauge.full_soc, 0.89);
        gauge.estimates[USB].start_charging();
        gauge.note_finished_charge(1.0);
        assert!(!gauge.charge_finished());
    }

    #[test]
    fn a_low_reading_after_an_inconclusive_current_resumes_the_timer() {
        let mut gauge = FuelGauge::new(5000);
        gauge.started = true;
        gauge.leader = USB;
        gauge.stopped_s = Some(29.0);
        let estimate = &mut gauge.estimates[USB];
        estimate.x[SOC] = 0.9;
        estimate.change_charging();
        estimate.x[CHG] = 0.75 * TERMINATION_A * estimate.x[RES];
        let mut wake = sample(open_circuit(0.9).0, true);
        wake.elapsed_s = 600.0;
        gauge.update(&wake, 3200);
        assert!(gauge.estimates[USB].charge_current() < FINISHED_A);
        assert_eq!(gauge.stopped_s, Some(30.0));
        wake.elapsed_s = 30.0;
        gauge.update(&wake, 3200);
        assert!(gauge.charge_finished());
    }

    #[test]
    fn unused_charger_state_cannot_pull_the_battery_estimate() {
        let mut e = Estimate::new();
        e.x[CHG] = -0.1;
        let resistance = e.x[RES];
        let volts = open_circuit(e.x[SOC]).0 - 0.2 * resistance;
        e.correct(BATTERY, &sample(volts, false), 0.95);
        assert_eq!(e.x[RES], resistance);
        assert_eq!(e.x[CHG], 0.0);
    }

    #[test]
    fn contact_evidence_is_local_to_one_battery_run() {
        let mut gauge = FuelGauge::new(5000);
        gauge.update(&sample(3.7, false), 3200);
        gauge.odd = true;
        gauge.update(&sample(4.1, true), 3200);
        assert!(!gauge.odd);
        gauge.odd = true;
        gauge.read_from_voltage(&sample(4.1, true));
        assert!(!gauge.odd);
        gauge.odd = true;
        gauge.recalibrate();
        assert!(!gauge.odd);
    }

    #[test]
    fn standby_near_cutoff_can_end_during_the_active_grace() {
        let mut gauge = FuelGauge::new(5000);
        let estimate = &mut gauge.estimates[BATTERY];
        estimate.x[SOC] = charge_at(3.2 + ACTIVE_A * estimate.x[RES]) + 0.0007;
        assert!((1..5).contains(&gauge.standby_mins(3200, 300_000, 30_000)));
        assert_eq!(gauge.standby_mins(3300, 300_000, 30_000), 0);
    }

    #[test]
    fn voltage_and_charge_convert_both_ways() {
        for step in 0..=100u8 {
            let soc = f32::from(step) / 100.0;
            assert!((charge_at(open_circuit(soc).0) - soc).abs() < 1e-3);
        }
        assert_eq!((charge_at(2.0), charge_at(5.0)), (0.0, 1.0));
    }

    #[test]
    fn fast_logarithm_is_close() {
        for x in [1e-6f32, 3e-4, 0.01, 0.7, 1.0, 40.0] {
            assert!((ln(x) - x.ln()).abs() < 0.07, "ln({x}) = {}", ln(x));
        }
    }

    #[test]
    fn checkpoints_from_before_the_measured_load_only_keep_the_level() {
        let mut gauge = FuelGauge::new(5000);
        gauge.estimates[BATTERY].x = [0.6, -0.01, 0.05, 1.4, 0.5];
        gauge.percent = Some(65);
        let mut old = gauge.checkpoint();
        assert!(FuelGauge::resume(5000, &old).is_none(), "0.05 ohm");
        old.0[GAUGE_CHECKPOINT_BYTES - 2] = 0;
        let gauge = FuelGauge::resume(5000, &old).unwrap();
        assert_eq!(gauge.estimates[BATTERY].x[SOC], 0.6);
        assert_eq!((gauge.percent(), gauge.learned_capacity_mah()), (65, 5000));
        assert_eq!(gauge.resistance_mohm(), 200);
    }

    #[test]
    fn damaged_checkpoints_are_refused() {
        let good = FuelGauge::new(5000).checkpoint();
        assert!(FuelGauge::resume(5000, &good).is_some());
        for value in [f32::NAN, -1.0, 7.0] {
            let mut bad = good;
            bad.0[..4].copy_from_slice(&value.to_le_bytes());
            assert!(FuelGauge::resume(5000, &bad).is_none());
        }
    }
}
