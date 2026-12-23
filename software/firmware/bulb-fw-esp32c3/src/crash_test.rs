//! `crash-test` console command of the QEMU image: crash on purpose, to test the crash records.

use core::arch::asm;
use core::hint::black_box;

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
        "exception" => read_bad_address(),
        "overflow" => {
            black_box(use_up_the_stack(1));
        }
        "hang" => hang_on_purpose(),
        "hang-locked" => critical_section::with(|_| hang_on_purpose()),
        _ => {}
    }
    "ERR usage: crash-test <panic|panic-twice|exception|overflow|hang|hang-locked|stall>\r\n"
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
