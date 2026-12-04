use super::*;

pub(super) struct DemandState {
    pub(super) cached: Vec<CachedStack>,
    pub(super) direct_parked: Option<Reservation>,
    active: usize,
    parked: usize,
}

pub(crate) struct CachedStack {
    mapping: DefaultStack,
    charge: Reservation,
}

pub(crate) enum DirectStackLease {
    Cached {
        cached: CachedStack,
        _control: Reservation,
    },
    Cold(Reservation),
    Borrowed {
        tenant_charge: Reservation,
        process: ResourceAccount,
        bytes: u64,
    },
}

pub(crate) struct FiberStack {
    mapping: DefaultStack,
    page_bytes: usize,
}

impl FiberStack {
    pub(crate) fn managed_limit(&self) -> usize {
        self.mapping.limit().get() + self.page_bytes + SLOW_PATH_STACK_BYTES
    }
}

unsafe impl Stack for FiberStack {
    fn base(&self) -> StackPointer {
        self.mapping.base()
    }

    fn limit(&self) -> StackPointer {
        self.mapping.limit()
    }
}

impl StackPool {
    pub(crate) fn new_on_demand(
        tenant: &ResourceAccount,
        capacity: usize,
        max_cached: usize,
    ) -> Result<Self, String> {
        wings_abi::host_target()?;
        if tenant.level() != ResourceLevel::Tenant
            || !(1..=16384).contains(&capacity)
            || max_cached > capacity
        {
            return Err(
                "on-demand stacks require a tenant, 1..=16384 slots and bounded cache".into(),
            );
        }
        let page_bytes = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
            .map_err(|_| "failed to query OS page size")?;
        if !page_bytes.is_power_of_two() || page_bytes < STACK_ALIGNMENT {
            return Err("unsupported OS stack page size".into());
        }
        let slot_bytes = EXECUTION_STACK_BYTES
            .checked_add(page_bytes - 1)
            .map(|bytes| bytes & !(page_bytes - 1))
            .and_then(|bytes| bytes.checked_add(page_bytes))
            .ok_or(crate::VmError::StackSizeOverflow)?;
        let metadata_bytes = std::mem::size_of::<PoolInner>()
            + std::mem::size_of::<StackPool>()
            + 2 * std::mem::size_of::<usize>()
            + max_cached * std::mem::size_of::<CachedStack>();
        let metadata = tenant.reserve(Resources {
            bytes: metadata_bytes as u64,
            ..Resources::default()
        })?;
        let mut cached = Vec::new();
        cached
            .try_reserve_exact(max_cached)
            .map_err(|_| "on-demand stack cache allocation failed")?;
        Ok(Self {
            inner: Rc::new(PoolInner {
                mapping: None,
                mapping_bytes: 0,
                slot_bytes,
                page_bytes,
                capacity,
                max_cached,
                state: RefCell::new(PoolState {
                    free: Vec::new(),
                    cached: Vec::new(),
                    active: 0,
                    reset_failures: 0,
                    charges: Vec::new(),
                }),
                accounting: Some(PoolAccounting {
                    tenant: tenant.clone(),
                    _metadata: metadata,
                    charged_bytes: metadata_bytes as u64,
                }),
                demand: Some(RefCell::new(DemandState {
                    cached,
                    direct_parked: None,
                    active: 0,
                    parked: 0,
                })),
            }),
            process: None,
        })
    }

    pub(crate) fn max_cached_slots(&self) -> usize {
        self.inner.max_cached
    }

