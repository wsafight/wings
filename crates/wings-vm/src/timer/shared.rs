use super::*;

#[repr(align(64))]
pub(super) struct SharedWorkerSlot {
    pub(super) packed: AtomicU64,
    token: OnceLock<PreemptionToken>,
}

pub(super) struct SharedControl {
    base: Instant,
    pub(super) slots: Box<[SharedWorkerSlot]>,
    sleeping_until_ns: AtomicU64,
    state: Mutex<State>,
    changed: Condvar,
}

pub(crate) struct SharedDeadlineTimer {
    thread: Option<JoinHandle<()>>,
    pub(super) control: Arc<SharedControl>,
    _charge: Reservation,
}

pub(crate) struct SharedTimerHandle {
    control: Arc<SharedControl>,
    index: usize,
    preemption: PreemptionToken,
    // Worker-local mirror of whether this handle currently owns an armed
    // deadline in `control.slots[index]`, avoiding redundant `disarm_slot`
    // atomics on already-disarmed paths and enabling batch-level quantum reuse.
    armed: std::cell::Cell<bool>,
}

impl SharedDeadlineTimer {
    pub(crate) fn new(tenant: &ResourceAccount, workers: usize) -> Result<Self, String> {
        Self::new_with_stack_check(tenant, workers, crate::native_stack::check_current)
    }

    fn new_with_stack_check(
        tenant: &ResourceAccount,
        workers: usize,
        stack_check: impl FnOnce(usize) -> Result<(), &'static str> + Send + 'static,
    ) -> Result<Self, String> {
        let page_bytes = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
            .map_err(|_| "failed to query timer OS page size")?;
        if !page_bytes.is_power_of_two() {
            return Err("unsupported timer OS page size".into());
        }
        let slots_bytes = workers
            .checked_mul(std::mem::size_of::<SharedWorkerSlot>())
            .ok_or("shared timer slot charge overflow")?;
        let charge = tenant.reserve(Resources {
            bytes: (TIMER_STACK_BYTES + 2 * page_bytes + TIMER_CONTROL_BYTES + slots_bytes) as u64,
            ..Resources::default()
        })?;
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(workers)
            .map_err(|_| "shared timer slot allocation failed")?;
        for _ in 0..workers {
            slots.push(SharedWorkerSlot {
                packed: AtomicU64::new(0),
                token: OnceLock::new(),
            });
        }
        let control = Arc::new(SharedControl {
            base: Instant::now(),
            slots: slots.into_boxed_slice(),
            sleeping_until_ns: AtomicU64::new(0),
            state: crate::native_sync::mutex(State {
                startup: None,
                stopped: false,
            }),
            changed: crate::native_sync::condvar(),
        });
        let shared = control.clone();
        let stack_bytes = TIMER_STACK_BYTES + 2 * page_bytes;
        let thread = thread::Builder::new()
            .name("wings-deadline-shared".into())
            .stack_size(TIMER_STACK_BYTES)
            .spawn(move || {
                let status = stack_check(stack_bytes);
                let mut state = shared
                    .state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                state.startup = Some(status);
                shared.changed.notify_one();
                drop(state);
                if status.is_ok() {
                    run_shared(shared);
                }
            })
            .map_err(|error| format!("failed to create shared scheduler timer: {error}"))?;
        let timer = Self {
            thread: Some(thread),
            control,
            _charge: charge,
        };
        let status = {
            let mut state = timer
                .control
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            loop {
                if let Some(result) = state.startup {
                    break result;
                }
                state = timer
                    .control
                    .changed
                    .wait(state)
                    .unwrap_or_else(|error| error.into_inner());
            }
        };
        status?;
        Ok(timer)
    }

    pub(crate) fn handle(&self, index: usize, preemption: PreemptionToken) -> SharedTimerHandle {
        let _ = self.control.slots[index].token.set(preemption.clone());
        SharedTimerHandle {
            control: self.control.clone(),
            index,
            preemption,
            armed: std::cell::Cell::new(false),
        }
    }
}

