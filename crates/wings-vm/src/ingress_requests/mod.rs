use std::cell::{Cell, UnsafeCell};
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::thread::Thread;
use std::time::{Duration, Instant};

use wings_abi::ValueType;

use crate::{RequestOutcome, Reservation, ResourceAccount, Resources};

const MAX_BITMAP_WORDS: usize = 4;
const MAX_BITMAP_SLOTS: usize = MAX_BITMAP_WORDS * 64;

const PHASE_PENDING: u8 = 0;
const PHASE_SCALAR_READY: u8 = 1;
const PHASE_SLOW_PENDING: u8 = 2;
const PHASE_SLOW_READY: u8 = 3;

pub struct IngressRequest {
    table: Arc<ReplyTable>,
    reply_type: ValueType,
    slot: usize,
    generation: u64,
    active: bool,
    deadline: Instant,
}

pub(crate) struct ReplyPublisher {
    table: Arc<ReplyTable>,
    generation: u64,
    slot: u32,
}

#[repr(align(64))]
struct AlignedWord(AtomicU64);

impl Deref for AlignedWord {
    type Target = AtomicU64;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

pub(crate) struct ReplyTable {
    slots: Box<[ReplySlot]>,
    free: [AlignedWord; MAX_BITMAP_WORDS],
    account: ResourceAccount,
    _charge: Reservation,
}

#[repr(align(64))]
struct ReplySlot {
    locked: AtomicBool,
    phase: AtomicU8,
    has_waiter: AtomicBool,
    scalar_value: AtomicI64,
    deadline: UnsafeCell<Instant>,
    state: UnsafeCell<SlotState>,
}

// Safety: `SlotState` is only accessed while `locked` is held with Acquire/Release ordering,
// and `SlotState` (`u64` + `Option<Pending>` + `Option<Thread>`) is `Send`.
unsafe impl Send for ReplySlot {}
unsafe impl Sync for ReplySlot {}

struct SlotState {
    generation: u64,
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
            return Err("ingress result capacity exceeds 256 slots".into());
        }
        let charge = account.reserve(Resources {
            bytes: (std::mem::size_of::<Self>()
                + capacity * std::mem::size_of::<ReplySlot>()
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
            scalar_value: AtomicI64::new(0),
            deadline: UnsafeCell::new(now),
            state: UnsafeCell::new(SlotState {
                generation: 1,
                pending: None,
                waiter: None,
            }),
        });
        let mut mask = [0u64; MAX_BITMAP_WORDS];
        for index in 0..capacity {
            mask[index / 64] |= 1u64 << (index % 64);
        }
        Ok(Arc::new(Self {
            slots: slots.into_boxed_slice(),
            free: mask.map(|word| AlignedWord(AtomicU64::new(word))),
            account: account.clone(),
            _charge: charge,
        }))
    }

