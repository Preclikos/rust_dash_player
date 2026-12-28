//! The global allocator for the TV build: dlmalloc on wasm memory grown in
//! chunks of at least 4 MiB.
//!
//! The standard wasm allocator grows linear memory by what one request
//! needs (64 KiB at a time for small allocations). On 32-bit ARM, V8 cannot
//! reserve address space ahead, so every `memory.grow` allocates a new
//! buffer and COPIES the whole heap into it (and leaves the old one alive —
//! see check-js-es2017.mjs). Thousands of small allocations while parsing
//! the subtitle fonts meant hundreds of grows of a 10-20 MB heap: ~25 s
//! before playback could start on a 2019 Samsung TV. A few large grows cost
//! a few copies instead.

use std::alloc::{GlobalAlloc, Layout};
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use dlmalloc::{Allocator, Dlmalloc};

const PAGE: usize = 64 * 1024;
const MIN_GROW: usize = 4 * 1024 * 1024;

/// `memory.grow` calls so far (diagnostics: `memoryStats()`).
pub static GROWS: AtomicU32 = AtomicU32::new(0);
/// Bytes currently allocated (requested sizes) — what is live, as opposed
/// to the memory size, which never shrinks.
pub static LIVE: AtomicUsize = AtomicUsize::new(0);
/// High-water mark of `LIVE`.
pub static PEAK: AtomicUsize = AtomicUsize::new(0);

fn note_alloc(n: usize) {
    let live = LIVE.fetch_add(n, Ordering::Relaxed) + n;
    if live > PEAK.load(Ordering::Relaxed) {
        PEAK.store(live, Ordering::Relaxed);
    }
}

struct ChunkedGrow;

// SAFETY: wasm32 without threads: one thread, so the allocator state is
// never touched concurrently.
unsafe impl Send for ChunkedGrow {}

unsafe impl Allocator for ChunkedGrow {
    fn alloc(&self, size: usize) -> (*mut u8, usize, u32) {
        let grow = |bytes: usize| {
            let pages = bytes.div_ceil(PAGE);
            let prev = core::arch::wasm32::memory_grow(0, pages);
            (prev != usize::MAX).then_some((prev * PAGE, pages * PAGE))
        };
        // Chunked first; exactly what was asked if the chunk does not fit.
        match grow(size.max(MIN_GROW)).or_else(|| grow(size)) {
            Some((base, len)) => {
                GROWS.fetch_add(1, Ordering::Relaxed);
                (base as *mut u8, len, 0)
            }
            None => (std::ptr::null_mut(), 0, 0),
        }
    }
    fn remap(&self, _ptr: *mut u8, _old: usize, _new: usize, _can_move: bool) -> *mut u8 {
        std::ptr::null_mut()
    }
    fn free_part(&self, _ptr: *mut u8, _old: usize, _new: usize) -> bool {
        false
    }
    fn free(&self, _ptr: *mut u8, _size: usize) -> bool {
        false
    }
    fn can_release_part(&self, _flags: u32) -> bool {
        false
    }
    fn allocates_zeros(&self) -> bool {
        true
    }
    fn page_size(&self) -> usize {
        PAGE
    }
}

struct Global(UnsafeCell<Dlmalloc<ChunkedGrow>>);

// SAFETY: one thread (see ChunkedGrow).
unsafe impl Sync for Global {}

#[global_allocator]
static ALLOC: Global = Global(UnsafeCell::new(Dlmalloc::new_with_allocator(ChunkedGrow)));

unsafe impl GlobalAlloc for Global {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: single-threaded; GlobalAlloc's contract is forwarded.
        let p = unsafe { (*self.0.get()).malloc(layout.size(), layout.align()) };
        if !p.is_null() {
            note_alloc(layout.size());
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: as above.
        let p = unsafe { (*self.0.get()).calloc(layout.size(), layout.align()) };
        if !p.is_null() {
            note_alloc(layout.size());
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: as above.
        unsafe { (*self.0.get()).free(ptr, layout.size(), layout.align()) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: as above.
        let p = unsafe { (*self.0.get()).realloc(ptr, layout.size(), layout.align(), new_size) };
        if !p.is_null() {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            note_alloc(new_size);
        }
        p
    }
}
