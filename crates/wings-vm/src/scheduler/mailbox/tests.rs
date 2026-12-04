use super::*;
use std::sync::{Arc, Barrier};

#[test]
fn fast_slot_is_cache_line_aligned() {
    assert!(std::mem::align_of::<FastSlot>() >= 64);
    let pair = [FastSlot::default(), FastSlot::default()];
    let addr0 = std::ptr::from_ref(&pair[0]) as usize;
    let addr1 = std::ptr::from_ref(&pair[1]) as usize;
    assert!(addr1 - addr0 >= 64);
}

#[test]
fn fast_slot_rw_lock_supports_concurrent_readers_and_exclusive_writers() {
    let slot = Arc::new(FastSlot::default());
    let active_readers = Arc::new(AtomicUsize::new(0));
    let active_writers = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(4));

    let mut handles = Vec::new();
    for _ in 0..2 {
        let slot = Arc::clone(&slot);
        let readers = Arc::clone(&active_readers);
        let writers = Arc::clone(&active_writers);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for _ in 0..500 {
                let guard = slot.read_lock(None);
                let prev = readers.fetch_add(1, Ordering::AcqRel);
                assert_eq!(writers.load(Ordering::Acquire), 0);
                let _ = guard.as_ref();
                let _ = prev;
                readers.fetch_sub(1, Ordering::Release);
                drop(guard);
            }
        }));
    }
    for _ in 0..2 {
        let slot = Arc::clone(&slot);
        let readers = Arc::clone(&active_readers);
        let writers = Arc::clone(&active_writers);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for iter in 0..200u32 {
                let mut guard = slot.write_lock(None);
                assert_eq!(writers.fetch_add(1, Ordering::AcqRel), 0);
                assert_eq!(readers.load(Ordering::Acquire), 0);
                slot.generation.store(iter, Ordering::Release);
                *guard = None;
                writers.fetch_sub(1, Ordering::Release);
                drop(guard);
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(active_readers.load(Ordering::Acquire), 0);
    assert_eq!(active_writers.load(Ordering::Acquire), 0);
    assert_eq!(slot.state.load(Ordering::Acquire), 0);
}
