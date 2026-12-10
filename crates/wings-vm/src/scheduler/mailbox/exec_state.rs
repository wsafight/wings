use super::*;

pub(in crate::scheduler) const NO_WORKER: u8 = u8::MAX;

pub(in crate::scheduler) struct ActorExecState {
    pub(in crate::scheduler) image: Option<DetachedProcess>,
    // `u8` with `NO_WORKER` for `None`: a scheduler runs at most 16 workers,
    // and `Option<usize>` (16 B each) dominated this per-actor control block.
    pub(in crate::scheduler) owner: u8,
    pub(in crate::scheduler) last_worker: u8,
    pub(in crate::scheduler) migrations: u64,
    pub(in crate::scheduler) execution: Option<Box<ExecutionSnapshot>>,
    pub(in crate::scheduler) committed_state: Option<i64>,
    pub(in crate::scheduler) queued: bool,
    pub(in crate::scheduler) retired: bool,
}

impl ActorExecState {
    #[inline]
    pub(in crate::scheduler) fn owner(&self) -> Option<usize> {
        (self.owner != NO_WORKER).then(|| usize::from(self.owner))
    }

    #[inline]
    pub(in crate::scheduler) fn set_owner(&mut self, worker: Option<usize>) {
        debug_assert!(worker.is_none_or(|w| w < usize::from(NO_WORKER)));
        self.owner = worker.map_or(NO_WORKER, |w| w as u8);
    }

    #[inline]
    pub(in crate::scheduler) fn last_worker(&self) -> Option<usize> {
        (self.last_worker != NO_WORKER).then(|| usize::from(self.last_worker))
    }

    #[inline]
    pub(in crate::scheduler) fn set_last_worker(&mut self, worker: Option<usize>) {
        debug_assert!(worker.is_none_or(|w| w < usize::from(NO_WORKER)));
        self.last_worker = worker.map_or(NO_WORKER, |w| w as u8);
    }

    #[inline]
    pub(in crate::scheduler) fn set_execution(&mut self, snapshot: Option<ExecutionSnapshot>) {
        match (&mut self.execution, snapshot) {
            (Some(boxed), Some(snap)) => **boxed = snap,
            (slot, Some(snap)) => *slot = Some(Box::new(snap)),
            (slot, None) => *slot = None,
        }
    }

    #[inline]
    pub(in crate::scheduler) fn execution_snapshot(&self) -> Option<ExecutionSnapshot> {
        self.execution.as_deref().copied()
    }
}

pub(in crate::scheduler) struct ActorExecGuard<'mailbox> {
    pub(in crate::scheduler) inner: &'mailbox SharedMailboxInner,
}

impl std::ops::Deref for ActorExecGuard<'_> {
    type Target = ActorExecState;
    fn deref(&self) -> &Self::Target {
        unsafe { &*self.inner.exec.get() }
    }
}

impl std::ops::DerefMut for ActorExecGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.inner.exec.get() }
    }
}

impl Drop for ActorExecGuard<'_> {
    fn drop(&mut self) {
        self.inner.exec_locked.store(false, Ordering::Release);
    }
}
