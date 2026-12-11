// no_std crate root for the P3 component (wohl#140 part 2).
//
// The unchanged glue below (`wasm_component.rs`) uses
// `std::sync::{Mutex, OnceLock}`, `Vec` and `String`. Here those resolve
// to wohl-nostd's single-threaded shims and alloc's types, so the
// component itself links neither std nor wasi-libc and imports no WASI
// interfaces. wohl-nostd also provides the global allocator and panic
// handler (wasm32 only).
#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

// Under `no_std` there is no `std` in the extern prelude, so the glue's
// `use std::sync::{Mutex, OnceLock}` resolves to this module.
mod std {
    pub use wohl_nostd::sync;
}

include!("wasm_component.rs");
