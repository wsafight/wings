use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use wings_abi::CONTROL_YIELD_REQUESTED;

use crate::{Reservation, ResourceAccount, Resources};

const MULTI_MIRROR: usize = 1;
const TAG_MASK: usize = 3;

static OVERFLOW_MIRRORS: Mutex<Vec<(usize, usize, u32)>> = Mutex::new(Vec::new());

#[derive(Default)]
pub(crate) struct FlagWord {
    value: AtomicU32,
    lock: AtomicBool,
    mirror_ptr: AtomicUsize,
}

impl FlagWord {
    #[inline]
    fn lock_guard(&self) -> FlagLockGuard<'_> {
        while self
            .lock
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            std::hint::spin_loop();
        }
        FlagLockGuard(&self.lock)
    }

    pub(crate) fn signal(&self, bit: u32) {
        let _guard = self.lock_guard();
        self.value.store(1, Ordering::Release);
        let packed = self.mirror_ptr.load(Ordering::Relaxed);
        if packed == 0 {
            return;
        }
        if packed == MULTI_MIRROR {
            let self_id = std::ptr::from_ref(self) as usize;
            let list = OVERFLOW_MIRRORS.lock().unwrap_or_else(|e| e.into_inner());
            for &(owner, target, mask) in list.iter() {
                if owner == self_id {
                    unsafe { &*(target as *const AtomicU32) }.fetch_or(mask, Ordering::Release);
                }
            }
        } else {
            let ptr = (packed & !TAG_MASK) as *const AtomicU32;
            unsafe { &*ptr }.fetch_or(bit, Ordering::Release);
        }
    }

    pub(crate) fn swap_clear(&self, bit: u32) -> u32 {
        let _guard = self.lock_guard();
        let prev = self.value.swap(0, Ordering::AcqRel);
        let packed = self.mirror_ptr.load(Ordering::Relaxed);
        if packed == MULTI_MIRROR {
            let self_id = std::ptr::from_ref(self) as usize;
            let list = OVERFLOW_MIRRORS.lock().unwrap_or_else(|e| e.into_inner());
            for &(owner, target, mask) in list.iter() {
                if owner == self_id {
                    unsafe { &*(target as *const AtomicU32) }.fetch_and(!mask, Ordering::Release);
                }
            }
        } else if packed != 0 {
            let ptr = (packed & !TAG_MASK) as *const AtomicU32;
            unsafe { &*ptr }.fetch_and(!bit, Ordering::Release);
        }
        prev
    }

    fn attach(&self, target: &AtomicU32, bit: u32) {
        let target_addr = std::ptr::from_ref(target) as usize;
        debug_assert_eq!(target_addr & TAG_MASK, 0);
        let tag = if bit == CONTROL_YIELD_REQUESTED { 2 } else { 0 };
        let _guard = self.lock_guard();
        let cur = self.mirror_ptr.load(Ordering::Relaxed);
        if cur == 0 {
            self.mirror_ptr.store(target_addr | tag, Ordering::Relaxed);
        } else {
            let self_id = std::ptr::from_ref(self) as usize;
            let mut list = OVERFLOW_MIRRORS.lock().unwrap_or_else(|e| e.into_inner());
            if cur != MULTI_MIRROR {
                let prev_addr = cur & !TAG_MASK;
                let prev_bit = if (cur & 2) != 0 {
                    CONTROL_YIELD_REQUESTED
                } else {
                    wings_abi::CONTROL_CANCELLED
                };
                list.push((self_id, prev_addr, prev_bit));
                self.mirror_ptr.store(MULTI_MIRROR, Ordering::Relaxed);
            }
            list.push((self_id, target_addr, bit));
        }
        if self.value.load(Ordering::Acquire) != 0 {
            target.fetch_or(bit, Ordering::Release);
        }
    }

    fn detach(&self, target: *const AtomicU32) {
        let target_addr = target as usize;
        let _guard = self.lock_guard();
        let cur = self.mirror_ptr.load(Ordering::Relaxed);
        if cur == 0 {
            return;
        }
        if cur != MULTI_MIRROR {
            if (cur & !TAG_MASK) == target_addr {
                self.mirror_ptr.store(0, Ordering::Relaxed);
            }
        } else {
            let self_id = std::ptr::from_ref(self) as usize;
            let mut list = OVERFLOW_MIRRORS.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = list
                .iter()
                .position(|&(o, t, _)| o == self_id && t == target_addr)
            {
                list.swap_remove(pos);
            }
            if !list.iter().any(|&(o, _, _)| o == self_id) {
                self.mirror_ptr.store(0, Ordering::Relaxed);
            }
        }
    }
}

