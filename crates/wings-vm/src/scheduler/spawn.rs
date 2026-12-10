use super::*;

impl Shared {
    /// Language-level `spawn`: derives the child's configuration from its own
    /// actor type rather than copying the parent's.
    ///
    /// - heap: none when `target` never touches the heap; otherwise the
    ///   parent's record capacity, or `CHILD_HEAP_RECORDS` when the parent
    ///   has no heap (a heap-free parent may spawn a record-state child);
    /// - mailbox: the parent's size clamped to `CHILD_MAILBOX`;
    /// - limits: the parent's byte/message/request ceilings, with `processes`
    ///   set to 1 since a process account only ever holds itself.
    pub(super) fn spawn_child(
        &self,
        target: &ScalarModule,
        parent: &SharedMailbox,
    ) -> Result<(SchedulerPid, i64), String> {
        let heap_records = target.manifest().uses_heap.then(|| {
            parent
                .inner
                .heap_records
                .map_or(CHILD_HEAP_RECORDS, |records| usize::from(records.get()))
        });
        let limits = Resources {
            processes: 1,
            ..parent.inner.account.limit()
        };
        let mailbox = parent.capacity().min(CHILD_MAILBOX);
        self.spawn_actor(target, limits, mailbox, heap_records, None, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_actor(
        &self,
        module: &ScalarModule,
        limits: Resources,
        mailbox: usize,
        heap_records: Option<usize>,
        pool: Option<&StackPool>,
        termination: Option<supervisor::ExitPublisher>,
    ) -> Result<(SchedulerPid, i64), String> {
        if !(1..=MAX_MAILBOX).contains(&mailbox) {
            return Err("scheduler mailbox requires 1..=256 slots".into());
        }
        if self.run_queues.closed.load(Ordering::Acquire) {
            return Err(crate::VmError::SchedulerClosed.into());
        }
        module.validate_vm(&self.tenant)?;
        let (index, generation) = self.slot_pool.claim_slot()?;
        let pid = SchedulerPid {
            scheduler: self.identity,
            slot: index as u32,
            generation,
        };
        let result = (|| {
            let account = self.tenant.process_accounted(limits)?;
            let stash_cap = if mailbox > 1 {
                mailbox.min(CLAIM_PREFETCH)
            } else {
                1
            };
            let ring_len = mailbox + 1;
            let extra_segments = ring_len.div_ceil(MAILBOX_SEGMENT_SIZE).saturating_sub(1);
            let charge = account
                .reserve_actor(
                    (std::mem::size_of::<Actor>()
                        + std::mem::size_of::<SharedMailboxInner>()
                        + 2 * std::mem::size_of::<usize>()
                        + extra_segments * std::mem::size_of::<std::sync::atomic::AtomicPtr<u8>>()
                        // Only the first segment is charged up front; growth
                        // segments are charged when the mailbox first fills
                        // past them (`SharedMailboxInner::alloc_segment`).
                        + ring_len.min(MAILBOX_SEGMENT_SIZE) * std::mem::size_of::<SeqSlot>()
                        + stash_cap * std::mem::size_of::<Envelope>()) as u64,
                )
                .map_err(String::from)?;
            let extra_segs = if extra_segments == 0 {
                Box::new([])
            } else {
                storage(extra_segments, || {
                    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut())
                })?
            };
            let stash = VecDeque::new();
            let (image, committed_state) = if let Some(pool) = pool {
                let bound = pool.for_process(&account)?;
                let process = if let Some(records) = heap_records {
                    module.instantiate_with_heap(&bound, &account, records)?
                } else {
                    module.instantiate_in_pool(&bound)?
                };
                let committed_state =
                    (!module.manifest().state.is_reference()).then_some(process.state);
                (process.detach(), committed_state)
            } else {
                let image = module.instantiate_detached(&account, heap_records)?;
                let committed_state =
                    (!module.manifest().state.is_reference()).then_some(image.state());
                (image, committed_state)
            };
            let cancellation = CancellationToken::new_accounted(&account)?;
            let capability = wings_abi::encode_capability(self.identity, pid.slot, pid.generation)
                .ok_or("scheduler actor capabilities exhausted")?;
            let heap_records_nz = heap_records
                .and_then(|n| u16::try_from(n).ok())
                .and_then(std::num::NonZeroU16::new);
            let shared_mailbox = SharedMailbox::new(
                pid,
                module.clone(),
                account.clone(),
                self.replies.clone(),
                cancellation,
                image,
                committed_state,
                extra_segs,
                ring_len,
                heap_records_nz,
                stash,
                self.contention_observation.clone(),
            );
            let charge_bytes =
                u32::try_from(charge.into_raw_actor_bytes()).expect("actor charge bytes fits");
            Ok::<_, String>((
                Actor {
                    mailbox: ActorMailbox::new(shared_mailbox),
                    capability_grant: None,
                    termination,
                    charge_bytes,
                    stopping: false,
                },
                capability,
            ))
        })();
        let (actor, capability) = match result {
            Ok(built) => built,
            Err(error) => {
                self.slot_pool.release_uninstalled(index, generation);
                return Err(error);
            }
        };
        let mut state = self.lock();
        let segment = if state.closed {
            Err(crate::VmError::SchedulerClosed.into())
        } else {
            state
                .slots
                .ensure(index)
                .and_then(|_| self.fast_slots.ensure(index))
                .map(|_| ())
        };
        if let Err(error) = segment {
            drop(state);
            actor.mailbox.retire_clear();
            self.slot_pool.release_uninstalled(index, generation);
            drop(actor);
            return Err(error);
        }
        {
            state.slots[index].generation = generation;
            state.slots[index].creating = false;
            let displaced = self.fast_slots[index].set(generation, &actor.mailbox);
            state.slots[index].actor = Some(actor);
            self.slot_pool.mark_installed(index);
            drop(state);
            if let Some(prev) = displaced {
                prev.reclaim(self.fast_slot_contention());
            }
            Ok((pid, capability))
        }
    }
}
