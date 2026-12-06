mod handle;

use std::cell::{Cell, UnsafeCell};
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicI64, AtomicU8, AtomicU64, AtomicUsize, Ordering,
};
use std::thread::Thread;
use std::time::{Duration, Instant};

use wings_abi::ValueType;

use crate::{RequestOutcome, Reservation, ResourceAccount, Resources};

const MAX_BITMAP_SLOTS: usize = wings_abi::MAX_CAPABILITY_SLOTS as usize;

const PHASE_PENDING: u8 = 0;
const PHASE_SCALAR_READY: u8 = 1;
const PHASE_SLOW_PENDING: u8 = 2;
const PHASE_SLOW_READY: u8 = 3;

pub struct IngressRequest {
    table: Arc<ReplyTable>,
    reply_type: ValueType,
    slot: usize,
    generation: u32,
    active: bool,
    deadline: Instant,
}

pub(crate) struct ReplyPublisher {
    table: Arc<ReplyTable>,
    generation: u32,
    slot: u16,
}

const _: () = assert!(std::mem::size_of::<ReplyPublisher>() == 16);

#[repr(align(64))]
struct AlignedWord(AtomicU64);

impl Deref for AlignedWord {
    type Target = AtomicU64;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

pub const MAX_REACTOR_SHARDS: usize = 16;
const NO_REACTOR_SHARD: u8 = u8::MAX;

pub(crate) struct ReplyTable {
    slots: Box<[ReplySlot]>,
    free: Box<[AlignedWord]>,
    #[cfg(unix)]
    reactor_wakes: [(AtomicI32, AtomicBool); MAX_REACTOR_SHARDS],
    account: ResourceAccount,
    _charge: Reservation,
}

#[repr(align(64))]
struct ReplySlot {
    locked: AtomicBool,
    phase: AtomicU8,
    has_waiter: AtomicBool,
    #[cfg(unix)]
    reactor_shard: AtomicU8,
    scalar_value: AtomicI64,
    deadline: UnsafeCell<Instant>,
    state: UnsafeCell<SlotState>,
}

// Safety: `SlotState` is only accessed while `locked` is held with Acquire/Release ordering,
// and `SlotState` (`u64` + `Option<Pending>` + `Option<Thread>`) is `Send`.
unsafe impl Send for ReplySlot {}
unsafe impl Sync for ReplySlot {}

struct SlotState {
    generation: u32,
    pending: Option<Pending>,
    waiter: Option<Thread>,
}

struct SlotGuard<'slot> {
    slot: &'slot ReplySlot,
}

impl Deref for SlotGuard<'_> {
    type Target = SlotState;

    fn deref(&self) -> &Self::Target {
        unsafe { &*self.slot.state.get() }
    }
}

impl DerefMut for SlotGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.slot.state.get() }
    }
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        self.slot.locked.store(false, Ordering::Release);
    }
}

impl ReplySlot {
    #[inline]
    fn is_ready(&self, ordering: Ordering) -> bool {
        let phase = self.phase.load(ordering);
        phase == PHASE_SCALAR_READY || phase == PHASE_SLOW_READY
    }

    fn lock(&self) -> SlotGuard<'_> {
        if self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            return SlotGuard { slot: self };
        }
        let mut backoff = crate::scheduler::locks::Backoff::new();
        loop {
            while self.locked.load(Ordering::Relaxed) {
                backoff.snooze();
            }
            if self
                .locked
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return SlotGuard { slot: self };
            }
        }
    }
}

struct Pending {
    deadline: Instant,
    outcome: Option<RequestOutcome>,
    caller: bool,
    publisher: bool,
    charge: Reservation,
}

static NEXT_REPLY_SHARD: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static REPLY_SHARD: Cell<usize> = Cell::new(NEXT_REPLY_SHARD.fetch_add(1, Ordering::Relaxed));
}

#[inline]
fn thread_reply_shard() -> usize {
    REPLY_SHARD.with(Cell::get)
}

