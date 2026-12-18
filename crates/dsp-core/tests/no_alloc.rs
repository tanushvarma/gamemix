//! `process()` must never touch the heap. A counting global allocator records every
//! allocation made on the current thread while a guard is armed.

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use common::*;
use dsp_core::{AudioStage, Chain, Gain, Identity};

struct CountingAlloc;

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static COUNT: Cell<usize> = const { Cell::new(0) };
}

fn note_alloc() {
    // `try_with` so allocations during thread-local teardown never panic.
    let _ = ARMED.try_with(|armed| {
        if armed.get() {
            let _ = COUNT.try_with(|c| c.set(c.get() + 1));
        }
    });
}

// SAFETY: defers every operation to `System`; only adds a thread-local counter.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note_alloc();
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note_alloc();
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note_alloc();
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        note_alloc();
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

/// Count heap operations performed by `f` on this thread.
fn heap_ops(f: impl FnOnce()) -> usize {
    COUNT.with(|c| c.set(0));
    ARMED.with(|a| a.set(true));
    f();
    ARMED.with(|a| a.set(false));
    COUNT.with(|c| c.get())
}

#[test]
fn allocator_guard_detects_allocation() {
    let n = heap_ops(|| drop(std::hint::black_box(vec![1u8; 64])));
    assert!(n >= 1, "guard is not counting");
}

#[test]
fn chain_process_never_allocates() {
    const MAX: usize = 480;
    #[cfg_attr(not(feature = "gain-trace"), allow(unused_mut))]
    let mut gain = Gain::new(-6.0);
    #[cfg(feature = "gain-trace")]
    gain.enable_gain_trace(1_000);
    let mut chain = Chain::new(vec![
        Box::new(Identity),
        Box::new(Delay::new(23)),
        Box::new(AutoGain::new(500)),
        Box::new(gain),
    ]);
    chain.prepare(SR, MAX);

    let mut left = noise(1, 20_000, 0.5);
    let mut right = noise(2, 20_000, 0.5);
    let mut rng = Rng::new(3);
    let ops = heap_ops(|| {
        let mut pos = 0;
        let mut blocks = 0;
        while pos < left.len() {
            let end = (pos + rng.block_len(MAX)).min(left.len());
            chain.process(&mut left[pos..end], &mut right[pos..end]);
            blocks += 1;
            if blocks % 9 == 0 {
                let b = chain.is_bypassed();
                chain.set_bypass(!b);
            }
            pos = end;
        }
        #[cfg(feature = "gain-trace")]
        chain.clear_gain_trace();
        chain.reset();
    });
    assert_eq!(ops, 0, "process()/reset() performed {ops} heap operations");
}

#[test]
fn gain_parameter_change_never_allocates() {
    let mut gain = Gain::new(0.0);
    gain.prepare(SR, 128);
    let mut l = noise(4, 128, 0.5);
    let mut r = noise(5, 128, 0.5);
    let ops = heap_ops(|| {
        for i in 0..100 {
            gain.set_gain_db(-(i as f32) / 4.0);
            gain.process(&mut l, &mut r);
        }
    });
    assert_eq!(ops, 0);
}