    fn demand_state(&self) -> Result<std::cell::RefMut<'_, DemandState>, String> {
        self.inner
            .demand
            .as_ref()
            .ok_or_else(|| "stack pool is not configured for on-demand allocation".to_string())?
            .try_borrow_mut()
            .map_err(|_| "on-demand stack pool state is already borrowed".to_string())
    }

    pub(crate) fn allocate_fiber_stack(
        &self,
        process: &ResourceAccount,
    ) -> Result<(FiberStack, Reservation), String> {
        let mut state = self.demand_state()?;
        if state.active == self.inner.capacity {
            return Err(crate::VmError::StackPoolExhausted.into());
        }
        let CachedStack { mapping, charge } = if let Some(mut cached) = state.cached.pop() {
            if let Err(err) = cached.charge.transfer(process) {
                state.cached.push(cached);
                return Err(err);
            }
            cached
        } else {
            let charge = process.reserve(Resources {
                bytes: self.inner.slot_bytes as u64,
                ..Resources::default()
            })?;
            let mapping = DefaultStack::new(EXECUTION_STACK_BYTES)
                .map_err(|error| format!("allocate on-demand stack: {error}"))?;
            if mapping.base().get() - mapping.limit().get() != self.inner.slot_bytes {
                return Err("unexpected on-demand stack mapping size".into());
            }
            CachedStack { mapping, charge }
        };
        state.active += 1;
        Ok((
            FiberStack {
                mapping,
                page_bytes: self.inner.page_bytes,
            },
            charge,
        ))
    }

    pub(crate) fn borrow_parked_fiber_direct(
        &self,
        charge: &Reservation,
        process: &ResourceAccount,
    ) -> Result<u64, String> {
        let mut state = self.demand_state()?;
        if state.active == self.inner.capacity {
            return Err(crate::VmError::StackPoolExhausted.into());
        }
        let bytes = charge.amount().bytes;
        if !process.try_add_bytes_local(bytes) {
            return Err(crate::VmError::ResourceExhausted(process.level()).into());
        }
        state.parked = state.parked.saturating_sub(1);
        state.active += 1;
        Ok(bytes)
    }

    pub(crate) fn return_borrowed_parked_fiber(
        &self,
        process: &ResourceAccount,
        bytes: u64,
        allow_park: bool,
    ) -> bool {
        let Some(demand) = self.inner.demand.as_ref() else {
            return false;
        };
        let mut state = demand.borrow_mut();
        process.sub_bytes_local(bytes);
        state.active = state.active.saturating_sub(1);
        if allow_park && state.cached.len() + state.parked < self.inner.max_cached {
            state.parked += 1;
            true
        } else {
            false
        }
    }

    pub(crate) fn activate_parked_fiber(
        &self,
        charge: &mut Reservation,
        process: &ResourceAccount,
    ) -> Result<(), String> {
        let mut state = self.demand_state()?;
        if state.active == self.inner.capacity {
            return Err(crate::VmError::StackPoolExhausted.into());
        }
        charge.transfer(process)?;
        state.parked = state.parked.saturating_sub(1);
        state.active += 1;
        Ok(())
    }

    pub(crate) fn park_active_fiber(&self, charge: &mut Reservation) -> bool {
        let Some(demand) = self.inner.demand.as_ref() else {
            return false;
        };
        let mut state = demand.borrow_mut();
        state.active = state.active.saturating_sub(1);
        if state.cached.len() + state.parked < self.inner.max_cached {
            if let Some(accounting) = self.inner.accounting.as_ref() {
                if charge.transfer(&accounting.tenant).is_ok() {
                    state.parked += 1;
                    return true;
                }
            }
        }
        false
    }

    pub(crate) fn drop_parked_fiber(&self) {
        if let Some(demand) = self.inner.demand.as_ref() {
            let mut state = demand.borrow_mut();
            state.parked = state.parked.saturating_sub(1);
        }
    }

    pub(crate) fn drop_active_fiber(&self) {
        if let Some(demand) = self.inner.demand.as_ref() {
            let mut state = demand.borrow_mut();
            state.active = state.active.saturating_sub(1);
        }
    }

    pub(crate) fn acquire_direct_with_overhead(
        &self,
        process: &ResourceAccount,
        overhead: u64,
    ) -> Result<DirectStackLease, String> {
        let mut state = self.demand_state()?;
        if state.active == self.inner.capacity {
            let _check = process.reserve_bytes(overhead)?;
            return Err(crate::VmError::StackPoolExhausted.into());
        }
        let required = overhead + self.inner.slot_bytes as u64;
        if state.direct_parked.as_ref().is_some_and(|charge| {
            charge.amount().bytes == required && process.is_child_of(charge.account())
        }) {
            if !process.try_add_bytes_local(required) {
                return Err(crate::VmError::ResourceExhausted(process.level()).into());
            }
            if let Some(tenant_charge) = state.direct_parked.take() {
                state.active += 1;
                return Ok(DirectStackLease::Borrowed {
                    tenant_charge,
                    process: process.clone(),
                    bytes: required,
                });
            }
            process.sub_bytes_local(required);
        }
        if state
            .direct_parked
            .as_ref()
            .is_some_and(|charge| charge.amount().bytes == required)
        {
            if let Some(mut charge) = state.direct_parked.take() {
                if let Err(err) = charge.transfer(process) {
                    state.direct_parked = Some(charge);
                    return Err(err);
                }
                state.active += 1;
                return Ok(DirectStackLease::Cold(charge));
            }
        }
        if let Some(mut cached) = state.cached.pop() {
            let control = match process.reserve_bytes(overhead) {
                Ok(control) => control,
                Err(err) => {
                    state.cached.push(cached);
                    return Err(err);
                }
            };
            if let Err(err) = cached.charge.transfer(process) {
                state.cached.push(cached);
                return Err(err);
            }
            state.active += 1;
            Ok(DirectStackLease::Cached {
                cached,
                _control: control,
            })
        } else {
            let charge = process.reserve_bytes(required)?;
            state.active += 1;
            Ok(DirectStackLease::Cold(charge))
        }
    }

    pub(crate) fn release_direct_stack_charge(&self, lease: DirectStackLease) {
        let Some(demand) = self.inner.demand.as_ref() else {
            return;
        };
        let mut state = demand.borrow_mut();
        state.active = state.active.saturating_sub(1);
        match lease {
            DirectStackLease::Cached {
                mut cached,
                _control,
            } => {
                drop(_control);
                if state.cached.len() + state.parked < self.inner.max_cached {
                    if let Some(accounting) = self.inner.accounting.as_ref() {
                        if cached.charge.transfer(&accounting.tenant).is_ok() {
                            state.cached.push(cached);
                        }
                    }
                }
            }
            DirectStackLease::Borrowed {
                tenant_charge,
                process,
                bytes,
            } => {
                process.sub_bytes_local(bytes);
                if state.direct_parked.is_none()
                    && state.cached.len() + state.parked < self.inner.max_cached
                {
                    state.direct_parked = Some(tenant_charge);
                } else {
                    drop(tenant_charge);
                }
            }
            DirectStackLease::Cold(mut charge) => {
                if state.direct_parked.is_none()
                    && state.cached.len() + state.parked < self.inner.max_cached
                {
                    if let Some(accounting) = self.inner.accounting.as_ref() {
                        if charge.transfer(&accounting.tenant).is_ok() {
                            state.direct_parked = Some(charge);
                        }
                    }
                } else {
                    drop(charge);
                }
            }
        }
    }

    pub(super) fn demand_stats(&self, state: &DemandState) -> StackPoolStats {
        let mapped_bytes =
            (state.active + state.cached.len() + state.parked) * self.inner.slot_bytes;
        let direct_parked_bytes = state
            .direct_parked
            .as_ref()
            .map_or(0, |charge| charge.amount().bytes);
        let accounting_bytes = self
            .inner
            .accounting
            .as_ref()
            .map_or(0, |accounting| accounting.charged_bytes);
        StackPoolStats {
            capacity: self.inner.capacity,
            active: state.active,
            cached: state.cached.len(),
            available: self.inner.capacity.saturating_sub(state.active),
            reserved_bytes: mapped_bytes,
            usable_bytes_per_stack: self.inner.slot_bytes - self.inner.page_bytes,
            guard_bytes_per_stack: self.inner.page_bytes,
            reset_failures: 0,
            charged_bytes: accounting_bytes + mapped_bytes as u64 + direct_parked_bytes,
        }
    }

    pub(super) fn acquire_demand(&self) -> Result<PooledStack, String> {
        self.acquire_demand_with(|| {
            DefaultStack::new(EXECUTION_STACK_BYTES)
                .map_err(|error| format!("allocate on-demand stack: {error}"))
        })
    }

    fn acquire_demand_with(
        &self,
        allocate: impl FnOnce() -> Result<DefaultStack, String>,
    ) -> Result<PooledStack, String> {
        let process = self
            .process
            .as_ref()
            .ok_or("on-demand stack pool must be bound to a process")?;
        let mut state = self.demand_state()?;
        if state.active == self.inner.capacity {
            return Err(crate::VmError::StackPoolExhausted.into());
        }
        let CachedStack { mapping, charge } = if let Some(mut cached) = state.cached.pop() {
            if let Err(err) = cached.charge.transfer(process) {
                state.cached.push(cached);
                return Err(err);
            }
            cached
        } else {
            let charge = process.reserve(Resources {
                bytes: self.inner.slot_bytes as u64,
                ..Resources::default()
            })?;
            let mapping = allocate()?;
            if mapping.base().get() - mapping.limit().get() != self.inner.slot_bytes {
                return Err("unexpected on-demand stack mapping size".into());
            }
            CachedStack { mapping, charge }
        };
        state.active += 1;
        Ok(PooledStack {
            pool: self.inner.clone(),
            index: 0,
            charge: Some(charge),
            mapping: Some(mapping),
        })
    }
}

