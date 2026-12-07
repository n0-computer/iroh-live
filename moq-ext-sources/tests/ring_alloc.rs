//! `AudioRing::push` allocates nothing, so it can run on an audio callback.
//!
//! A test binary of its own, because it replaces the global allocator with
//! one that counts the allocations of the thread that asks.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

use moq_ext_sources::{AudioFormat, AudioSource, PushError};

/// The system allocator, counting the allocations of each thread.
struct Counting;

thread_local! {
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: every call goes to the system allocator unchanged. The counter is a
// const-initialized thread local without a destructor, so touching it does
// not allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.with(|count| count.set(count.get() + 1));
        // SAFETY: the caller's contract for `alloc` holds for `System` too.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `System` through `alloc` above.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.with(|count| count.set(count.get() + 1));
        // SAFETY: the caller's contract for `realloc` holds for `System` too.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn allocations() -> usize {
    ALLOCATIONS.with(Cell::get)
}

#[test]
fn a_push_never_allocates() {
    let format = AudioFormat {
        sample_rate: 48_000,
        layout: moq_audio::Layout::Stereo,
    };
    let (mut ring, source) = AudioSource::ring(format).expect("the drain thread starts");
    let packet = vec![0.25f32; 2 * 256];
    let before = allocations();
    // 2 s of audio, more than the ring holds if the drain falls behind, so
    // refused pushes are measured too.
    for index in 0..375u64 {
        let timestamp = moq_net::Timestamp::from_micros(index * 5_333).expect("in range");
        let pushed = ring.push(&packet, timestamp, index == 100);
        assert_ne!(pushed, Err(PushError::Closed), "the source is alive");
    }
    assert!(!ring.is_closed());
    assert_eq!(allocations() - before, 0, "a push allocated");

    drop(source);
    while !ring.is_closed() {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let before = allocations();
    let timestamp = moq_net::Timestamp::from_micros(0).expect("in range");
    assert_eq!(ring.push(&packet, timestamp, false), Err(PushError::Closed));
    assert_eq!(allocations() - before, 0, "a closed push allocated");
}
