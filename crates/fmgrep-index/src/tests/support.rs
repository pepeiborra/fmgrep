//! Corpora, indexes and requests for the tests of this crate.

use std::path::Path;

use crate::index::{IndexRequest, run_index};
use crate::wire::IndexSummary;

pub(crate) use crate::testing::*;

pub(crate) fn index_it(folder: &Path, output: &Path, store_docs: bool) -> IndexSummary {
    let req = IndexRequest {
        folder,
        output: Some(output),
        store_docs,
        require_commit: false,
    };
    run_index(&req).unwrap()
}

/// Deterministic xorshift, so failures replay.
pub(crate) struct Rng(pub(crate) u64);

impl Rng {
    pub(crate) fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// The system allocator, counting the bytes each thread holds, for tests
/// that bound what a call allocates.
struct Counted;

thread_local! {
    /// The bytes this thread holds, and the most it held since [`held_at_most`] began.
    static HELD: std::cell::Cell<(isize, isize)> = const { std::cell::Cell::new((0, 0)) };
}

fn held(delta: isize) {
    let _ = HELD.try_with(|h| {
        let (now, top) = h.get();
        h.set((now + delta, top.max(now + delta)));
    });
}

// SAFETY: every call is the system allocator's, with its own arguments.
unsafe impl std::alloc::GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        held(layout.size() as isize);
        unsafe { std::alloc::System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        held(-(layout.size() as isize));
        unsafe { std::alloc::System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, size: usize) -> *mut u8 {
        held(size as isize - layout.size() as isize);
        unsafe { std::alloc::System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static COUNTED: Counted = Counted;

/// `f`'s value, and the most bytes that this thread held at once during it,
/// beyond what it held before.
pub(crate) fn held_at_most<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let start = HELD.with(|h| {
        let (now, _) = h.get();
        h.set((now, now));
        now
    });
    let value = f();
    let top = HELD.with(|h| h.get().1);
    (value, usize::try_from(top - start).unwrap_or(0))
}