impl PooledStack {
    pub(super) fn release_demand(&mut self) {
        let Some(demand) = self.pool.demand.as_ref() else {
            return;
        };
        let mut state = demand.borrow_mut();
        let (Some(mapping), Some(mut charge)) = (self.mapping.take(), self.charge.take()) else {
            return;
        };
        if state.cached.len() + state.parked < self.pool.max_cached {
            if let Some(accounting) = self.pool.accounting.as_ref() {
                if charge.transfer(&accounting.tenant).is_ok() {
                    state.cached.push(CachedStack { mapping, charge });
                    state.active = state.active.saturating_sub(1);
                    return;
                }
            }
        }
        drop(mapping);
        drop(charge);
        state.active = state.active.saturating_sub(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping_failure_after_admission_restores_quota_and_retryable_capacity() {
        let limits = Resources {
            bytes: 4 << 20,
            ..Resources::default()
        };
        let vm = ResourceAccount::vm(limits);
        let tenant = vm.tenant_accounted(limits).unwrap();
        let process = tenant.process_accounted(limits).unwrap();
        let pool = StackPool::new_on_demand(&tenant, 1, 0).unwrap();
        let bound = pool.for_process(&process).unwrap();
        let baseline = vm.used();
        let stats = pool.stats();
        assert!(
            bound
                .acquire_demand_with(|| {
                    assert_eq!(process.used().bytes, pool.inner.slot_bytes as u64);
                    Err("injected mapping failure".into())
                })
                .is_err()
        );
        assert_eq!(vm.used(), baseline);
        assert_eq!(pool.stats(), stats);
        let stack = bound.acquire().unwrap();
        assert_eq!(pool.stats().active, 1);
        drop((pool, bound, stack, process, tenant));
        assert_eq!(vm.used(), Resources::default());
    }

    #[test]
    fn non_demand_pool_returns_errors_instead_of_panicking() {
        let limits = Resources {
            bytes: 4 << 20,
            ..Resources::default()
        };
        let vm = ResourceAccount::vm(limits);
        let tenant = vm.tenant_accounted(limits).unwrap();
        let process = tenant.process_accounted(limits).unwrap();
        let fixed = StackPool::new_accounted(&tenant, 1, 1).unwrap();

        assert!(fixed.allocate_fiber_stack(&process).is_err());
        assert!(fixed.acquire_direct_with_overhead(&process, 64).is_err());
        let mut charge = process.reserve_bytes(64).unwrap();
        assert!(fixed.borrow_parked_fiber_direct(&charge, &process).is_err());
        assert!(fixed.activate_parked_fiber(&mut charge, &process).is_err());
        assert!(!fixed.park_active_fiber(&mut charge));
        assert!(!fixed.return_borrowed_parked_fiber(&process, 64, true));
        fixed.drop_active_fiber();
        fixed.drop_parked_fiber();
        drop((charge, fixed, process, tenant));
        assert_eq!(vm.used(), Resources::default());
    }

    #[test]
    fn demand_pool_exhaustion_and_unbound_acquire_return_structured_errors() {
        let limits = Resources {
            bytes: 8 << 20,
            ..Resources::default()
        };
        let vm = ResourceAccount::vm(limits);
        let tenant = vm.tenant_accounted(limits).unwrap();
        let process = tenant.process_accounted(limits).unwrap();
        let pool = StackPool::new_on_demand(&tenant, 1, 1).unwrap();

        // Unbound pool rejects acquire_demand cleanly.
        assert_eq!(
            pool.acquire_demand().err().as_deref(),
            Some("on-demand stack pool must be bound to a process")
        );

        let bound = pool.for_process(&process).unwrap();
        let stack = bound.acquire().unwrap();
        assert_eq!(pool.stats().active, 1);
        assert_eq!(
            bound.acquire().err().as_deref(),
            Some(crate::VmError::StackPoolExhausted.as_str())
        );
        assert_eq!(
            pool.allocate_fiber_stack(&process).err().as_deref(),
            Some(crate::VmError::StackPoolExhausted.as_str())
        );
        assert_eq!(
            pool.acquire_direct_with_overhead(&process, 64)
                .err()
                .as_deref(),
            Some(crate::VmError::StackPoolExhausted.as_str())
        );

        // Drop stack into cache, then fail transfer into a starved process and confirm cached stack is preserved.
        drop(stack);
        assert_eq!(pool.stats().cached, 1);
        let tiny_process = tenant
            .process_accounted(Resources {
                bytes: 64,
                ..Resources::default()
            })
            .unwrap();
        assert!(pool.allocate_fiber_stack(&tiny_process).is_err());
        assert_eq!(pool.stats().cached, 1);

        // Subsequent acquisition by a well-funded process reuses the preserved cached stack cleanly.
        let (_fiber_stack, fiber_charge) = pool.allocate_fiber_stack(&process).unwrap();
        assert_eq!(pool.stats().active, 1);
        assert_eq!(pool.stats().cached, 0);
        pool.drop_active_fiber();
        drop((
            fiber_charge,
            _fiber_stack,
            bound,
            tiny_process,
            process,
            pool,
            tenant,
        ));
        assert_eq!(vm.used(), Resources::default());
    }
}
