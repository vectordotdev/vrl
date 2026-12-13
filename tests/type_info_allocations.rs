//! Allocation cost of computing a program's final type information.
//!
//! Runs in its own test binary so the counting allocator wraps only these tests.

#![cfg(feature = "compiler")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::fmt::Write;

use vrl::compiler::compile;

/// Counts bytes requested by the current thread while counting is on, so tests running
/// in parallel on other threads do not affect the count.
struct CountingAllocator;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static ALLOCATED: Cell<usize> = const { Cell::new(0) };
}

fn record(bytes: usize) {
    // `try_with` because the allocator also runs while thread locals are torn down.
    let _ = COUNTING.try_with(|counting| {
        if counting.get() {
            let _ = ALLOCATED.try_with(|allocated| allocated.set(allocated.get() + bytes));
        }
    });
}

// SAFETY: every call is passed straight to `System`; the wrapper only adds bookkeeping
// that does not allocate.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record(new_size);
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// Returns the value of `f` and the bytes the current thread allocated while running it.
fn allocated_by<T>(f: impl FnOnce() -> T) -> (T, usize) {
    ALLOCATED.with(|allocated| allocated.set(0));
    COUNTING.with(|counting| counting.set(true));
    let value = f();
    COUNTING.with(|counting| counting.set(false));
    (value, ALLOCATED.with(Cell::get))
}

#[test]
fn final_type_info_reuses_type_state_across_field_assignments() {
    const FIELDS: usize = 1024;
    // Measured at about 0.3 MB when each assignment writes into the block's type state,
    // and about 50 MB when each assignment copies the growing field map first. The input
    // is fixed, so the count is the same on every run, and the limit leaves a wide
    // margin on both sides.
    const LIMIT_BYTES: usize = 4 * 1024 * 1024;

    let source = (0..FIELDS).fold(String::new(), |mut source, i| {
        writeln!(source, ".field_{i} = 1").unwrap();
        source
    });
    let program = compile(&source, &[]).expect("program compiles").program;

    let (info, bytes) = allocated_by(|| program.final_type_info());

    let fields = info
        .state
        .external
        .target_kind()
        .as_object()
        .expect("target is an object")
        .known()
        .len();
    assert_eq!(fields, FIELDS);
    assert!(
        bytes < LIMIT_BYTES,
        "final_type_info allocated {bytes} bytes, limit {LIMIT_BYTES}"
    );
}