struct FlagLockGuard<'a>(&'a AtomicBool);

impl Drop for FlagLockGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub(crate) struct ControlMirrorGuard<'a> {
    cancel: *const FlagWord,
    yield_req: *const FlagWord,
    target: &'a AtomicU32,
}

impl<'a> ControlMirrorGuard<'a> {
    #[inline]
    pub(crate) fn bind(
        cancel: &'a ControlFlag,
        yield_req: &'a ControlFlag,
        target: &'a AtomicU32,
    ) -> Self {
        unsafe { Self::bind_raw(cancel.word_ptr(), yield_req.word_ptr(), target) }
    }

    #[inline]
    pub(crate) unsafe fn bind_raw(
        cancel: *const FlagWord,
        yield_req: *const FlagWord,
        target: &'a AtomicU32,
    ) -> Self {
        unsafe {
            (*cancel).attach(target, wings_abi::CONTROL_CANCELLED);
            (*yield_req).attach(target, CONTROL_YIELD_REQUESTED);
        }
        Self {
            cancel,
            yield_req,
            target,
        }
    }
}

impl Drop for ControlMirrorGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        let target_ptr = std::ptr::from_ref(self.target);
        unsafe {
            (*self.yield_req).detach(target_ptr);
            (*self.cancel).detach(target_ptr);
        }
    }
}

#[derive(Default)]
pub(crate) struct UnaccountedFlag(FlagWord);

#[derive(Clone)]
pub(crate) enum ControlFlag {
    Unaccounted(Arc<UnaccountedFlag>),
    Accounted(Arc<AccountedFlag>),
}

pub(crate) struct AccountedFlag {
    word: FlagWord,
    _charge: Reservation,
}

impl Default for ControlFlag {
    fn default() -> Self {
        Self::Unaccounted(Arc::default())
    }
}

impl ControlFlag {
    pub(crate) const BYTES: u64 =
        (std::mem::size_of::<AccountedFlag>() + 2 * std::mem::size_of::<usize>()) as u64;
    #[cfg(test)]
    pub(crate) const UNACCOUNTED_BYTES: usize =
        std::mem::size_of::<UnaccountedFlag>() + 2 * std::mem::size_of::<usize>();

    pub(crate) fn new_accounted(account: &ResourceAccount) -> Result<Self, String> {
        let charge = account.reserve(Resources {
            bytes: Self::BYTES,
            ..Resources::default()
        })?;
        Ok(Self::Accounted(Arc::new(AccountedFlag {
            word: FlagWord::default(),
            _charge: charge,
        })))
    }

    #[inline]
    pub(crate) fn word(&self) -> &FlagWord {
        match self {
            Self::Unaccounted(flag) => &flag.0,
            Self::Accounted(flag) => &flag.word,
        }
    }

    #[inline]
    pub(crate) fn word_ptr(&self) -> *const FlagWord {
        std::ptr::from_ref(self.word())
    }

    #[inline]
    pub(crate) fn signal(&self, bit: u32) {
        self.word().signal(bit);
    }

    #[inline]
    pub(crate) fn swap_clear(&self, bit: u32) -> u32 {
        self.word().swap_clear(bit)
    }
}

impl Deref for ControlFlag {
    type Target = AtomicU32;

    fn deref(&self) -> &Self::Target {
        &self.word().value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CancellationToken, PreemptionToken};

    fn bytes(amount: u64) -> Resources {
        Resources {
            bytes: amount,
            ..Resources::default()
        }
    }

    #[test]
    fn shared_flag_cost_includes_storage_and_arc_headers() {
        assert_eq!(
            ControlFlag::BYTES as usize,
            std::mem::size_of::<AccountedFlag>() + 2 * std::mem::size_of::<usize>()
        );
        assert!(ControlFlag::BYTES as usize >= ControlFlag::UNACCOUNTED_BYTES);
        assert_eq!(
            std::mem::align_of::<AccountedFlag>(),
            std::mem::align_of::<usize>()
        );
    }

