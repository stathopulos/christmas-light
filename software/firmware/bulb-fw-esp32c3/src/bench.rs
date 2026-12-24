//! `bench` console command of the QEMU image: what the firmware's hot paths cost on RV32IMC.
//!
//! With `-icount`, QEMU's `minstret` counts executed instructions exactly, so the results repeat
//! on any machine. `bulb-fw-test bench` compares them with `firmware/bench-baseline.json`. Real
//! timing also depends on flash cache misses and the radio, which `hw perf` measures on a board.

use alloc::vec::Vec;
use core::arch::asm;
use core::fmt::Write;
use core::hint::black_box;

use bulb_core::{
    encode_command, BuiltinPattern, Command, CustomPattern, CustomStop, PaintMotion, Rgbw,
    TransitionMode, LED_COUNT, MAX_CUSTOM_STOPS, MAX_PACKET_LEN,
};
use bulb_fw_core::storage::{MIN_STORAGE_BYTES, SAVE_DEBOUNCE_MS};
use bulb_fw_core::{
    execute_console_line, BoardHal, FirmwareApp, FixedResponse, FlashError, HalError, NorFlash,
    ResetReason, SleepMode, WakeEvent, ADC_SAMPLE_INTERVAL_MS, CONSOLE_RESPONSE_BYTES,
    LED_FRAME_INTERVAL_MS,
};

use crate::stack;

/// Top of the main stack that is searched after each case. The run panics if a case goes deeper.
const STACK_WINDOW: usize = 32 * 1024;
/// Eight seconds, to find the most expensive moment of an animation.
const CYCLE_FRAMES: u64 = 8_000 / LED_FRAME_INTERVAL_MS;

/// The most expensive run of one case.
#[derive(Default)]
struct Cost {
    instructions: u32,
    stack_bytes: usize,
    heap_bytes: u64,
}

impl Cost {
    fn measure(&mut self, case: &mut dyn FnMut()) {
        critical_section::with(|_| {
            let sp = stack::pointer();
            let window = stack::top() - STACK_WINDOW;
            let heap = esp_alloc::HEAP.stats().total_allocated;
            stack::fill(window);
            let start = instructions_retired();
            case();
            let end = instructions_retired();
            let deepest = stack::deepest(window);
            let heap = esp_alloc::HEAP.stats().total_allocated - heap;
            self.include(&Cost {
                instructions: end.wrapping_sub(start),
                stack_bytes: sp - deepest,
                heap_bytes: heap,
            });
        });
    }

    fn include(&mut self, run: &Cost) {
        self.instructions = self.instructions.max(run.instructions);
        self.stack_bytes = self.stack_bytes.max(run.stack_bytes);
        self.heap_bytes = self.heap_bytes.max(run.heap_bytes);
    }

    fn report(&self, out: &mut impl Write, name: &str) {
        let _ = writeln!(
            out,
            "BENCH {name} {} {} {}",
            self.instructions, self.stack_bytes, self.heap_bytes
        );
    }
}

#[inline(always)]
fn instructions_retired() -> u32 {
    let count: u32;
    // SAFETY: Reads a counter that QEMU provides. The physical chip has no `minstret`.
    unsafe { asm!("csrr {0}, minstret", out(reg) count) };
    count
}

/// Board without hardware waits, so only firmware code is counted.
struct BenchBoard {
    flash: BenchFlash,
    boost_enabled: bool,
    samples: u16,
    /// Light sleep that the clock of the bench has not caught up with.
    slept_ms: u64,
}

impl BenchBoard {
    fn new() -> Self {
        Self {
            flash: BenchFlash(alloc::vec![0xFF; MIN_STORAGE_BYTES]),
            boost_enabled: false,
            samples: 0,
            slept_ms: 0,
        }
    }
}

impl BoardHal for BenchBoard {
    type Flash = BenchFlash;

    fn set_boost_enable(&mut self, enabled: bool) {
        self.boost_enabled = enabled;
    }

    fn boost_enabled(&self) -> bool {
        self.boost_enabled
    }

    fn set_led_data_idle_low(&mut self) {}

    fn transmit_led_spi(&mut self, spi_bytes: &[u8]) -> Result<(), HalError> {
        black_box(spi_bytes);
        Ok(())
    }

    /// A 4.0 V cell with a few mV of noise, which keeps the fuel gauge busy.
    fn read_vbatt_adc_mv(&mut self) -> Result<u16, HalError> {
        self.samples = self.samples.wrapping_add(1);
        Ok(2_000 + self.samples * 5 % 7)
    }

