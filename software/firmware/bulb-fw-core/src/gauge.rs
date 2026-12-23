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

use bulb_core::{CHARGE_TERMINATION_MA, CHARGE_VOLTAGE_MV, CONTROLLER_ACTIVE_MA};

/// State of charge, `0..=1` of the rated capacity.
const SOC: usize = 0;
/// Slow voltage offset that builds up with current and fades over minutes (V).
const POL: usize = 1;
/// Resistance of the cells, holder, wiring and protection switch (ohm).
const RES: usize = 2;
/// Charge current on USB power (A). It is zero once the charger has finished.
const CHG: usize = 3;
/// How fast the pack empties compared with the configured capacity and modeled load.
const DRAIN: usize = 4;
const N: usize = 5;

type Vector = [f32; N];
type Matrix = [[f32; N]; N];

/// Plausible range of each state. Errors in the load model end up in the resistance, and from there
/// in the charge current, so that one goes well beyond the charger's 2 A.
const LIMITS: [(f32, f32); N] = [(0.0, 1.0), (-0.2, 0.2), (0.03, 0.5), (0.0, 3.0), (0.4, 2.5)];
/// Value and standard deviation of each state for an unknown pack.
const PRIOR: [(f32, f32); N] = [
    (0.5, 0.08),
    (0.0, 0.015),
    (0.1, 0.04),
    (1.2, 0.7),
    (1.0, 0.25),
];
/// Random drift of each state, as the standard deviation after one hour.
const DRIFT: Vector = [0.002, 0.0, 0.005, 0.1, 0.01];

/// Open-circuit voltage at every 5% of charge: the mean of four published lithium-ion cells
/// (Chen 2020, Ecker 2015, Kim 2011, Mohtat 2020). They differ by about 25 mV near full and
/// 90 mV near empty, which limits the absolute accuracy.
const OCV: [f32; 21] = [
    2.949, 3.265, 3.378, 3.453, 3.507, 3.560, 3.605, 3.643, 3.676, 3.705, 3.735, 3.767, 3.805,
    3.847, 3.896, 3.947, 3.995, 4.041, 4.083, 4.133, 4.200,
];

/// Time constant of the polarization (s), and its steady size relative to the resistive drop.
const POL_TAU_S: f32 = 900.0;
const POL_RATIO: f32 = 0.4;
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
/// The charger never holds less than its termination current. After this many samples at half of
/// it, charging has finished.
const FINISHED_A: f32 = TERMINATION_A / 2.0;
const FINISHED_SAMPLES: u8 = 60;
/// Range in which a finished charge may redefine "full", which absorbs meter and cell error.
const FULL_SOC: (f32, f32) = (0.8, 0.96);

/// This close to full, an idle battery and a finished charger look alike.
const FULL_MARGIN: f32 = 0.1;

/// Squared error, relative to the expected variance, beyond which a sample does not fit (4 sigma).
const MISFIT: f32 = 16.0;
/// Samples in a row that fit neither supply before the charge is read from the voltage again.
const MISFIT_SAMPLES: u8 = 10;
/// Log-likelihood a change of supply has to earn before it is believed.
const SWITCH_COST: f32 = 15.0;
/// Added uncertainty of the charge after an unknown time without power.
const RESTART_ERROR: f32 = 0.05;
/// Voltage error of the charger and meter. This close to [`CHARGE_V`] the current already falls.
const METER_ERROR_V: f32 = 0.015;
/// Uncertainty of the charge current above which there is no time to full, in A and relative to it.
const CHARGE_CURRENT_DOUBT: f32 = 0.35;
/// Error left after the first correction that means the cells were swapped. Near empty the voltage
/// curve is so steep that very different cells can still pass for the old ones.
const RESTART_MISMATCH_V: f32 = 0.03;

const BATTERY: usize = 0;
const USB: usize = 1;

