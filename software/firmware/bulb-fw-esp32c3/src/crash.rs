//! What happens when the firmware panics, faults or hangs.
//!
//! The crash path turns the LED power off, writes a [`CrashRecord`] to RTC memory and resets the
//! chip. It uses no heap, no lock and no flash. It saves what it knows in steps, the riskiest last,
//! because the panic message runs code from whatever crashed. A second crash on the way resets at
//! once and keeps what was saved.
//!
//! The rest of RAM may be damaged and the stack may be full, so the crash path has its own stack
//! and variables in RTC memory.

use core::arch::asm;
use core::fmt::{self, Write};
use core::panic::{Location, PanicInfo};
use core::ptr::{addr_of, addr_of_mut, with_exposed_provenance};

use bulb_core::hardware::pins;
use bulb_fw_core::crash::{crate_path, walk_stack, CrashText, PressWatch, RESTART_NOTICE};
use bulb_fw_core::{CrashKind, CrashRecord, ResetReason, CRASH_RECORD_BYTES};
use esp_hal::gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull};
use esp_hal::interrupt::{InterruptConfigurable, InterruptHandler, Priority};
use esp_hal::peripherals::{GPIO, TIMG1};
use esp_hal::time::Duration;
use esp_hal::timer::systimer::{SystemTimer, Unit};
use esp_hal::timer::timg::{MwdtStage, MwdtStageAction, Wdt};
use esp_rtos::CurrentThreadHandle;

use crate::pads::Io;

/// The main loop feeds the watchdog at about 60 Hz. After this long it counts as hung.
pub const HANG_TIMEOUT: Duration = Duration::from_secs(10);
/// Time for the watchdog interrupt to save a record. Without one, for example because interrupts
/// are off, the watchdog resets the chip by itself.
const RECORD_TIMEOUT: Duration = Duration::from_secs(1);
/// Above everything else that the firmware uses, so that it also interrupts a stuck interrupt
/// handler. QEMU never delivers the highest priority, 15.
const WATCHDOG_PRIORITY: Priority = Priority::Priority14;
/// How long the LEDs stay without power, so that they lose the frame they were showing.
const LEDS_OFF_US: u32 = 20_000;
/// Longer than the contacts of the button bounce.
const BUTTON_POLL: Duration = Duration::from_millis(25);
/// Panics from this file are processor exceptions.
const EXCEPTION_HANDLER: &str = "/src/exception_handler/mod.rs";
const DRAM: core::ops::Range<u32> = 0x3FC8_0000..0x3FCE_0000;
/// The system timer runs at 16 MHz whatever the processor does.
const TICKS_PER_MS: u64 = 16_000;

/// The last crash since power-on, as an encoded [`CrashRecord`].
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut RECORD: [u8; CRASH_RECORD_BYTES] = [0; CRASH_RECORD_BYTES];
/// What is left of a run that the watchdog ended by itself: seconds until it was last fed, crashes
/// in a row before that run, and a check of both.
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut HEARTBEAT: [u32; 3] = [0; 3];

/// The stack for handling a crash. Formatting a float needs more than a kilobyte.
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut STACK: [u128; 256] = [0; 256];

/// Words that every start clears.
#[esp_hal::ram(unstable(rtc_fast, zeroed))]
static mut THIS_RUN: [u64; 4] = [0; 4];
/// Set once a crash is being handled.
const CRASHING: usize = 0;
/// Crashes in a row right before this start.
const CRASHES_BEFORE: usize = 1;
/// Clock at the start, in milliseconds.
const BOOTED_AT: usize = 2;
/// Clock when the start went on after waiting, in milliseconds.
const STARTED_AT: usize = 3;

fn get(word: usize) -> u64 {
    // SAFETY: Any value is valid, and the main task and the crash path never run at the same time.
    unsafe { addr_of!(THIS_RUN[word]).read_volatile() }
}