impl Drop for SharedDeadlineTimer {
    fn drop(&mut self) {
        for slot in self.control.slots.iter() {
            disarm_slot(&slot.packed);
            if let Some(token) = slot.token.get() {
                token.clear();
            }
        }
        {
            let mut state = self
                .control
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.stopped = true;
            self.control.changed.notify_one();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl SharedTimerHandle {
    pub(crate) fn arm_after(&self, quantum: Duration) -> Result<(), String> {
        let now = Instant::now();
        let deadline = now
            .checked_add(quantum)
            .ok_or("scheduler timer deadline overflow")?;
        let packed = &self.control.slots[self.index].packed;
        if self.armed.get() {
            disarm_slot(packed);
            self.armed.set(false);
        }
        self.preemption.clear();
        if deadline <= now {
            self.preemption.request();
            return Ok(());
        }
        let target_ns = offset_ns(self.control.base, deadline);
        packed.store(pack_deadline(target_ns) | ARMED_BIT, Ordering::SeqCst);
        self.armed.set(true);
        if target_ns < self.control.sleeping_until_ns.load(Ordering::SeqCst) {
            let _state = self
                .control
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.control.changed.notify_one();
        }
        Ok(())
    }

    /// Reuses an already-armed quantum deadline across consecutive short
    /// slices in the same actor batch, eliminating per-message `Instant::now()`
    /// and `SeqCst` arm/disarm traffic while bounding total batch runtime by
    /// one `quantum`.
    #[inline]
    pub(crate) fn ensure_armed_for_batch(&self, quantum: Duration) -> Result<(), String> {
        if self.armed.get() && self.preemption.flag.load(Ordering::Relaxed) == 0 {
            return Ok(());
        }
        self.arm_after(quantum)
    }

    #[inline]
    pub(crate) fn preemption_triggered(&self) -> bool {
        self.preemption.flag.load(Ordering::Relaxed) != 0
    }

    pub(crate) fn disarm(&self) {
        if self.armed.replace(false) {
            disarm_slot(&self.control.slots[self.index].packed);
        }
        if self.preemption.flag.load(Ordering::Relaxed) != 0 {
            self.preemption.clear();
        }
    }
}

fn disarm_slot(packed: &AtomicU64) {
    let mut backoff = crate::scheduler::locks::Backoff::new();
    loop {
        let word = packed.load(Ordering::Acquire);
        if word & FIRING_BIT != 0 {
            backoff.snooze();
            continue;
        }
        if word & ARMED_BIT == 0 {
            break;
        }
        if packed
            .compare_exchange_weak(word, word & !ARMED_BIT, Ordering::SeqCst, Ordering::Acquire)
            .is_ok()
        {
            break;
        }
    }
}

fn run_shared(control: Arc<SharedControl>) {
    let mut coaster_until_ns = 0u64;
    loop {
        let mut earliest = DISARMED_NS;
        let mut fired_any = false;
        let now_ns = offset_ns(control.base, Instant::now());
        for slot in control.slots.iter() {
            let word = slot.packed.load(Ordering::Acquire);
            if word & ARMED_BIT == 0 {
                continue;
            }
            let target_ns = packed_ns(word);
            if target_ns <= now_ns {
                if slot
                    .packed
                    .compare_exchange(word, word | FIRING_BIT, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    if let Some(token) = slot.token.get() {
                        token.request();
                    }
                    slot.packed
                        .fetch_and(!(ARMED_BIT | FIRING_BIT), Ordering::SeqCst);
                    fired_any = true;
                }
            } else if target_ns < earliest {
                earliest = target_ns;
            }
        }
        if fired_any {
            continue;
        }
        if earliest != DISARMED_NS {
            coaster_until_ns = coaster_until_ns.max(earliest);
            let state = control
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.stopped {
                break;
            }
            control.sleeping_until_ns.store(earliest, Ordering::SeqCst);
            let mut earlier_appeared = false;
            for slot in control.slots.iter() {
                let recheck = slot.packed.load(Ordering::SeqCst);
                if recheck & ARMED_BIT != 0 && packed_ns(recheck) < earliest {
                    earlier_appeared = true;
                    break;
                }
            }
            if earlier_appeared {
                control.sleeping_until_ns.store(0, Ordering::Release);
                continue;
            }
            let now_ns = offset_ns(control.base, Instant::now());
            if earliest > now_ns {
                drop(
                    control
                        .changed
                        .wait_timeout(state, Duration::from_nanos(earliest - now_ns))
                        .unwrap_or_else(|poisoned| poisoned.into_inner()),
                );
            }
            control.sleeping_until_ns.store(0, Ordering::Release);
        } else {
            let state = control
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.stopped {
                break;
            }
            let now_ns = offset_ns(control.base, Instant::now());
            if coaster_until_ns > now_ns {
                control
                    .sleeping_until_ns
                    .store(coaster_until_ns, Ordering::SeqCst);
                let mut rearmed_earlier = false;
                for slot in control.slots.iter() {
                    let recheck = slot.packed.load(Ordering::SeqCst);
                    if recheck & ARMED_BIT != 0 && packed_ns(recheck) < coaster_until_ns {
                        rearmed_earlier = true;
                        break;
                    }
                }
                if rearmed_earlier {
                    control.sleeping_until_ns.store(0, Ordering::Release);
                    continue;
                }
                drop(
                    control
                        .changed
                        .wait_timeout(state, Duration::from_nanos(coaster_until_ns - now_ns))
                        .unwrap_or_else(|poisoned| poisoned.into_inner()),
                );
                control.sleeping_until_ns.store(0, Ordering::Release);
                continue;
            }
            coaster_until_ns = 0;
            control
                .sleeping_until_ns
                .store(DISARMED_NS, Ordering::SeqCst);
            let any_armed = control
                .slots
                .iter()
                .any(|slot| slot.packed.load(Ordering::SeqCst) & ARMED_BIT != 0);
            if any_armed {
                control.sleeping_until_ns.store(0, Ordering::Release);
                continue;
            }
            drop(
                control
                    .changed
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            );
            control.sleeping_until_ns.store(0, Ordering::Release);
        }
    }
}
