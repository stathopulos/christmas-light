//! Stack usage, found by filling unused stack with a pattern and looking for the deepest change.

use core::arch::asm;
use core::ptr::{addr_of, with_exposed_provenance, with_exposed_provenance_mut};

const FILL: u32 = 0x5AFE_57AC;
const WORD: usize = size_of::<u32>();
/// esp-hal traps writes to a guard word 60 bytes above the end of the stack.
const GUARD_BYTES: usize = 64;
/// Room for the frame of `fill`. The compiler may read `sp` before it reserves that frame.
const FILL_FRAME_BYTES: usize = 128;

unsafe extern "C" {
    static _stack_end: u32;
    static _stack_start: u32;
}

/// Lowest address the main stack may use.
pub fn limit() -> usize {
    addr_of!(_stack_end) as usize + GUARD_BYTES
}

/// Address the main stack grows down from.
pub fn top() -> usize {
    addr_of!(_stack_start) as usize
}

#[inline(always)]
pub fn pointer() -> usize {
    let sp: usize;
    // SAFETY: Only reads the stack pointer.
    unsafe { asm!("mv {0}, sp", out(reg) sp, options(nomem, nostack, preserves_flags)) };
    sp
}

/// Fill the unused main stack from `from` up to just below the caller's frame.
#[inline(never)]
pub fn fill(from: usize) {
    let mut addr = from.max(limit()).next_multiple_of(WORD);
    let end = pointer() - FILL_FRAME_BYTES;
    while addr < end {
        // SAFETY: Everything between the guard word and the stack pointer is unused stack.
        // An interrupt that lands here has finished with its frame before the loop goes on.
        unsafe { with_exposed_provenance_mut::<u32>(addr).write_volatile(FILL) };
        addr += WORD;
    }
}

/// Lowest address written since `fill(from)`.
pub fn deepest(from: usize) -> usize {
    let mut addr = from.max(limit()).next_multiple_of(WORD);
    // SAFETY: Reads aligned words of the main stack, which is always mapped.
    while addr < top() && unsafe { with_exposed_provenance::<u32>(addr).read_volatile() } == FILL {
        addr += WORD;
    }
    addr
}