fn set(word: usize, value: u64) {
    // SAFETY: As in `get`.
    unsafe { addr_of_mut!(THIS_RUN[word]).write_volatile(value) };
}

/// The ID that espflash wrote into the image, which is the SHA-256 of the ELF file.
fn build_id() -> [u8; 32] {
    *crate::ESP_APP_DESC.app_elf_sha256()
}

/// Time on the hardware timer. `Instant` also needs a value in normal RAM.
fn clock_ms() -> u64 {
    SystemTimer::unit_value(Unit::Unit0) / TICKS_PER_MS
}

// Volatile access to a whole array would copy it with separate code for every byte.
pub fn load() -> Option<CrashRecord> {
    let mut raw = [0; CRASH_RECORD_BYTES];
    for (i, byte) in raw.iter_mut().enumerate() {
        // SAFETY: Any bytes are valid. Only startup, `hw crash clear` and a crash write them, and
        // nothing runs at the same time as a crash.
        *byte = unsafe { addr_of!(RECORD[i]).read_volatile() };
    }
    CrashRecord::decode(&raw)
}

fn store(raw: &[u8; CRASH_RECORD_BYTES]) {
    for (i, &byte) in raw.iter().enumerate() {
        // SAFETY: As in `load`.
        unsafe { addr_of_mut!(RECORD[i]).write_volatile(byte) };
    }
}

pub fn clear() {
    store(&[0; CRASH_RECORD_BYTES]);
}

#[inline(always)]
fn frame_pointer() -> u32 {
    let fp;
    // SAFETY: Only reads a register.
    unsafe { asm!("mv {0}, s0", out(reg) fp, options(nomem, nostack, preserves_flags)) };
    fp
}

/// Where the processor was when it took the last exception or interrupt.
#[inline(always)]
fn interrupted_at() -> u32 {
    let pc;
    // SAFETY: Only reads a register.
    unsafe { asm!("csrr {0}, mepc", out(reg) pc, options(nomem, nostack, preserves_flags)) };
    pc
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    let at = info.location();
    let kind = match at {
        Some(at) if at.file().ends_with(EXCEPTION_HANDLER) => CrashKind::Exception,
        _ => CrashKind::Panic,
    };
    crash(&Cause {
        kind,
        fp: frame_pointer(),
        at,
        message: &info.message(),
    })
}

extern "C" fn watchdog_expired() {
    crash(&Cause {
        kind: CrashKind::Hang,
        fp: frame_pointer(),
        at: None,
        message: &"the main loop stopped",
    })
}

struct Cause<'a> {
    kind: CrashKind,
    /// Frame pointer of the function that noticed.
    fp: u32,
    at: Option<&'a Location<'a>>,
    message: &'a dyn fmt::Display,
}

/// Turn interrupts off and go on in [`record_and_restart`] on its own stack.
fn crash(cause: &Cause) -> ! {
    // SAFETY: Never returns, so nothing misses the old stack. On the first crash, `cause` and
    // what it points to stay intact on the pre-crash stack. On a second crash, `record_and_restart`
    // sees `CRASHING != 0` and never dereferences `cause` (which may live on `STACK`).
    unsafe {
        asm!(
            "csrci mstatus, 8",
            "mv sp, {stack}",
            "call {handler}",
            stack = in(reg) addr_of!(STACK).wrapping_add(1),
            handler = sym record_and_restart,
            in("a0") addr_of!(*cause),
            options(noreturn),
        )
    }
}

/// A word of the main memory, where all stacks are.
fn read_word(address: u32) -> Option<u32> {
    (DRAM.contains(&address) && address.is_multiple_of(4)).then(|| {
        // SAFETY: The address is mapped and aligned.
        unsafe { with_exposed_provenance::<u32>(address as usize).read_volatile() }
    })
}