    fn claim_free_slot(&self) -> Option<usize> {
        let words = self.slots.len().div_ceil(64).min(MAX_BITMAP_WORDS);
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

    #[inline]
    fn notify_slot_after_seqcst(&self, index: usize) {
        // Paired with the waiter's `has_waiter.store(true, SeqCst)` followed by
        // `phase.load(SeqCst)`: after a `SeqCst` phase store/CAS, a `SeqCst`
        // load of `has_waiter` completes the Dekker pair without an extra fence.
        if self.slots[index].has_waiter.load(Ordering::SeqCst) {
            self.wake_slot_waiter(index);
        }
    }

    #[inline]
    fn notify_slot(&self, index: usize) {
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.slots[index].has_waiter.load(Ordering::Relaxed) {
            self.wake_slot_waiter(index);
        }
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
                    slot: index as u32,
                },
            ));
        }
        Err("ingress_requests_full".into())
    }

    fn finish_scalar(&self, index: usize, generation: u64, value: i64) {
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

    fn finish(&self, index: usize, generation: u64, outcome: RequestOutcome) {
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

impl IngressRequest {
    pub fn reply_type(&self) -> ValueType {
        self.reply_type
    }

    #[inline]
    fn retire_scalar_ready(&self) -> i64 {
        let slot_ref = &self.table.slots[self.slot];
        let value = slot_ref.scalar_value.load(Ordering::Relaxed);
        // Publisher already transitioned `PHASE_PENDING -> PHASE_SCALAR_READY`
        // and will never touch `slot_ref` again; caller has exclusive ownership
        // until `release_free_slot`.
        let (retired, reusable) = unsafe {
            let state = &mut *slot_ref.state.get();
            let charge = state.pending.take().map(|pending| pending.charge);
            state.generation = state.generation.checked_add(1).unwrap_or(0);
            (charge, state.generation != 0)
        };
        if reusable {
            self.table.release_free_slot(self.slot);
        }
        drop(retired);
        value
    }

    pub fn try_take(&mut self) -> Result<Option<RequestOutcome>, String> {
        if !self.active {
            return Err(crate::VmError::RequestAlreadyConsumed.into());
        }
        let slot_ref = &self.table.slots[self.slot];
        let phase = slot_ref.phase.load(Ordering::Acquire);
        if phase == PHASE_SCALAR_READY {
            self.active = false;
            return Ok(Some(RequestOutcome::Reply(self.retire_scalar_ready())));
        }
        let mut now = None;
        if phase != PHASE_SLOW_READY {
            let current = Instant::now();
            if current < self.deadline {
                return Ok(None);
            }
            if phase == PHASE_PENDING
                && slot_ref
                    .phase
                    .compare_exchange(
                        PHASE_PENDING,
                        PHASE_SLOW_PENDING,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .err()
                    == Some(PHASE_SCALAR_READY)
            {
                self.active = false;
                return Ok(Some(RequestOutcome::Reply(self.retire_scalar_ready())));
            }
            now = Some(current);
        }
        let mut slot = slot_ref.lock();
        let Some(pending) = slot.pending.as_mut() else {
            return Err(crate::VmError::RequestAlreadyConsumed.into());
        };
        if pending.outcome.is_none() && now.unwrap_or_else(Instant::now) >= pending.deadline {
            pending.outcome = Some(RequestOutcome::TimedOut);
        }
        let outcome = if !pending.publisher {
            pending.outcome.take()
        } else {
            pending.outcome.clone()
        };
        if outcome.is_some() {
            pending.caller = false;
            self.active = false;
        }
        let (retired, reusable) = retire(&mut slot);
        drop(slot);
        if reusable {
            self.table.release_free_slot(self.slot);
        }
        drop(retired);
        Ok(outcome)
    }

    pub fn wait(&mut self, max_wait: Duration) -> Result<Option<RequestOutcome>, String> {
        // Guard against pathological overflow (e.g. `Duration::MAX`) while
        // deferring the `Instant::now()` clock read until we actually miss the
        // fast ready/spin paths.
        const MAX_SAFE_WAIT: Duration = Duration::from_secs(3600 * 24 * 365 * 100);
        let mut cached_end = if max_wait > MAX_SAFE_WAIT {
            Some(
                Instant::now()
                    .checked_add(max_wait)
                    .ok_or("ingress result wait deadline overflow")?,
            )
        } else {
            None
        };
        if !self.active {
            return Err(crate::VmError::RequestAlreadyConsumed.into());
        }
        let slot_ref = &self.table.slots[self.slot];
        if slot_ref.is_ready(Ordering::Acquire) {
            return self.try_take();
        }
        if max_wait.is_zero() {
            if Instant::now() >= self.deadline {
                return self.try_take();
            }
            return Ok(None);
        }
        let mut backoff = crate::scheduler::locks::Backoff::new();
        for _ in 0..16 {
            backoff.spin();
            if slot_ref.is_ready(Ordering::Acquire) {
                return self.try_take();
            }
        }
        let end = match cached_end.take() {
            Some(end) => end,
            None => Instant::now()
                .checked_add(max_wait)
                .ok_or("ingress result wait deadline overflow")?,
        };
        let current = std::thread::current();
        struct WaiterGuard<'slot>(&'slot ReplySlot);
        impl Drop for WaiterGuard<'_> {
            fn drop(&mut self) {
                if self.0.has_waiter.load(Ordering::Relaxed) {
                    let mut slot = self.0.lock();
                    slot.waiter = None;
                    self.0.has_waiter.store(false, Ordering::Release);
                }
            }
        }
        let _guard = WaiterGuard(slot_ref);
        loop {
            {
                let mut slot = slot_ref.lock();
                slot.waiter = Some(current.clone());
                slot_ref.has_waiter.store(true, Ordering::SeqCst);
            }
            let ready = slot_ref.is_ready(Ordering::SeqCst);
            let now = Instant::now();
            if ready || now >= self.deadline {
                drop(_guard);
                return self.try_take();
            }
            if now >= end {
                return Ok(None);
            }
            let duration = end.min(self.deadline).saturating_duration_since(now);
            std::thread::park_timeout(duration);
        }
    }

    pub fn cancel(&self) -> Result<(), String> {
        if !self.active {
            return Err(crate::VmError::RequestAlreadyConsumed.into());
        }
        let slot_ref = &self.table.slots[self.slot];
        if slot_ref
            .phase
            .compare_exchange(
                PHASE_PENDING,
                PHASE_SLOW_PENDING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .err()
            == Some(PHASE_SCALAR_READY)
        {
            self.table.notify_slot(self.slot);
            return Ok(());
        }
        let mut slot = slot_ref.lock();
        let Some(pending) = slot.pending.as_mut() else {
            return Err(crate::VmError::RequestAlreadyConsumed.into());
        };
        if pending.outcome.is_none() {
            pending.outcome = Some(if Instant::now() >= pending.deadline {
                RequestOutcome::TimedOut
            } else {
                RequestOutcome::Cancelled
            });
        }
        slot_ref.phase.store(PHASE_SLOW_READY, Ordering::SeqCst);
        let thread = slot.waiter.take();
        slot_ref.has_waiter.store(false, Ordering::Release);
        drop(slot);
        if let Some(thread) = thread {
            thread.unpark();
        }
        Ok(())
    }
}

impl Drop for IngressRequest {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let slot_ref = &self.table.slots[self.slot];
        if slot_ref
            .phase
            .compare_exchange(
                PHASE_PENDING,
                PHASE_SLOW_PENDING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .err()
            == Some(PHASE_SCALAR_READY)
        {
            let _ = self.retire_scalar_ready();
            return;
        }
        let mut slot = slot_ref.lock();
        if slot.generation != self.generation {
            return;
        }
        if let Some(pending) = &mut slot.pending {
            pending.caller = false;
            if pending.outcome.is_none() {
                pending.outcome = Some(RequestOutcome::Cancelled);
            }
        }
        let (retired, reusable) = retire(&mut slot);
        drop(slot);
        if reusable {
            self.table.release_free_slot(self.slot);
        }
        drop(retired);
    }
}

impl ReplyPublisher {
    #[inline]
    fn finish_once(self, outcome: RequestOutcome) {
        let me = std::mem::ManuallyDrop::new(self);
        let table = unsafe { std::ptr::read(&me.table) };
        table.finish(me.slot as usize, me.generation, outcome);
    }

    pub(crate) fn complete_string(self, value: crate::StringReply) {
        self.finish_once(RequestOutcome::ReplyString(value));
    }
    pub(crate) fn complete_list(self, value: crate::IntListReply) {
        self.finish_once(RequestOutcome::ReplyList(value));
    }

    pub(crate) fn complete_bytes(self, value: crate::BytesReply) {
        self.finish_once(RequestOutcome::ReplyBytes(value));
    }
    pub(crate) fn complete(self, value: i64) {
        let me = std::mem::ManuallyDrop::new(self);
        let table = unsafe { std::ptr::read(&me.table) };
        table.finish_scalar(me.slot as usize, me.generation, value);
    }

    pub(crate) fn complete_record(self, value: crate::RecordReply) {
        self.finish_once(RequestOutcome::ReplyRecord(value));
    }
}

impl Drop for ReplyPublisher {
    fn drop(&mut self) {
        self.table
            .finish(self.slot as usize, self.generation, RequestOutcome::Failed);
    }
}

#[cfg(test)]
mod tests;
