use super::{accounts, limits};
use crate::stack_pool::{EXECUTION_STACK_BYTES, SLOW_PATH_STACK_BYTES, StackPool};
use crate::{ResourceAccount, Resources};
use corosensei::stack::Stack;

#[test]
fn stack_pool_rejects_invalid_capacity_and_cache_limits() {
    for (capacity, cached) in [(0, 0), (2049, 0), (usize::MAX, 0), (1, 2)] {
        assert!(StackPool::new(capacity, cached).is_err());
    }
}

#[test]
fn stack_slots_are_aligned_disjoint_and_bounded_by_guard_pages() {
    let pool = StackPool::new(2, 0).unwrap();
    let first = pool.acquire().unwrap();
    let second = pool.acquire().unwrap();
    let stats = pool.stats();
    assert_eq!(stats.active, 2);
    assert_eq!(stats.available, 0);
    assert_eq!(
        stats.reserved_bytes,
        2 * (stats.usable_bytes_per_stack + stats.guard_bytes_per_stack)
    );
    assert!(stats.usable_bytes_per_stack >= EXECUTION_STACK_BYTES);
    assert!(stats.guard_bytes_per_stack.is_power_of_two());
    for stack in [&first, &second] {
        assert_eq!(stack.base().get() % corosensei::stack::STACK_ALIGNMENT, 0);
        assert_eq!(
            stack.base().get() - stack.limit().get(),
            stats.reserved_bytes / 2
        );
        assert_eq!(
            stack.managed_limit() - stack.limit().get(),
            stats.guard_bytes_per_stack + SLOW_PATH_STACK_BYTES
        );
        assert!(stack.base().get() - stack.managed_limit() >= 128 * 1024);
    }
    assert_ne!(first.base(), second.base());
    assert!(pool.acquire().is_err());
    drop(first);
    assert_eq!(pool.stats().active, 1);
    assert_eq!(pool.stats().available, 1);
    let replacement = pool.acquire().unwrap();
    assert_ne!(replacement.base(), second.base());
    drop((replacement, second));
    assert_eq!(pool.stats().active, 0);
    assert_eq!(pool.stats().cached, 0);
    assert_eq!(pool.stats().reset_failures, 0);
}

#[test]
fn stack_cache_is_shared_by_clones_and_trim_does_not_touch_active_slots() {
    let pool = StackPool::new(2, 1).unwrap();
    let clone = pool.clone();
    let active = pool.acquire().unwrap();
    let released = clone.acquire().unwrap();
    drop(released);
    assert_eq!(pool.stats().cached, 1);
    assert_eq!(clone.stats(), pool.stats());
    pool.trim().unwrap();
    assert_eq!(pool.stats().cached, 0);
    assert_eq!(pool.stats().active, 1);
    drop(active);
    assert_eq!(pool.stats().cached, 1);
    clone.trim().unwrap();
    clone.trim().unwrap();
    assert_eq!(pool.stats().available, 2);
    assert_eq!(pool.stats().reset_failures, 0);
}