/// `ra` and the frame pointer of the code that an exception or an interrupt stopped.
fn interrupted_registers(handler_fp: u32) -> Option<(u32, u32)> {
    unsafe extern "C" {
        static _pre_default_start_trap_ret: u8;
        static _continue_interrupt_trap: u8;
    }
    // Both save 16 registers and then call a function, which takes 40 to 76 bytes of code.
    let entries = [
        addr_of!(_pre_default_start_trap_ret),
        addr_of!(_continue_interrupt_trap),
    ];
    let mut found = None;
    walk_stack(handler_fp, read_word, |fp, return_address| {
        let from_trap =
            |entry: *const u8| (40..=76).contains(&return_address.wrapping_sub(entry as u32));
        if entries.into_iter().any(from_trap) {
            // The called function's frame starts right below the saved registers. `ra` is first.
            found = read_word(fp).zip(read_word(fp - 8));
        }
        found.is_none()
    });
    found
}

/// Passes on the first line and ends the formatting there.
struct FirstLine<'a>(&'a mut CrashText);

impl Write for FirstLine<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        match s.split_once('\n') {
            Some((line, _)) => self.0.write_str(line).and(Err(fmt::Error)),
            None => self.0.write_str(s),
        }
    }
}

extern "C" fn record_and_restart(cause: *const Cause) -> ! {
    // SAFETY: Clears one output bit. No other code runs until the reset.
    GPIO::regs()
        .out_w1tc()
        .write(|w| unsafe { w.bits(1 << pins::BOOST_EN) });

    if get(CRASHING) == 0 {
        set(CRASHING, 1);
        // SAFETY: First crash, so `cause` lives on the pre-crash stack and is never aliased by
        // `STACK`.
        let cause = unsafe { &*cause };
        let kind = cause.kind;
        let now = clock_ms();
        let mut record = CrashRecord::new(kind, now.saturating_sub(get(BOOTED_AT)), build_id());
        record.follow(
            get(CRASHES_BEFORE) as u8,
            now.saturating_sub(get(STARTED_AT)),
        );
        let _ = record.text.write_str("(saving the rest crashed too)");
        store(&record.encode());

        let mut fp = cause.fp;
        if kind != CrashKind::Panic {
            let (ra, interrupted_fp) = interrupted_registers(fp).unwrap_or((0, fp));
            record.push_frame(interrupted_at());
            record.push_frame(ra);
            fp = interrupted_fp;
        }
        walk_stack(fp, read_word, |_, address| record.push_frame(address));
        record.text = CrashText::EMPTY;
        if let Some(at) = cause.at.filter(|_| kind == CrashKind::Panic) {
            let _ = write!(record.text, "{}:{}: ", crate_path(at.file()), at.line());
        }
        let location = record.text;
        let _ = record
            .text
            .write_str("(formatting the message crashed too)");
        store(&record.encode());

        record.text = location;
        let message = cause.message;
        let _ = match kind {
            // The other lines are a dump of the registers.
            CrashKind::Exception => write!(FirstLine(&mut record.text), "{message}"),
            CrashKind::Panic | CrashKind::Hang => write!(record.text, "{message}"),
        };
        store(&record.encode());
    }
    // Wait for the 5 V rail to discharge even after a second crash during recording, while
    // guarding against a fault inside the delay itself.
    if get(CRASHING) < 2 {
        set(CRASHING, 2);
        esp_hal::rom::ets_delay_us(LEDS_OFF_US);
    }
    // `esp_hal::system::software_reset` takes a lock first.
    esp_hal::rom::software_reset()
}

