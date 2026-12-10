use super::*;
use std::sync::{Arc, Barrier};

#[test]
fn fast_slots_pack_four_per_cache_line() {
    assert_eq!(std::mem::size_of::<FastSlot>(), 16);
    let row = [
        FastSlot::default(),
        FastSlot::default(),
        FastSlot::default(),
        FastSlot::default(),
    ];
    let addr0 = std::ptr::from_ref(&row[0]) as usize;
    let addr3 = std::ptr::from_ref(&row[3]) as usize;
    assert_eq!(addr3 - addr0, 48);
}

#[test]
fn fast_slot_epoch_reclamation_synchronizes_readers_and_writers() {
    let slot = Arc::new(FastSlot::default());
    let contention = Arc::new(locks::ContentionCounters::default());
    let barrier = Arc::new(Barrier::new(5));

    let mut handles = Vec::new();
    for _ in 0..4 {
        let slot = Arc::clone(&slot);
        let contention = Arc::clone(&contention);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for iter in 1..=1000u32 {
                // `with_mailbox` must be safe under concurrent generation
                // churn and `clear` without ever writing to `FastSlot`.
                let _ = slot.with_mailbox(iter, Some(&contention), |mb| mb.capacity());
            }
        }));
    }
    let writer_slot = Arc::clone(&slot);
    let writer_contention = Arc::clone(&contention);
    let writer_barrier = Arc::clone(&barrier);
    handles.push(std::thread::spawn(move || {
        writer_barrier.wait();
        for iter in 1..=400u32 {
            writer_slot.generation.store(iter, Ordering::Release);
            writer_slot.clear(Some(&writer_contention));
        }
    }));

    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(slot.generation.load(Ordering::Acquire), 0);
}

#[test]
fn shared_mailbox_inner_isolates_hot_and_cold_cache_lines() {
    assert!(std::mem::align_of::<SharedMailboxInner>() >= 64);
    let slots_off = std::mem::offset_of!(SharedMailboxInner, first_chunk);
    let tail_off = std::mem::offset_of!(SharedMailboxInner, tail);
    let head_off = std::mem::offset_of!(SharedMailboxInner, head);
    let active_off = std::mem::offset_of!(SharedMailboxInner, active_or_queued);
    let live_exec_off = std::mem::offset_of!(SharedMailboxInner, live_execution_locked);
    assert_ne!(slots_off / 64, tail_off / 64);
    assert_ne!(tail_off / 64, head_off / 64);
    assert_ne!(head_off / 64, active_off / 64);
    assert!(live_exec_off > active_off);
}

#[test]
fn actor_exec_state_stays_compact() {
    assert!(std::mem::size_of::<ActorExecState>() <= 80);
}
