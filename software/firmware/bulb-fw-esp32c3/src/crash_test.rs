//! `crash-test` console command of the QEMU image: crash on purpose, to test the crash records.

use core::arch::asm;
use core::hint::black_box;
use core::ptr::{addr_of, addr_of_mut};

use crate::{stack, SharedApp};

/// Keep the main loop waiting, although the processor has nothing to do.
pub async fn stall(app: &SharedApp) {
    let _app = app.lock().await;
    core::future::pending::<()>().await;
}

/// Names in this file end up in the backtraces that `bulb-fw-test` checks.
#[inline(never)]
pub fn run(kind: &str) -> &'static str {
    match kind {
        "panic" => panic_on_purpose(),
        "panic-twice" => panic!("{PanicsWhenShown}"),
        "panic-full-stack" => panic_with_a_full_stack(),
        "panic-no-data" => panic_without_data(),
        "exception" => read_bad_address(),
        "exception-rom" => copy_to_bad_address(),
        "exception-call" => call_bad_address(),
        "overflow" => {
            black_box(use_up_the_stack(1));
        }
        "hang" => hang_on_purpose(),
        "hang-locked" => critical_section::with(|_| hang_on_purpose()),
        _ => {}
    }
    "ERR unknown cause\r\n"
}

#[inline(never)]
fn panic_on_purpose() {
    let empty: &[u8] = black_box(&[]);
    black_box(empty[black_box(3)]);
}

#[inline(never)]
fn read_bad_address() {
    // SAFETY: Not safe at all. Nothing is mapped there, so the processor raises an exception.
    unsafe { core::ptr::without_provenance::<u32>(black_box(0x10)).read_volatile() };
}

/// Copies with `memcpy`, which is in ROM and keeps no stack frame.
#[inline(never)]
fn copy_to_bad_address() {
    let bytes = black_box([7_u8; 64]);
    // SAFETY: As in `read_bad_address`.
    unsafe {
        let to = core::ptr::without_provenance_mut::<u8>(black_box(0x10));
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), to, black_box(bytes.len()));
    }
}

#[inline(never)]
fn call_bad_address() {
    // SAFETY: As in `read_bad_address`.
    let function: extern "C" fn() = unsafe { core::mem::transmute(black_box(0x10_usize)) };
    function();
    black_box(());
}

/// Panic with 256 bytes of stack left. There is no memory below the start of RTC memory, so going
/// past the end fails like it does at the watchpoint that guards the real stacks.
fn panic_with_a_full_stack() {
    #[esp_hal::ram(unstable(rtc_fast))]
    static mut STACK: [u128; 16] = [0; 16];
    extern "C" fn panic() {
        panic_on_purpose();
    }
    let stack = addr_of!(STACK);
    assert_eq!(
        stack.addr(),
        0x5000_0000,
        "the stack is not at the start of RTC memory"
    );
    // SAFETY: `panic` does not return, so nothing misses the old stack. An interrupt would need
    // more than what is left.
    unsafe {
        asm!("csrci mstatus, 8", "mv sp, {0}", "call {1}", in(reg) stack.wrapping_add(1), sym panic, options(noreturn))
    }
}

/// Panic after something overwrote the initialized variables.
fn panic_without_data() {
    unsafe extern "C" {
        static mut _data_start: u8;
        static mut _data_end: u8;
    }
    // SAFETY: Not safe at all, but nothing except the crash path runs after this.
    unsafe {
        asm!("csrci mstatus, 8");
        let start = addr_of_mut!(_data_start);
        start.write_bytes(0, addr_of_mut!(_data_end).addr() - start.addr());
    }
    panic_on_purpose();
}

/// On the chip, a watchpoint stops the code that reaches the end of the stack. QEMU has none, so
/// stop there with the same kind of exception.
#[inline(never)]
#[expect(unconditional_recursion)]
fn use_up_the_stack(depth: u32) -> u32 {
    let frame = black_box([depth; 16]);
    if stack::pointer() < stack::limit() + 2 * size_of_val(&frame) {
        // SAFETY: Never returns.
        unsafe { asm!("ebreak") };
    }
    use_up_the_stack(depth + 1) + frame[black_box(0)]
}

#[inline(never)]
fn hang_on_purpose() {
    while black_box(true) {}
}

struct PanicsWhenShown;

impl core::fmt::Display for PanicsWhenShown {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("half a mess")?;
        panic!("a panic while a panic is formatted");
    }
}
