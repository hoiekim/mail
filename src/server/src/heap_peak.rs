//! Tests only: the most a thread holds on the heap while a step runs, for
//! tests that bound how much memory sending a large mail takes. Every
//! allocation in the test build goes through [`Counting`], which keeps a
//! count per thread, so tests running side by side don't see each other's.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::future::Future;

thread_local! {
    // `const` and without a destructor: reading these never allocates, so
    // the allocator itself can.
    static HELD: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

fn count(change: isize) {
    let _ = HELD.try_with(|held| {
        let now = held.get() + change;
        held.set(now);
        let _ = PEAK.try_with(|peak| peak.set(peak.get().max(now)));
    });
}

/// The system allocator, counting.
pub struct Counting;

// SAFETY: every call goes to the system allocator as it came; the counts
// on the side read nothing it returned.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            count(layout.size() as isize);
        }
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc_zeroed(layout) };
        if !pointer.is_null() {
            count(layout.size() as isize);
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
        count(-(layout.size() as isize));
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let moved = unsafe { System.realloc(pointer, layout, new_size) };
        if !moved.is_null() {
            count(new_size as isize - layout.size() as isize);
        }
        moved
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn start() -> isize {
    let held = HELD.with(Cell::get);
    PEAK.with(|peak| peak.set(held));
    held
}

fn since(start: isize) -> usize {
    usize::try_from(PEAK.with(Cell::get) - start).unwrap_or(0)
}

/// `step`'s result, and the most this thread held on the heap above what it
/// held before, while `step` ran.
pub fn peak_while<T>(step: impl FnOnce() -> T) -> (T, usize) {
    let start = start();
    let out = step();
    (out, since(start))
}

/// The same for a future, on a runtime that polls it on this thread
/// (`#[tokio::test]`'s): what other threads allocate for it isn't counted.
pub async fn peak_during<F: Future>(step: F) -> (F::Output, usize) {
    let start = start();
    let out = step.await;
    (out, since(start))
}
