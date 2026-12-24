//! Witness MC/DC fixture — the verified-core seam's availability decision.
//!
//! Mirrors `wait_available` / `recv_from` in the composed `mcore` component
//! (crates/wohl-matter-core/compose/src/mcore.rs): the transport is ready when
//! a packet is already BUFFERED, or — short-circuit — when one is INCOMING on
//! the `on-message-in` seam. The condition is packed into one runtime arg
//! (bit0 = buffered, bit1 = incoming) so the export stays single-input.
//!
//! NOTHING IS MEASURED HERE (see README): rustc (opt-level=1,
//! wasm32-unknown-unknown) lowers this flat OR to a bitwise OR without a
//! branch, so `witness` finds 0 decisions. This fixture is no MC/DC evidence.

#![no_std]

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

/// Ready if a packet is buffered, or — short-circuit — if one is incoming.
#[inline(never)]
fn seam_available(state: u32) -> bool {
    let buffered = state & 1 != 0;
    let incoming = state & 2 != 0;
    buffered || incoming
}

#[unsafe(no_mangle)]
pub extern "C" fn available(state: i32) -> i32 {
    seam_available(state as u32) as i32
}