impl ReplyTable {
    pub(crate) fn new(account: &ResourceAccount, capacity: usize) -> Result<Arc<Self>, String> {
        if capacity > MAX_BITMAP_SLOTS {
            return Err(format!(
                "ingress result capacity exceeds {MAX_BITMAP_SLOTS} slots"
            ));
        }
        let words = capacity.div_ceil(64).max(1);
        let charge = account.reserve(Resources {
            bytes: (std::mem::size_of::<Self>()
                + capacity * std::mem::size_of::<ReplySlot>()
                + words * std::mem::size_of::<AlignedWord>()
                + 128usize.max(crate::native_sync::shared_bytes(1, 1))) as u64,
            ..Resources::default()
        })?;
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(capacity)
            .map_err(|_| "ingress result storage allocation failed")?;
        let now = Instant::now();
        slots.resize_with(capacity, || ReplySlot {
            locked: AtomicBool::new(false),
            phase: AtomicU8::new(PHASE_PENDING),
            has_waiter: AtomicBool::new(false),
            #[cfg(unix)]
            reactor_shard: AtomicU8::new(NO_REACTOR_SHARD),
            scalar_value: AtomicI64::new(0),
            deadline: UnsafeCell::new(now),
            state: UnsafeCell::new(SlotState {
                generation: 1,
                pending: None,
                waiter: None,
            }),
        });
        let mut free = Vec::new();
        free.try_reserve_exact(words)
            .map_err(|_| "ingress result free bitmap allocation failed")?;
        for word_index in 0..words {
            let start = word_index * 64;
            let count = capacity.saturating_sub(start).min(64);
            let bits = if count == 64 {
                u64::MAX
            } else if count == 0 {
                0
            } else {
                (1u64 << count) - 1
            };
            free.push(AlignedWord(AtomicU64::new(bits)));
        }
        Ok(Arc::new(Self {
            slots: slots.into_boxed_slice(),
            free: free.into_boxed_slice(),
            #[cfg(unix)]
            reactor_wakes: std::array::from_fn(|_| (AtomicI32::new(-1), AtomicBool::new(false))),
            account: account.clone(),
            _charge: charge,
        }))
    }

    fn claim_free_slot(&self) -> Option<usize> {
        let words = self.free.len();
        let start = if words > 1 {
            thread_reply_shard() % words
        } else {
            0
        };
        for offset in 0..words {
            let word_index = (start + offset) % words;
            let word = &self.free[word_index];
            let mut current = word.load(Ordering::Acquire);
            while current != 0 {
                let bit = current.trailing_zeros() as usize;
                let mask = 1u64 << bit;
                match word.compare_exchange_weak(
                    current,
                    current & !mask,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => return Some(word_index * 64 + bit),
                    Err(actual) => current = actual,
                }
            }
        }
        None
    }

    fn release_free_slot(&self, index: usize) {
        self.free[index / 64].fetch_or(1u64 << (index % 64), Ordering::Release);
    }

    #[cold]
    fn wake_slot_waiter(&self, index: usize) {
        let slot_ref = &self.slots[index];
        let thread = {
            let mut slot = slot_ref.lock();
            slot_ref.has_waiter.store(false, Ordering::Release);
            slot.waiter.take()
        };
        if let Some(thread) = thread {
            thread.unpark();
        }
    }

    #[cfg(unix)]
    pub(crate) fn set_reactor_wake_fd(&self, fd: i32) {
        self.set_reactor_wake_fd_shard(0, fd);
    }

    #[cfg(unix)]
    pub(crate) fn ack_reactor_wake(&self) {
        self.ack_reactor_wake_shard(0);
    }

    #[cfg(unix)]
    pub(crate) fn set_reactor_wake_fd_shard(&self, shard: usize, fd: i32) {
        if let Some((wake_fd, pending)) = self.reactor_wakes.get(shard) {
            wake_fd.store(fd, Ordering::Release);
            pending.store(false, Ordering::Release);
        }
    }

    #[cfg(unix)]
    pub(crate) fn ack_reactor_wake_shard(&self, shard: usize) {
        if let Some((_, pending)) = self.reactor_wakes.get(shard) {
            pending.store(false, Ordering::SeqCst);
        }
    }

    #[cfg(unix)]
    #[inline]
    pub(crate) fn notify_reactor_shard(&self, shard: usize) {
        if let Some((wake_fd, pending)) = self.reactor_wakes.get(shard) {
            let fd = wake_fd.load(Ordering::Acquire);
            if fd >= 0 && !pending.swap(true, Ordering::AcqRel) {
                let byte: u8 = 1;
                // SAFETY: `fd` is a registered non-blocking pipe write end; ignoring EAGAIN/EBADF.
                let _ = unsafe { libc::write(fd, std::ptr::from_ref(&byte).cast(), 1) };
            }
        }
    }

    #[inline]
    fn notify_reactor_wake(&self, index: usize) {
        #[cfg(unix)]
        {
            let shard = self.slots[index].reactor_shard.load(Ordering::Acquire);
            let target = if shard == NO_REACTOR_SHARD {
                0
            } else {
                shard as usize
            };
            self.notify_reactor_shard(target);
        }
        #[cfg(not(unix))]
        let _ = index;
    }

    #[inline]
    fn notify_slot_after_seqcst(&self, index: usize) {
        // Paired with the waiter's `has_waiter.store(true, SeqCst)` followed by
        // `phase.load(SeqCst)`: after a `SeqCst` phase store/CAS, a `SeqCst`
        // load of `has_waiter` completes the Dekker pair without an extra fence.
        if self.slots[index].has_waiter.load(Ordering::SeqCst) {
            self.wake_slot_waiter(index);
        }
        self.notify_reactor_wake(index);
    }

    #[inline]
    fn notify_slot(&self, index: usize) {
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.slots[index].has_waiter.load(Ordering::Relaxed) {
            self.wake_slot_waiter(index);
        }
        self.notify_reactor_wake(index);
    }

