//! Witness MC/DC harness for the wohl-lease engine.
//!
//! One export per engine operation on one table. The engine is the shipped
//! source; this file only calls it. The last argument of every export is the
//! result the vector expects: any other result traps, `witness run` fails and
//! the gate is red. So a vector is a test, not only an execution.

#![no_std]

use core::cell::UnsafeCell;
use wohl_lease::engine::LeaseTable;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    core::arch::wasm32::unreachable()
}

struct Table(UnsafeCell<Option<LeaseTable>>);
// SAFETY: a wasm32-unknown-unknown core module has one thread.
unsafe impl Sync for Table {}
static TABLE: Table = Table(UnsafeCell::new(None));

fn table() -> &'static mut LeaseTable {
    // SAFETY: one thread, and no export keeps the reference after it returns.
    match unsafe { &mut *TABLE.0.get() } {
        Some(t) => t,
        None => core::arch::wasm32::unreachable(),
    }
}

fn expect(got: i32, want: i32) -> i32 {
    if got != want {
        core::arch::wasm32::unreachable()
    }
    got
}

/// Start with an empty table.
#[unsafe(no_mangle)]
pub extern "C" fn reset() {
    // SAFETY: as in `table`.
    unsafe { *TABLE.0.get() = Some(LeaseTable::new()) }
}

#[unsafe(no_mangle)]
pub extern "C" fn register(id: u32, lease: u64, now: u64, want: i32) -> i32 {
    expect(table().register(id, lease, now) as i32, want)
}

#[unsafe(no_mangle)]
pub extern "C" fn evidence(id: u32, t: u64, now: u64, want: i32) -> i32 {
    expect(table().evidence(id, t, now) as i32, want)
}

/// Result: the bit mask of slots whose fallback became active.
#[unsafe(no_mangle)]
pub extern "C" fn tick(now: u64, want: i32) -> i32 {
    expect(table().tick(now) as i32, want)
}

/// Result: 0 Cleared, 1 RefusedNoAuthority, 2 RefusedStaleEvidence,
/// 3 UnknownObligation, 4 NothingLatched.
#[unsafe(no_mangle)]
pub extern "C" fn clear(id: u32, now: u64, authority: i32, want: i32) -> i32 {
    expect(table().clear(id, now, authority != 0) as i32, want)
}

/// Result: 1 when the obligation is registered.
#[unsafe(no_mangle)]
pub extern "C" fn get(id: u32, want: i32) -> i32 {
    expect(table().get(id).is_some() as i32, want)
}

/// Result: the obligation id in the slot, 0 for no monitor.
#[unsafe(no_mangle)]
pub extern "C" fn monitor_at(slot: u32, want: i32) -> i32 {
    expect(
        table()
            .monitor_at(slot as usize)
            .map_or(0, |m| m.obligation_id as i32),
        want,
    )
}
