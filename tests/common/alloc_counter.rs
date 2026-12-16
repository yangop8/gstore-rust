//! A counting global allocator, for tests that bound memory or work by the
//! bytes a call allocates instead of by its elapsed time (review conc#16: a
//! wall-clock bound fails on a loaded machine and passes a regression on a
//! fast one; byte counts are the same on every machine).
//!
//! Per thread, it counts the bytes held now, their peak, and the bytes
//! allocated in all; and the blocks: the allocation calls, and the small
//! blocks (requests of at most [`SMALL_BLOCK`] bytes) — how many were
//! allocated, how many are live, and their peak. Small blocks are what a
//! per-solution heap block (a row, an index key) costs, and what glibc
//! leaves in its fastbins and unsorted list when many are freed between
//! survivors (K.9), so [`blocks_during`] bounds them by count, which is the
//! same on every machine too. It has to be the binary's global allocator,
//! so it is not part of `mod common`: a test binary includes it on its own
//! with `#[path = "common/alloc_counter.rs"] mod alloc_counter;`.

#![allow(dead_code)] // each test target uses a subset

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

/// The allocator: the system's, counting.
pub struct Counting;

/// A request of at most this many bytes is a small block.
pub const SMALL_BLOCK: usize = 256;

thread_local! {
    static HELD: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
    static TOTAL: Cell<usize> = const { Cell::new(0) };
    /// Allocation calls (`alloc`, `alloc_zeroed`, `realloc`).
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
    /// Of those, the ones that returned a small block.
    static SMALL_ALLOCS: Cell<u64> = const { Cell::new(0) };
    /// Small blocks live now, and their peak.
    static SMALL_LIVE: Cell<isize> = const { Cell::new(0) };
    static SMALL_PEAK: Cell<isize> = const { Cell::new(0) };
}

fn note(delta: isize) {
    let _ = HELD.try_with(|h| {
        let now = h.get() + delta;
        h.set(now);
        let _ = PEAK.try_with(|p| {
            if now > p.get() {
                p.set(now)
            }
        });
    });
    if delta > 0 {
        let _ = TOTAL.try_with(|t| t.set(t.get().saturating_add(delta as usize)));
    }
}

/// One allocation call that replaced a block of `freed` bytes (if any) by
/// one of `got` bytes (if any): a `realloc` frees one block and allocates
/// another, as far as the small blocks go.
fn note_block(freed: Option<usize>, got: Option<usize>) {
    let small = |size: Option<usize>| isize::from(size.is_some_and(|s| s <= SMALL_BLOCK));
    if let Some(size) = got {
        let _ = ALLOCS.try_with(|a| a.set(a.get() + 1));
        if size <= SMALL_BLOCK {
            let _ = SMALL_ALLOCS.try_with(|a| a.set(a.get() + 1));
        }
    }
    let delta = small(got) - small(freed);
    if delta != 0 {
        let _ = SMALL_LIVE.try_with(|l| {
            let now = l.get() + delta;
            l.set(now);
            let _ = SMALL_PEAK.try_with(|p| {
                if now > p.get() {
                    p.set(now)
                }
            });
        });
    }
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            note(layout.size() as isize);
            note_block(None, Some(layout.size()));
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        note(-(layout.size() as isize));
        note_block(Some(layout.size()), None);
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            note(layout.size() as isize);
            note_block(None, Some(layout.size()));
        }
        p
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            note(new_size as isize - layout.size() as isize);
            note_block(Some(layout.size()), Some(new_size));
        }
        p
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// Run `f` on this thread and return its result with the most bytes this
/// thread held at once during it, beyond what it held before.
pub fn peak_during<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let base = HELD.with(Cell::get);
    PEAK.with(|p| p.set(base));
    let out = f();
    let peak = PEAK.with(Cell::get);
    (out, (peak - base).max(0) as usize)
}

/// Run `f` on this thread and return its result with the bytes this thread
/// allocated during it, in all (a measure of work for code that builds
/// strings and collections).
pub fn allocated_during<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let before = TOTAL.with(Cell::get);
    let out = f();
    (out, TOTAL.with(Cell::get) - before)
}

/// The blocks a call allocated on this thread (see [`blocks_during`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockStats {
    /// Allocation calls (`alloc`, `alloc_zeroed` and `realloc`).
    pub allocs: u64,
    /// Of those, the ones that returned a small block (at most
    /// [`SMALL_BLOCK`] bytes).
    pub small_allocs: u64,
    /// The most small blocks this thread held at once during the call,
    /// beyond what it held before.
    pub small_peak_extra: usize,
    /// The small blocks this thread held after the call, minus those it
    /// held before (negative when the call freed more than it kept; the
    /// call's result is still held).
    pub small_left: isize,
    /// The bytes this thread allocated during the call, in all (as
    /// [`allocated_during`] counts them): a floor on it shows the call's
    /// work ran on this thread, where the counters see it.
    pub bytes: usize,
}

/// Run `f` on this thread and return its result with the blocks this
/// thread allocated during it ([`BlockStats`]).
pub fn blocks_during<T>(f: impl FnOnce() -> T) -> (T, BlockStats) {
    let base = SMALL_LIVE.with(Cell::get);
    SMALL_PEAK.with(|p| p.set(base));
    let allocs = ALLOCS.with(Cell::get);
    let small_allocs = SMALL_ALLOCS.with(Cell::get);
    let bytes = TOTAL.with(Cell::get);
    let out = f();
    let stats = BlockStats {
        allocs: ALLOCS.with(Cell::get) - allocs,
        small_allocs: SMALL_ALLOCS.with(Cell::get) - small_allocs,
        small_peak_extra: (SMALL_PEAK.with(Cell::get) - base).max(0) as usize,
        small_left: SMALL_LIVE.with(Cell::get) - base,
        bytes: TOTAL.with(Cell::get) - bytes,
    };
    (out, stats)
}
