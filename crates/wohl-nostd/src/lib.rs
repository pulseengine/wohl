//! Single-threaded std shims for the P3 component glue (wohl#140 part 2).
//!
//! The monitor components are single-threaded wasm32 guests. The glue
//! (`wasm_component.rs`) keeps its engine in `std::sync::{OnceLock, Mutex}`
//! only to satisfy `static_mut_refs` without `unsafe`; linking std for that
//! pulls in wasi-libc and 14 WASI imports the components never call, which
//! keeps them off hosts without WASI. This crate provides the two types
//! with the API surface the glue uses — sound only because the guest is
//! single-threaded — plus, on wasm32, an 8 KiB global allocator and a
//! panic handler, so the unchanged glue compiles under `#![no_std]` +
//! `alloc`.

#![no_std]

#[cfg(test)]
extern crate std;

pub mod sync {
    use core::cell::{Cell, UnsafeCell};
    use core::convert::Infallible;
    use core::ops::{Deref, DerefMut};

    /// Single-threaded `Mutex` with the `lock().expect(..)` surface the
    /// component glue uses. Reentrant locking panics.
    pub struct Mutex<T> {
        locked: Cell<bool>,
        value: UnsafeCell<T>,
    }

    // SAFETY: the P3 component guest is single-threaded, and `lock` panics
    // on reentry, so no two guards can alias the value.
    unsafe impl<T: Send> Sync for Mutex<T> {}

    impl<T> Mutex<T> {
        pub const fn new(value: T) -> Self {
            Self {
                locked: Cell::new(false),
                value: UnsafeCell::new(value),
            }
        }

        pub fn lock(&self) -> Result<MutexGuard<'_, T>, Infallible> {
            assert!(
                !self.locked.replace(true),
                "wohl-nostd Mutex: reentrant lock"
            );
            Ok(MutexGuard { mutex: self })
        }
    }

    pub struct MutexGuard<'a, T> {
        mutex: &'a Mutex<T>,
    }

    impl<T> Drop for MutexGuard<'_, T> {
        fn drop(&mut self) {
            self.mutex.locked.set(false);
        }
    }

    impl<T> Deref for MutexGuard<'_, T> {
        type Target = T;
        fn deref(&self) -> &T {
            // SAFETY: the guard exists, so the lock flag is set and no
            // other guard aliases the value (single-threaded guest).
            unsafe { &*self.mutex.value.get() }
        }
    }

    impl<T> DerefMut for MutexGuard<'_, T> {
        fn deref_mut(&mut self) -> &mut T {
            // SAFETY: as for Deref; the guard is unique.
            unsafe { &mut *self.mutex.value.get() }
        }
    }

    /// Single-threaded `OnceLock` with the `get_or_init` surface the
    /// component glue uses. Reentrant initialization panics.
    pub struct OnceLock<T> {
        initializing: Cell<bool>,
        value: UnsafeCell<Option<T>>,
    }

    // SAFETY: single-threaded guest; the sole mutation is the one-time
    // None -> Some write in `get_or_init`, guarded against reentry.
    unsafe impl<T: Send> Sync for OnceLock<T> {}

    impl<T> OnceLock<T> {
        #[allow(clippy::new_without_default)]
        pub const fn new() -> Self {
            Self {
                initializing: Cell::new(false),
                value: UnsafeCell::new(None),
            }
        }

        pub fn get_or_init(&self, f: impl FnOnce() -> T) -> &T {
            // SAFETY: single-threaded guest. The shared borrow for the
            // emptiness check ends before the write; the write happens at
            // most once (afterwards the slot is Some and this branch is
            // never taken again), so no returned `&T` ever aliases it.
            // A reentrant `get_or_init` from `f` panics via the flag
            // before reaching the write.
            unsafe {
                if (*self.value.get()).is_none() {
                    assert!(
                        !self.initializing.replace(true),
                        "wohl-nostd OnceLock: reentrant init"
                    );
                    let v = f();
                    *self.value.get() = Some(v);
                    self.initializing.set(false);
                }
                (*self.value.get()).as_ref().unwrap_unchecked()
            }
        }
    }
}

/// 8 KiB global allocator and panic handler for the wasm32 component
/// build. Host builds (cargo test of the shims above) keep std's.
#[cfg(target_arch = "wasm32")]
mod wasm_rt {
    use core::alloc::{GlobalAlloc, Layout};
    use core::cell::UnsafeCell;
    use core::ptr::{self, NonNull};
    use linked_list_allocator::Heap;

    // 8 KiB: cpetig's measured working size for the temp/door/alert
    // engines' per-call Vec traffic on an STM32F429 (wohl#140).
    const HEAP_SIZE: usize = 8 * 1024;

    struct WohlAlloc {
        heap: UnsafeCell<Heap>,
        memory: UnsafeCell<[u8; HEAP_SIZE]>,
    }

    // SAFETY: single-threaded guest; GlobalAlloc calls never overlap.
    unsafe impl Sync for WohlAlloc {}

    unsafe impl GlobalAlloc for WohlAlloc {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let heap = &mut *self.heap.get();
            if heap.size() == 0 {
                heap.init(self.memory.get().cast::<u8>(), HEAP_SIZE);
            }
            heap.allocate_first_fit(layout)
                .map_or(ptr::null_mut(), NonNull::as_ptr)
        }

        unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
            if let Some(nn) = NonNull::new(p) {
                (*self.heap.get()).deallocate(nn, layout);
            }
        }
    }

    #[global_allocator]
    static WOHL_HEAP: WohlAlloc = WohlAlloc {
        heap: UnsafeCell::new(Heap::empty()),
        memory: UnsafeCell::new([0; HEAP_SIZE]),
    };

    #[panic_handler]
    fn panic(_info: &core::panic::PanicInfo) -> ! {
        core::arch::wasm32::unreachable()
    }
}

#[cfg(test)]
mod tests {
    use super::sync::{Mutex, OnceLock};

    #[test]
    fn mutex_locks_and_releases() {
        let m = Mutex::new(1u32);
        {
            let mut g = m.lock().expect("lock");
            *g += 1;
        }
        assert_eq!(*m.lock().expect("lock"), 2);
    }

    #[test]
    #[should_panic(expected = "reentrant lock")]
    fn mutex_reentrant_lock_panics() {
        let m = Mutex::new(());
        let _g = m.lock().expect("lock");
        let _ = m.lock();
    }

    #[test]
    fn once_lock_initializes_once() {
        let l: OnceLock<u32> = OnceLock::new();
        assert_eq!(*l.get_or_init(|| 7), 7);
        assert_eq!(*l.get_or_init(|| unreachable!("second init")), 7);
    }

    #[test]
    fn once_lock_value_survives_and_is_stable() {
        let l: OnceLock<std::vec::Vec<u8>> = OnceLock::new();
        let a = l.get_or_init(|| std::vec::Vec::from([1, 2, 3]));
        let b = l.get_or_init(std::vec::Vec::new);
        assert_eq!(a.as_ptr(), b.as_ptr());
        assert_eq!(b, &[1, 2, 3]);
    }
}