    #[test]
    fn admission_at_each_level_checks_exact_cost_and_rolls_back() {
        for cancelled in [false, true] {
            for restricted in 0..3 {
                for remaining in [0, ControlFlag::BYTES - 1, ControlFlag::BYTES] {
                    let limits = bytes(1 << 20);
                    let vm = ResourceAccount::vm_accounted(limits).unwrap();
                    let baseline = vm.used();
                    let tenant = vm.tenant_accounted(bytes(1 << 19)).unwrap();
                    let account = tenant.process_accounted(bytes(1 << 18)).unwrap();
                    let accounts = [&account, &tenant, &vm];
                    let owner = accounts[restricted];
                    let fill = owner
                        .reserve(bytes(owner.limit().bytes - owner.used().bytes - remaining))
                        .unwrap();
                    let before = accounts.map(ResourceAccount::used);
                    if cancelled {
                        let result = CancellationToken::new_accounted(&account);
                        assert_eq!(result.is_ok(), remaining == ControlFlag::BYTES);
                        if let Ok(token) = result {
                            let cloned = token.clone();
                            cloned.cancel();
                            assert_eq!(token.flag.load(Ordering::SeqCst), 1);
                            assert_eq!(owner.used().bytes, owner.limit().bytes);
                        }
                    } else {
                        let result = PreemptionToken::new_accounted(&account);
                        assert_eq!(result.is_ok(), remaining == ControlFlag::BYTES);
                        if let Ok(token) = result {
                            let cloned = token.clone();
                            cloned.request();
                            assert_eq!(token.flag.load(Ordering::SeqCst), 1);
                            assert_eq!(token.observation(), None);
                            assert_eq!(owner.used().bytes, owner.limit().bytes);
                        }
                    }
                    assert_eq!(accounts.map(ResourceAccount::used), before);
                    drop(fill);
                    drop((account, tenant));
                    assert_eq!(vm.used(), baseline);
                }
            }
        }
    }

    #[test]
    fn clones_retain_accounted_flags_until_cross_thread_final_release() {
        let limits = bytes(1 << 20);
        let vm = ResourceAccount::vm_accounted(limits).unwrap();
        let baseline = vm.used();
        let tenant = vm.tenant_accounted(limits).unwrap();
        let account = tenant.process_accounted(limits).unwrap();
        let cancellation = CancellationToken::new_accounted(&account).unwrap();
        let preemption = PreemptionToken::new_accounted(&account).unwrap();
        let cancelled = cancellation.clone();
        let yielded = preemption.clone();
        let charged = vm.used();
        assert_eq!(account.used(), bytes(2 * ControlFlag::BYTES));
        drop((cancellation, preemption, account, tenant));
        assert_eq!(vm.used(), charged);
        std::thread::spawn(move || {
            cancelled.cancel();
            yielded.request();
            assert_eq!(cancelled.flag.load(Ordering::SeqCst), 1);
            assert_eq!(yielded.flag.load(Ordering::SeqCst), 1);
        })
        .join()
        .unwrap();
        assert_eq!(vm.used(), baseline);
    }

    #[test]
    fn mirror_guard_combines_cancel_and_yield_bits_and_supports_multi_bind() {
        let cancel = CancellationToken::default();
        let preempt = PreemptionToken::default();
        let word_a = AtomicU32::new(0);
        let word_b = AtomicU32::new(0);
        let g_a = ControlMirrorGuard::bind(&cancel.flag, &preempt.flag, &word_a);
        let g_b = ControlMirrorGuard::bind(&cancel.flag, &preempt.flag, &word_b);

        preempt.request();
        assert_eq!(word_a.load(Ordering::Acquire), CONTROL_YIELD_REQUESTED);
        assert_eq!(word_b.load(Ordering::Acquire), CONTROL_YIELD_REQUESTED);

        cancel.cancel();
        let both = wings_abi::CONTROL_CANCELLED | CONTROL_YIELD_REQUESTED;
        assert_eq!(word_a.load(Ordering::Acquire), both);
        assert_eq!(word_b.load(Ordering::Acquire), both);

        // Clearing preemption leaves cancellation bit intact!
        preempt.clear();
        assert_eq!(word_a.load(Ordering::Acquire), wings_abi::CONTROL_CANCELLED);
        assert_eq!(word_b.load(Ordering::Acquire), wings_abi::CONTROL_CANCELLED);

        drop((g_a, g_b));
    }
}