#[test]
fn active_stack_keeps_pool_alive_after_handles_are_dropped() {
    let [vm, tenant, process] = accounts();
    let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
    let bound = pool.for_process(&process).unwrap();
    let stack = bound.acquire().unwrap();
    let charged = vm.used();
    drop((pool, bound));
    assert_eq!(vm.used(), charged);
    drop(stack);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn accounted_stack_pool_validates_levels_tenant_and_process_binding() {
    let [vm, tenant, process] = accounts();
    assert!(StackPool::new_accounted(&vm, 1, 0).is_err());
    assert!(StackPool::new_accounted(&process, 1, 0).is_err());
    let unaccounted = StackPool::new(1, 0).unwrap();
    assert!(unaccounted.for_process(&process).is_err());
    let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
    let before = vm.used();
    assert!(pool.acquire().is_err());
    assert!(pool.for_process(&tenant).is_err());
    let other_tenant = vm.tenant(limits(1 << 20)).unwrap();
    let other_process = other_tenant.process(limits(1 << 20)).unwrap();
    assert!(pool.for_process(&other_process).is_err());
    assert_eq!(vm.used(), before);
    let bound = pool.for_process(&process).unwrap();
    let stack = bound.acquire().unwrap();
    assert!(process.used().bytes > 0);
    drop(stack);
    assert_eq!(process.used(), Resources::default());
    drop((pool, bound));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn stack_capacity_admission_failure_rolls_back_metadata_and_prior_slots() {
    for constrained_level in 0..2 {
        let mut amounts = [4 << 20; 2];
        amounts[constrained_level] = EXECUTION_STACK_BYTES as u64 + 128 * 1024;
        let vm = ResourceAccount::vm(limits(amounts[0]));
        let tenant = vm.tenant(limits(amounts[1])).unwrap();
        assert!(StackPool::new_accounted(&tenant, 2, 0).is_err());
        assert_eq!(vm.used(), Resources::default());
        assert_eq!(tenant.used(), Resources::default());
    }
}

#[test]
fn process_stack_limit_rejects_without_activation_then_allows_another_process() {
    let [vm, tenant, process] = accounts();
    let pool = StackPool::new_accounted(&tenant, 1, 1).unwrap();
    let low = tenant.process(limits(1)).unwrap();
    let low_pool = pool.for_process(&low).unwrap();
    let before = vm.used();
    assert!(low_pool.acquire().is_err());
    assert_eq!(pool.stats().active, 0);
    assert_eq!(pool.stats().available, 1);
    assert_eq!(vm.used(), before);
    let bound = pool.for_process(&process).unwrap();
    let stack = bound.acquire().unwrap();
    assert_eq!(vm.used(), before);
    assert_eq!(
        process.used().bytes as usize,
        pool.stats().usable_bytes_per_stack + pool.stats().guard_bytes_per_stack
    );
    drop(stack);
    assert_eq!(process.used(), Resources::default());
    pool.trim().unwrap();
    assert_eq!(vm.used(), before);
    drop((pool, low_pool, bound));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn stack_transfer_succeeds_when_vm_and_tenant_are_exactly_full() {
    let [vm, tenant, process] = accounts();
    let pool = StackPool::new_accounted(&tenant, 1, 1).unwrap();
    let bound = pool.for_process(&process).unwrap();
    let filler = tenant
        .reserve(Resources {
            bytes: tenant.limit().bytes - tenant.used().bytes,
            ..Resources::default()
        })
        .unwrap();
    assert_eq!(vm.used().bytes, vm.limit().bytes);
    let before = vm.used();
    let stack = bound.acquire().unwrap();
    assert_eq!(vm.used(), before);
    drop(stack);
    assert_eq!(vm.used(), before);
    drop((filler, bound, pool));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn demand_stacks_admit_only_mapped_slots_and_keep_guarded_live_mappings_exclusive() {
    let [vm, tenant, process] = accounts();
    let pool = StackPool::new_on_demand(&tenant, 3, 1).unwrap();
    let baseline = vm.used();
    assert_eq!(pool.stats().reserved_bytes, 0);
    assert_eq!(pool.stats().charged_bytes, baseline.bytes);
    assert!(baseline.bytes < 4096);
    assert!(pool.acquire().is_err());
    let bound = pool.for_process(&process).unwrap();
    let first = bound.acquire().unwrap();
    let second = bound.acquire().unwrap();
    let third = bound.acquire().unwrap();
    let slot_bytes = pool.stats().usable_bytes_per_stack + pool.stats().guard_bytes_per_stack;
    assert_eq!(pool.stats().reserved_bytes, 3 * slot_bytes);
    assert_eq!(process.used().bytes, (3 * slot_bytes) as u64);
    for stack in [&first, &second, &third] {
        assert_eq!(stack.base().get() - stack.limit().get(), slot_bytes);
        assert_eq!(stack.base().get() % corosensei::stack::STACK_ALIGNMENT, 0);
        assert_eq!(
            stack.managed_limit() - stack.limit().get(),
            pool.stats().guard_bytes_per_stack + SLOW_PATH_STACK_BYTES
        );
    }
    assert_ne!(first.base(), second.base());
    assert_ne!(first.base(), third.base());
    assert_ne!(second.base(), third.base());
    let full = vm.used();
    assert!(bound.acquire().is_err());
    assert_eq!(vm.used(), full);
    drop(first);
    assert_eq!((pool.stats().active, pool.stats().cached), (2, 1));
    assert_eq!(vm.used(), full);
    drop(second);
    assert_eq!(pool.stats().reserved_bytes, 2 * slot_bytes);
    assert_eq!(process.used().bytes, slot_bytes as u64);
    pool.trim().unwrap();
    assert_eq!((pool.stats().active, pool.stats().cached), (1, 0));
    assert_eq!(pool.stats().reserved_bytes, slot_bytes);
    assert_eq!(pool.stats().charged_bytes, vm.used().bytes);
    let live = vm.used();
    drop((bound, pool));
    assert_eq!(vm.used(), live);
    drop(third);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn demand_stack_cold_admission_checks_all_tiers_without_consuming_slots() {
    for level in 0..3 {
        let [vm, tenant, process] = accounts();
        let pool = StackPool::new_on_demand(&tenant, 2, 0).unwrap();
        let bound = pool.for_process(&process).unwrap();
        let levels = [&vm, &tenant, &process];
        let guard = levels[level]
            .reserve(Resources {
                bytes: levels[level].limit().bytes - levels[level].used().bytes,
                ..Resources::default()
            })
            .unwrap();
        let baseline = levels.map(ResourceAccount::used);
        let stats = pool.stats();
        assert!(bound.acquire().is_err());
        assert_eq!(levels.map(ResourceAccount::used), baseline);
        assert_eq!(pool.stats(), stats);
        drop(guard);
        let stack = bound.acquire().unwrap();
        assert_eq!(pool.stats().active, 1);
        drop(stack);
        assert_eq!(pool.stats().reserved_bytes, 0);
        assert_eq!(process.used(), Resources::default());
        drop((bound, pool));
        assert_eq!(vm.used(), Resources::default());
    }
}

#[test]
fn demand_stack_cache_reuses_net_charge_at_full_ancestors_and_rejects_low_process() {
    let [vm, tenant, process] = accounts();
    let pool = StackPool::new_on_demand(&tenant, 2, 1).unwrap();
    let bound = pool.for_process(&process).unwrap();
    let stack = bound.acquire().unwrap();
    let address = stack.base();
    drop(stack);
    let cached = pool.stats();
    let low = tenant.process(limits(1)).unwrap();
    let denied = pool.for_process(&low).unwrap();
    let baseline = vm.used();
    assert!(denied.acquire().is_err());
    assert_eq!(pool.stats(), cached);
    assert_eq!(vm.used(), baseline);
    let filler = tenant
        .reserve(Resources {
            bytes: tenant.limit().bytes - tenant.used().bytes,
            ..Resources::default()
        })
        .unwrap();
    let full = vm.used();
    let stack = bound.acquire().unwrap();
    assert_eq!(stack.base(), address);
    assert_eq!(vm.used(), full);
    assert!(bound.acquire().is_err());
    assert_eq!(pool.stats().active, 1);
    assert_eq!(vm.used(), full);
    drop(stack);
    assert_eq!(process.used(), Resources::default());
    assert_eq!(vm.used(), full);
    pool.trim().unwrap();
    assert_eq!(pool.stats().reserved_bytes, 0);
    drop((filler, bound, denied, pool));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn demand_stack_configuration_and_cache_control_admission_roll_back() {
    let [vm, tenant, process] = accounts();
    for (capacity, cached) in [(0, 0), (16385, 0), (usize::MAX, 0), (1, 2)] {
        assert!(StackPool::new_on_demand(&tenant, capacity, cached).is_err());
        assert_eq!(vm.used(), Resources::default());
    }
    assert!(StackPool::new_on_demand(&vm, 1, 0).is_err());
    assert!(StackPool::new_on_demand(&process, 1, 0).is_err());
    let low = vm.tenant(limits(1)).unwrap();
    assert!(StackPool::new_on_demand(&low, 1, 0).is_err());
    assert_eq!(vm.used(), Resources::default());
    let pool = StackPool::new_on_demand(&tenant, 16384, 2).unwrap();
    assert_eq!(pool.stats().capacity, 16384);
    assert_eq!(pool.stats().reserved_bytes, 0);
    assert!(pool.stats().charged_bytes < 4096);
    drop(pool);
    assert_eq!(vm.used(), Resources::default());
}