/// Size of an encoded [`GaugeCheckpoint`].
pub const GAUGE_CHECKPOINT_BYTES: usize = 4 * (N + N * (N + 1) / 2 + 1) + 2;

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

    /// Take the charge from the voltage alone. The pack may be a different one.
    fn read_from_voltage(&mut self, supply: usize, sample: &GaugeSample) {
        for i in [SOC, POL] {
            self.forget(i);
        }
        for i in [RES, CHG, DRAIN] {
            self.loosen(i);
        }
        let amps = self.current(supply, sample.load_a);
        self.x[SOC] = charge_at(sample.volts + amps * self.x[RES]);
    }

    /// Current leaving the cells (A). USB power takes over the whole load.
    fn current(&self, supply: usize, load_a: f32) -> f32 {
        if supply == USB {
            -self.x[CHG]
        } else {
            load_a
        }
    }

    /// Advance the model by the time since the previous sample.
    fn predict(&mut self, supply: usize, sample: &GaugeSample, capacity_ah: f32) {
        let dt = sample.elapsed_s;
        let amps = self.current(supply, sample.mean_load_a);
        let [_, pol, res, _, drain] = self.x;
        let per_amp = dt / (3600.0 * capacity_ah);
        let settle = dt / (POL_TAU_S + dt);

        self.x[SOC] -= drain * amps * per_amp;
        self.x[POL] += settle * (-amps * POL_RATIO * res - pol);

        let mut f: Matrix = from_fn(|i, j| if i == j { 1.0 } else { 0.0 });
        f[SOC][DRAIN] = -amps * per_amp;
        f[POL][POL] = 1.0 - settle;
        f[POL][RES] = -settle * amps * POL_RATIO;
        if supply == USB {
            f[SOC][CHG] = drain * per_amp;
            f[POL][CHG] = settle * POL_RATIO * res;
        }
        let fp: Matrix = from_fn(|i, j| (0..N).map(|k| f[i][k] * self.p[k][j]).sum());
        self.p = from_fn(|i, j| (0..N).map(|k| fp[i][k] * f[j][k]).sum());

        for (i, drift) in DRIFT.iter().enumerate() {
            self.p[i][i] += drift * drift * dt / 3600.0;
        }
        let soc_error = CURRENT_ERROR * amps * per_amp;
        self.p[SOC][SOC] += soc_error * soc_error * (1.0 + CURRENT_ERROR_TAU_S / dt.max(1.0));
        self.p[POL][POL] += MODEL_ERROR_V * MODEL_ERROR_V * settle * (2.0 - settle);
        if sample.volts > TAPER_V && self.x[CHG] > FINISHED_A {
            self.p[CHG][CHG] += TAPER_DRIFT_A * TAPER_DRIFT_A * dt;
        }
        self.clamp();
    }

    /// Difference between the sample and the voltage this estimate expects.
    fn error(&self, supply: usize, sample: &GaugeSample) -> f32 {
        let drop = self.current(supply, sample.load_a) * self.x[RES];
        sample.volts - (open_circuit(self.x[SOC]).0 + self.x[POL] - drop)
    }

    /// Correct the estimate with the sample. Returns its log-likelihood and whether it fits.
    fn correct(&mut self, supply: usize, sample: &GaugeSample, full_soc: f32) -> (f32, bool) {
        let amps = self.current(supply, sample.load_a);
        let mut gradient = [open_circuit(self.x[SOC]).1, 1.0, -amps, 0.0, 0.0];
        if supply == USB {
            gradient[CHG] = self.x[RES];
        }
        let error = self.error(supply, sample);
        let (change, variance) = self.sensitivity(&gradient, SAMPLE_NOISE_V * SAMPLE_NOISE_V);
        let misfit = error * error / variance;
        let fits = misfit <= MISFIT;
        if fits {
            let drain = (self.x[DRAIN], self.p[DRAIN][DRAIN]);
            self.shift(&change, variance, error);
            if supply == BATTERY && self.x[SOC] > full_soc - FULL_MARGIN {
                // On a finished charger the voltage would teach it a pack that never empties.
                (self.x[DRAIN], self.p[DRAIN][DRAIN]) = drain;
            }
        }
        if self.x[CHG] < 0.0 {
            // The charger cannot discharge the cells. Hold its current at zero and let the other
            // states explain the rest.
            let (change, variance) = self.sensitivity(&[0.0, 0.0, 0.0, 1.0, 0.0], 1e-6);
            self.shift(&change, variance, -self.x[CHG]);
        }
        self.clamp();
        (-0.5 * (misfit.min(MISFIT) + ln(variance)), fits)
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
    capacity_ah: f32,
    /// State of charge at which the charger stops.
    full_soc: f32,
    /// Samples since the charge current fell below [`FINISHED_A`].
    finished: u8,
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
            capacity_ah: amp_hours(capacity_mah),
            full_soc: charge_at(FULL_REST_V),
            finished: 0,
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
        if !estimate.is_usable() {
            return None;
        }
        gauge.full_soc = next().filter(|v| (FULL_SOC.0..=FULL_SOC.1).contains(v))?;
        gauge.leader = usize::from(flags[0] & 1);
        if flags[0] & 2 != 0 {
            gauge.finished = FINISHED_SAMPLES;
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
        if gauge.leader == BATTERY {
            gauge.estimates[USB].forget(CHG);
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
        let finished = u8::from(self.finished == FINISHED_SAMPLES);
        bytes[GAUGE_CHECKPOINT_BYTES - 2] = self.leader as u8 | (finished << 1);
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
        self.finished = 0;
    }

    /// Process one sample. `empty_mv` is the voltage at which the bulb shuts down.
    pub fn update(&mut self, sample: &GaugeSample, empty_mv: u16) {
        if !self.estimates.iter().all(Estimate::is_usable) {
            let capacity_ah = self.capacity_ah;
            *self = Self::new(0);
            self.capacity_ah = capacity_ah;
        }
        self.follow_usb_host(sample.usb_host);
        if !self.started {
            self.started = true;
            self.read_from_voltage(sample);
        }

        // Each supply keeps the likelier of two histories: it was already in use, or the bulb
        // switched to it from the leader just now.
        let mut switched = self.estimates[self.leader];
        if self.leader == BATTERY {
            switched.forget(CHG);
        }
        let restored = core::mem::take(&mut self.restored);
        let mut fits = false;
        for supply in [BATTERY, USB] {
            if supply == BATTERY && sample.usb_host {
                continue;
            }
            let run = |mut estimate: Estimate, score: f32| {
                estimate.predict(supply, sample, self.capacity_ah);
                let (likelihood, fits) = estimate.correct(supply, sample, self.full_soc);
                (estimate, score + likelihood, fits)
            };
            let mut best = run(self.estimates[supply], self.scores[supply]);
            if supply != self.leader {
                let new = run(switched, -SWITCH_COST);
                if new.1 > best.1 {
                    best = new;
                }
            }
            if restored
                && supply == BATTERY
                && (!best.2 || best.0.error(BATTERY, sample).abs() > RESTART_MISMATCH_V)
            {
                // Other cells explain the voltage as well as a charger does. Let both compete.
                best = (best.0, 0.0, true);
                best.0.read_from_voltage(BATTERY, sample);
            }
            (self.estimates[supply], self.scores[supply]) = (best.0, best.1);
            fits |= best.2;
        }
        self.leader = usize::from(self.scores[USB] > self.scores[BATTERY]);
        let top = self.scores[self.leader];
        self.scores = self.scores.map(|score| score - top);

        self.misfits = if fits { 0 } else { self.misfits + 1 };
        if self.misfits >= MISFIT_SAMPLES {
            self.read_from_voltage(sample);
        } else if self.misfits > 0 && self.leader == USB {
            // The charger can start, stop or change its current at any time.
            self.estimates[USB].loosen(CHG);
        }
        self.note_finished_charge();
        self.refresh_percent(empty_mv);
    }

    fn follow_usb_host(&mut self, usb_host: bool) {
        if usb_host {
            if self.leader == BATTERY {
                self.estimates[USB] = self.estimates[BATTERY];
                self.estimates[USB].forget(CHG);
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
        self.estimates[self.leader].read_from_voltage(self.leader, sample);
        self.estimates[1 - self.leader] = self.estimates[self.leader];
        self.scores[1 - self.leader] = f32::MIN;
        self.misfits = 0;
    }

    /// The charge at which the charger stops is 100%, whatever the voltage reads there.
    fn note_finished_charge(&mut self) {
        let [soc, _, _, amps, _] = self.estimates[self.leader].x;
        if self.leader == BATTERY || amps > 2.0 * FINISHED_A {
            self.finished = 0;
        } else if amps < FINISHED_A && self.finished < FINISHED_SAMPLES {
            self.finished += 1;
            if self.finished == FINISHED_SAMPLES && soc > FULL_SOC.0 {
                self.full_soc = soc.min(FULL_SOC.1);
            }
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

    /// True while USB powers the bulb, whether or not the battery is still charging.
    pub fn on_usb_power(&self) -> bool {
        self.leader == USB
    }

    /// Minutes until the bulb shuts down at a steady `load_a`.
    pub fn runtime_mins(&self, empty_mv: u16, load_a: f32) -> u16 {
        let drain = self.estimates[self.leader].x[DRAIN];
        let left_ah = self.usable_charge(empty_mv).0 * self.capacity_ah / drain;
        // The cast saturates.
        (60.0 * left_ah / load_a.max(CONTROLLER_ACTIVE_MA as f32 / 1000.0)) as u16
    }

    /// Minutes until the charger stops, `0` once it has. `None` on battery, and while the charge
    /// current is still uncertain.
    pub fn full_in_mins(&self) -> Option<u16> {
        const STEPS: u8 = 12;
        if self.leader != USB {
            return None;
        }
        if self.percent() == 100 {
            return Some(0);
        }
        let Estimate { x, p } = &self.estimates[USB];
        let [soc, pol, res, amps, drain] = *x;
        // The charger stops rather than go below its termination current. It may just have, and the
        // gauge needs a while to be sure.
        let doubt = CHARGE_CURRENT_DOUBT.max(CHARGE_CURRENT_DOUBT * amps);
        if amps < TERMINATION_A || p[CHG][CHG] > doubt * doubt {
            return None;
        }
        // The current stays the same until the cells reach the charge voltage, then falls as they
        // fill up. Both depend on how much the voltage still rises, not on its absolute value,
        // which differs between cells by more than what is left at the end.
        let start_v = open_circuit(soc).0;
        let constant_v = (CHARGE_V - METER_ERROR_V - (start_v + pol + amps * res)).max(0.0);
        let settled_res = res * (1.0 + POL_RATIO);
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

    /// Learned charge current, zero on battery power.
    pub fn charge_current_ma(&self) -> u16 {
        if self.leader == USB {
            (1000.0 * self.estimates[USB].x[CHG]) as u16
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