    pub(crate) fn start(
        self: &Arc<Self>,
        deadline: Instant,
        account: &ResourceAccount,
        reply_type: ValueType,
    ) -> Result<(IngressRequest, ReplyPublisher), String> {
        if !(self.account.same(account) || account.is_child_of(&self.account))
            || !reply_type.is_supported_reply()
        {
            return Err(
                "result table requires its owner or direct child and a supported reply".into(),
            );
        }
        let charge = account.reserve(Resources {
            requests: 1,
            ..Resources::default()
        })?;
        self.start_with_charge(deadline, account, reply_type, charge)
    }

    pub(crate) fn start_with_charge(
        self: &Arc<Self>,
        deadline: Instant,
        account: &ResourceAccount,
        reply_type: ValueType,
        charge: Reservation,
    ) -> Result<(IngressRequest, ReplyPublisher), String> {
        if !(self.account.same(account) || account.is_child_of(&self.account))
            || !reply_type.is_supported_reply()
        {
            return Err(
                "result table requires its owner or direct child and a supported reply".into(),
            );
        }
        debug_assert!(charge.account().same(account) && charge.amount().requests == 1);
        let mut charge = Some(charge);
        while let Some(index) = self.claim_free_slot() {
            let slot_ref = &self.slots[index];
            // Exclusive ownership via the free bitmap: no caller or publisher
            // holds this slot until we publish it below.
            let generation = unsafe {
                let state = &mut *slot_ref.state.get();
                if state.generation == 0 {
                    continue;
                }
                let generation = state.generation;
                let Some(charge) = charge.take() else {
                    return Err("missing request admission charge".into());
                };
                state.pending = Some(Pending {
                    deadline,
                    outcome: None,
                    caller: true,
                    publisher: true,
                    charge,
                });
                *slot_ref.deadline.get() = deadline;
                generation
            };
            #[cfg(unix)]
            slot_ref
                .reactor_shard
                .store(NO_REACTOR_SHARD, Ordering::Relaxed);
            slot_ref.phase.store(PHASE_PENDING, Ordering::Release);
            return Ok((
                IngressRequest {
                    table: self.clone(),
                    reply_type,
                    slot: index,
                    generation,
                    active: true,
                    deadline,
                },
                ReplyPublisher {
                    table: self.clone(),
                    generation,
                    slot: index as u16,
                },
            ));
        }
        Err("ingress_requests_full".into())
    }

    #[inline]
    pub(crate) fn complete(&self, slot: u16, generation: u32, outcome: RequestOutcome) {
        match outcome {
            RequestOutcome::Reply(value) => self.finish_scalar(slot as usize, generation, value),
            other => self.finish(slot as usize, generation, other),
        }
    }

    #[inline]
    pub(crate) fn abandon(&self, slot: u16, generation: u32) {
        self.finish(slot as usize, generation, RequestOutcome::Failed);
    }

    fn finish_scalar(&self, index: usize, generation: u32, value: i64) {
        let slot_ref = &self.slots[index];
        // `deadline` is initialized in `start()` before the publisher is
        // created and never mutated until the slot is retired.
        let deadline = unsafe { *slot_ref.deadline.get() };
        if Instant::now() < deadline {
            slot_ref.scalar_value.store(value, Ordering::Relaxed);
            if slot_ref
                .phase
                .compare_exchange(
                    PHASE_PENDING,
                    PHASE_SCALAR_READY,
                    Ordering::SeqCst,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                self.notify_slot_after_seqcst(index);
                return;
            }
        }
        self.finish(index, generation, RequestOutcome::Reply(value));
    }

    fn finish(&self, index: usize, generation: u32, outcome: RequestOutcome) {
        let mut slot = self.slots[index].lock();
        if slot.generation != generation {
            return;
        }
        let Some(pending) = &mut slot.pending else {
            return;
        };
        if !pending.publisher {
            return;
        }
        if pending.outcome.is_none() {
            pending.outcome = Some(if Instant::now() >= pending.deadline {
                RequestOutcome::TimedOut
            } else {
                outcome
            });
        }
        pending.publisher = false;
        self.slots[index]
            .phase
            .store(PHASE_SLOW_READY, Ordering::Release);
        let thread = slot.waiter.take();
        self.slots[index].has_waiter.store(false, Ordering::Release);
        let (retired, reusable) = retire(&mut slot);
        drop(slot);
        if reusable {
            self.release_free_slot(index);
        }
        drop(retired);
        if let Some(thread) = thread {
            thread.unpark();
        }
        self.notify_reactor_wake(index);
    }
}

fn retire(slot: &mut SlotState) -> (Option<Reservation>, bool) {
    if slot
        .pending
        .as_ref()
        .is_some_and(|pending| !pending.caller && !pending.publisher)
    {
        let charge = slot.pending.take().map(|pending| pending.charge);
        slot.generation = slot.generation.checked_add(1).unwrap_or(0);
        (charge, slot.generation != 0)
    } else {
        (None, false)
    }
}

#[cfg(test)]
mod tests;