    fn is_button_pressed(&self) -> bool {
        false
    }

    fn flash(&mut self) -> &mut Self::Flash {
        &mut self.flash
    }

    fn reset_reason(&self) -> ResetReason {
        ResetReason::PowerOn
    }

    /// Sleep until the wake timer ends it, as if the drivers stopped at once.
    fn enter_sleep(&mut self, mode: SleepMode) -> WakeEvent {
        let SleepMode::Light { wake_after_ms } = mode else {
            panic!("the bench board only light-sleeps");
        };
        self.slept_ms += wake_after_ms.expect("a light sleep without an end");
        WakeEvent::Timer
    }
}

struct BenchFlash(Vec<u8>);

impl NorFlash for BenchFlash {
    fn capacity(&self) -> usize {
        self.0.len()
    }

    fn read(&mut self, offset: usize, out: &mut [u8]) -> Result<(), FlashError> {
        out.copy_from_slice(&self.0[offset..offset + out.len()]);
        Ok(())
    }

    fn write(&mut self, offset: usize, data: &[u8]) -> Result<(), FlashError> {
        self.0[offset..offset + data.len()].copy_from_slice(data);
        Ok(())
    }

    fn erase_sector(&mut self, sector_index: usize) -> Result<(), FlashError> {
        self.0[sector_index * Self::SECTOR_SIZE..][..Self::SECTOR_SIZE].fill(0xFF);
        Ok(())
    }
}

/// Firmware on the bench board, on a clock that only the cases move.
struct Bench {
    app: FirmwareApp<BenchBoard>,
    now_ms: u64,
}

impl Bench {
    fn boot() -> Self {
        let mut bench = Self {
            app: FirmwareApp::boot(BenchBoard::new(), 0),
            now_ms: 0,
        };
        bench.settle();
        bench
    }

    /// Finish pending work (boost start, deferred save) and end on a battery sample.
    fn settle(&mut self) {
        for _ in 0..=SAVE_DEBOUNCE_MS / ADC_SAMPLE_INTERVAL_MS + 1 {
            self.now_ms += ADC_SAMPLE_INTERVAL_MS;
            self.app.step(self.now_ms);
        }
    }

    /// Plain LED frames of `cmd`, without the once-a-second work.
    fn frames(&mut self, cmd: Command) -> Cost {
        let mut cost = Cost::default();
        self.app.apply_command(cmd, self.now_ms);
        self.settle();
        for _ in 0..CYCLE_FRAMES {
            self.now_ms += LED_FRAME_INTERVAL_MS;
            let mut frame = Cost::default();
            let mut plain = false;
            frame.measure(&mut || {
                let outcome = self.app.step(self.now_ms);
                assert!(outcome.led_frame_sent);
                plain = !outcome.telemetry_updated;
            });
            if plain {
                cost.include(&frame);
            }
        }
        assert!(cost.instructions > 0, "every frame did other work");
        cost
    }

    /// A case whose cost depends on the current frame, so it runs after each one.
    fn after_frames(&mut self, case: &mut dyn FnMut(&mut FirmwareApp<BenchBoard>, u64)) -> Cost {
        let mut cost = Cost::default();
        for _ in 0..CYCLE_FRAMES {
            self.now_ms += LED_FRAME_INTERVAL_MS;
            self.app.step(self.now_ms);
            cost.measure(&mut || case(&mut self.app, self.now_ms));
        }
        cost
    }

    /// One minute of the main loop at its own pace, so work that runs more often costs more.
    fn minute(&mut self) -> Cost {
        self.settle();
        self.app.hal_mut().slept_ms = 0;
        let mut cost = Cost::default();
        cost.measure(&mut || {
            let end = self.now_ms + 60_000;
            while self.now_ms < end {
                self.app.step(self.now_ms);
                let slept_ms = core::mem::take(&mut self.app.hal_mut().slept_ms);
                self.now_ms += slept_ms + self.app.step_interval_ms();
            }
        });
        cost
    }
}

fn longest_sequence() -> CustomPattern {
    let mut stops = [CustomStop::default(); MAX_CUSTOM_STOPS];
    for (i, stop) in stops.iter_mut().enumerate() {
        stop.color = Rgbw::from_hsv(i as u16 * 45, 255, 255);
        stop.duration_ds = 3;
    }
    CustomPattern::Sequence {
        stops,
        len: MAX_CUSTOM_STOPS as u8,
        transition: TransitionMode::Ripple,
        speed: 128,
    }
}