/// Find out whether a crash caused this start, and print it. Call once, before the watchdog runs.
pub fn check_last_run() {
    // SAFETY: Any value is valid, and the main loop only writes it later.
    let (last_fed, crashes_before) = match unsafe { addr_of!(HEARTBEAT).read_volatile() } {
        [secs, crashes, check] if check == !(secs ^ crashes) => (secs, crashes),
        _ => (0, 0),
    };
    set(BOOTED_AT, clock_ms());
    set(STARTED_AT, clock_ms());
    note_fed();

    let mut record = match load() {
        Some(record) if !record.reported => record,
        _ if crate::board::map_reset_reason() == ResetReason::Watchdog => {
            // The watchdog had to reset the chip by itself, so little is left.
            let ran_ms = u64::from(last_fed) * 1_000;
            let mut record = CrashRecord::new(CrashKind::Hang, ran_ms, build_id());
            record.follow(crashes_before as u8, ran_ms);
            let _ = record
                .text
                .write_str("no backtrace: interrupts were off, or saving it failed");
            record
        }
        _ => return,
    };
    record.reported = true;
    store(&record.encode());
    set(CRASHES_BEFORE, record.in_a_row.into());
    note_fed();
    esp_println::println!("\n{RESTART_NOTICE}\n{record}");
}

/// Why the chip reset, if the firmware did it to itself.
pub fn reset_reason() -> Option<ResetReason> {
    if get(CRASHES_BEFORE) == 0 {
        return None;
    }
    Some(match load()?.kind {
        CrashKind::Hang => ResetReason::Watchdog,
        CrashKind::Panic | CrashKind::Exception => ResetReason::Crash,
    })
}

/// Keep a bulb that crashes at every start from restarting nonstop. A press of `SW1` ends the wait.
/// The scheduler must run, so that the processor can idle meanwhile.
pub fn wait_after_repeated_crashes(wdt: &mut Wdt<TIMG1<'_>>) {
    let Some(record) = load().filter(|_| get(CRASHES_BEFORE) > 0) else {
        return;
    };
    let secs = record.restart_wait_secs();
    if secs > 0 {
        esp_println::println!("waiting {secs} s before the next try, or until SW1 is pressed");
        // SAFETY: The board takes both pins over later. A reset leaves `IO6` with a pull-up that is
        // stronger than the pull-down on the board, which would turn the LED power on.
        let (led_power, sw1) = unsafe {
            (
                Io::<{ pins::BOOST_EN }>::steal(),
                Io::<{ pins::BUTTON_SW1 }>::steal(),
            )
        };
        let _off = Output::new(led_power, Level::Low, OutputConfig::default());
        let sw1 = Input::new(sw1, InputConfig::default().with_pull(Pull::Up));
        let mut press = PressWatch::default();
        let end = clock_ms().saturating_add(u64::from(secs) * 1_000);
        while clock_ms() < end && !press.poll(sw1.is_low()) {
            CurrentThreadHandle::get().delay(BUTTON_POLL);
            wdt.feed();
        }
        set(STARTED_AT, clock_ms());
    }
}

/// Start the watchdog. `enable` resets what its stages do, so use this every time.
pub fn arm_watchdog(wdt: &mut Wdt<TIMG1<'_>>) {
    wdt.set_interrupt_handler(InterruptHandler::new(watchdog_expired, WATCHDOG_PRIORITY));
    TIMG1::regs().int_ena().modify(|_, w| w.wdt().set_bit());
    wdt.set_timeout(MwdtStage::Stage0, HANG_TIMEOUT);
    wdt.set_timeout(MwdtStage::Stage1, RECORD_TIMEOUT);
    wdt.enable();
    wdt.set_stage_action(MwdtStage::Stage0, MwdtStageAction::Interrupt);
    wdt.set_stage_action(MwdtStage::Stage1, MwdtStageAction::ResetSystem);
    wdt.feed();
}

/// Remember when the main loop last ran, in case the watchdog cannot save a record.
pub fn note_fed() {
    let secs = (clock_ms().saturating_sub(get(STARTED_AT)) / 1_000) as u32;
    let crashes = get(CRASHES_BEFORE) as u32;
    // SAFETY: Only read by `check_last_run`, before the main loop starts.
    unsafe { addr_of_mut!(HEARTBEAT).write_volatile([secs, crashes, !(secs ^ crashes)]) };
}