/// Run every case and write one `BENCH <name> <instructions> <stack bytes> <heap bytes>` line
/// each, using the most expensive run. `BENCH end` follows the last one. A case that does not do
/// its work panics, so the test runner never sees the end.
pub fn run(out: &mut impl Write) {
    let mut bench = Bench::boot();

    for pattern in BuiltinPattern::ALL {
        let cost = bench.frames(Command::SetBuiltinPattern {
            pattern,
            params: pattern.default_params(),
        });
        cost.report(out, &alloc::format!("frame/{}", pattern.slug()));
    }

    // Start over, so that another pattern does not change the results below.
    let mut bench = Bench::boot();
    let custom = longest_sequence();
    bench
        .frames(Command::SetCustomPattern { custom })
        .report(out, "frame/sequence");
    bench
        .frames(Command::SetCustomPattern {
            custom: CustomPattern::Paint3x3 {
                leds: [Rgbw::WARM_WHITE; LED_COUNT],
                motion: PaintMotion::Shimmer,
                speed: 128,
            },
        })
        .report(out, "frame/paint");

    let mut cost = Cost::default();
    for _ in 0..120 {
        bench.now_ms += ADC_SAMPLE_INTERVAL_MS;
        let samples = bench.app.hal().samples;
        cost.measure(&mut || {
            let outcome = bench.app.step(bench.now_ms);
            assert!(outcome.telemetry_updated && !outcome.flash_committed);
        });
        assert_eq!(bench.app.hal().samples, samples + 1, "ADC samples");
    }
    cost.report(out, "battery_sample");

    let mut packet = [0u8; MAX_PACKET_LEN];
    let len = encode_command(&Command::SetCustomPattern { custom }, &mut packet)
        .expect("a full sequence fits in a packet");
    bench
        .after_frames(&mut |app, now_ms| {
            assert!(app.handle_gatt_command(&packet[..len], now_ms).is_ok());
        })
        .report(out, "ble_command");

    for (name, line) in [
        ("console/status", "status"),
        ("console/pattern", "pattern fire speed=140"),
        ("console/state_json", "diag state"),
    ] {
        let mut response = FixedResponse::<CONSOLE_RESPONSE_BYTES>::new();
        bench
            .after_frames(&mut |app, now_ms| {
                response.clear();
                assert!(execute_console_line(app, line, now_ms, &mut response));
            })
            .report(out, name);
    }

    // Eight saves fill both sectors, so this includes the sector change.
    bench
        .app
        .apply_command(Command::SetCustomPattern { custom }, bench.now_ms);
    bench.app.erase_storage_all().expect("erase the settings");
    let mut cost = Cost::default();
    for _ in 0..8 {
        cost.measure(&mut || {
            assert!(bench.app.flush_storage_now(true).is_ok());
        });
    }
    cost.report(out, "save");

    // Boots from the full flash that the saves left behind.
    let flash = core::mem::replace(&mut bench.app.hal_mut().flash, BenchFlash(Vec::new()));
    let mut board = BenchBoard::new();
    board.flash = flash;
    let mut board = Some(board);
    let mut cost = Cost::default();
    cost.measure(&mut || {
        let app = FirmwareApp::boot(board.take().expect("boots once"), 0);
        assert!(app.boot_count() > 1);
    });
    cost.report(out, "boot");

    let mut bench = Bench::boot();
    let pattern = BuiltinPattern::Fire;
    let params = pattern.default_params();
    bench
        .app
        .apply_command(Command::SetBuiltinPattern { pattern, params }, bench.now_ms);
    let cost = bench.minute();
    assert!(bench.app.boost_enabled());
    cost.report(out, "minute/lit");

    bench
        .app
        .apply_command(Command::SleepNow { fade_out_secs: 0 }, bench.now_ms);
    let (sleeps, _) = bench.app.light_sleep_stats();
    let cost = bench.minute();
    assert!(bench.app.is_sleeping() && !bench.app.boost_enabled());
    assert!(bench.app.light_sleep_stats().0 > sleeps);
    cost.report(out, "minute/standby");

    // A large frame can skip the window without writing to it, so search the whole stack once.
    let deepest = stack::deepest(stack::limit());
    assert!(
        deepest >= stack::top() - STACK_WINDOW,
        "a benchmark needs more than STACK_WINDOW"
    );
    let _ = writeln!(out, "BENCH end");
}
