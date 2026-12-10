mod envelope_charge;
mod reservation;

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Resources {
    pub bytes: u64,
    pub processes: u64,
    pub messages: u64,
    pub requests: u64,
}

impl Resources {
    #[cfg(test)]
    fn checked_add(self, other: Self) -> Option<Self> {
        Some(Self {
            bytes: self.bytes.checked_add(other.bytes)?,
            processes: self.processes.checked_add(other.processes)?,
            messages: self.messages.checked_add(other.messages)?,
            requests: self.requests.checked_add(other.requests)?,
        })
    }

    fn is_zero(self) -> bool {
        self.bytes == 0 && self.processes == 0 && self.messages == 0 && self.requests == 0
    }

    // Bytes, messages, and requests share one packed counter word (see `packed`
    // below): both envelope (`bytes + messages`) and ingress request
    // (`bytes + requests`) reservations add and refund with a single atomic
    // CAS/fetch per account level and never touch the VM-wide `gate` mutex.
    fn packed_dimensions(self) -> Option<(u64, u64, u64)> {
        if self.processes == 0 && (self.bytes != 0 || self.messages != 0 || self.requests != 0) {
            Some((self.bytes, self.messages, self.requests))
        } else {
            None
        }
    }

    fn single_dimension(self) -> Option<(usize, u64)> {
        let mask = u8::from(self.bytes != 0)
            | (u8::from(self.processes != 0) << 1)
            | (u8::from(self.messages != 0) << 2)
            | (u8::from(self.requests != 0) << 3);
        match mask {
            1 => Some((0, self.bytes)),
            2 => Some((1, self.processes)),
            4 => Some((2, self.messages)),
            8 => Some((3, self.requests)),
            _ => None,
        }
    }

    fn is_multi_dimensional(self) -> bool {
        if self.packed_dimensions().is_some() {
            return false;
        }
        let count = u8::from(self.bytes != 0)
            + u8::from(self.processes != 0)
            + u8::from(self.messages != 0)
            + u8::from(self.requests != 0);
        count > 1
    }

    fn add_unchecked(self, other: Self) -> Self {
        Self {
            bytes: self.bytes + other.bytes,
            processes: self.processes + other.processes,
            messages: self.messages + other.messages,
            requests: self.requests + other.requests,
        }
    }

    fn as_array(self) -> [u64; 4] {
        [self.bytes, self.processes, self.messages, self.requests]
    }

    #[cfg(test)]
    fn subtract(self, other: Self) -> Self {
        Self {
            bytes: self.bytes - other.bytes,
            processes: self.processes - other.processes,
            messages: self.messages - other.messages,
            requests: self.requests - other.requests,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceLevel {
    Vm,
    Tenant,
    Process,
}

#[derive(Clone)]
pub struct ResourceAccount {
    node: Arc<AccountNode>,
}

/// `[0]` packs bytes + messages + requests, `[1]` holds processes. Not
/// cache-line padded: there is one node per actor, so padding (64 B of
/// alignment plus a 48 B `ArcInner` header gap) dominated per-actor cost,
/// while shared VM/tenant nodes already absorb hot-path traffic in their
/// per-shard `CreditShard` caches.
struct PaddedCounters([AtomicU64; 2]);

#[repr(align(64))]
struct CreditShard(AtomicU64);

const CREDIT_SHARDS: usize = 8;
const SHARD_TABLE_BYTES: usize = std::mem::size_of::<[CreditShard; CREDIT_SHARDS]>();
const CREDIT_BATCH_BYTES: u64 = 16 * 1024;
const CREDIT_BATCH_MESSAGES: u64 = 32;
const CREDIT_BATCH_REQUESTS: u64 = 32;
const CREDIT_MAX_BYTES: u64 = CREDIT_BATCH_BYTES * 2;
const CREDIT_MAX_MESSAGES: u64 = CREDIT_BATCH_MESSAGES * 2;
const CREDIT_MAX_REQUESTS: u64 = CREDIT_BATCH_REQUESTS * 2;

const fn arc_inner_bytes<T>() -> u64 {
    let header = 2 * std::mem::size_of::<usize>();
    let align = std::mem::align_of::<T>();
    let align = if align < std::mem::align_of::<usize>() {
        std::mem::align_of::<usize>()
    } else {
        align
    };
    let data_offset = (header + align - 1) & !(align - 1);
    let unrounded = data_offset + std::mem::size_of::<T>();
    ((unrounded + align - 1) & !(align - 1)) as u64
}

static NEXT_CREDIT_SHARD: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static CREDIT_SHARD_INDEX: usize =
        NEXT_CREDIT_SHARD.fetch_add(1, Ordering::Relaxed) & (CREDIT_SHARDS - 1);
}

#[inline]
fn thread_credit_shard() -> usize {
    CREDIT_SHARD_INDEX.try_with(|&index| index).unwrap_or(0)
}

impl std::ops::Deref for PaddedCounters {
    type Target = [AtomicU64; 2];

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

struct AccountNode {
    limit: Resources,
    parent: Option<ResourceAccount>,
    gate: Arc<Mutex<()>>,
    // Per-shard local credit cache for shared `Vm` and `Tenant` accounts so
    // hot message/request reservations avoid cross-core contention on `used[0]`.
    // `Process` accounts keep this `None` (0 extra bytes per actor).
    credits: Option<Box<[CreditShard; CREDIT_SHARDS]>>,
    parent_charged_bytes: u32,
    level: ResourceLevel,
    accounted_root: bool,
    used: PaddedCounters,
}

const _: () = assert!(std::mem::size_of::<AccountNode>() <= 80);
const _: () = assert!(arc_inner_bytes::<AccountNode>() <= 96);

impl Drop for AccountNode {
    fn drop(&mut self) {
        if self.parent_charged_bytes != 0 {
            if let Some(parent) = &self.parent {
                parent.refund_bytes(u64::from(self.parent_charged_bytes));
            }
        }
    }
}

// Bytes, messages, and requests share counter word `used[0]`: bytes take the
// low `BYTES_BITS`, messages the middle `MESSAGES_BITS`, and requests the high
// `REQUESTS_BITS`, so both envelope (`bytes + messages`) and ingress request
// (`bytes + requests`) reservations touch one atomic per account level without
// acquiring `gate`. The split leaves a 64 GiB byte ceiling, a 131,071 in-flight
// message ceiling, and a 2,047 in-flight request ceiling.
const BYTES_BITS: u32 = 36;
const MESSAGES_BITS: u32 = 17;
const REQUESTS_BITS: u32 = 11;
const REQUESTS_SHIFT: u32 = BYTES_BITS + MESSAGES_BITS;
const BYTES_FIELD_MAX: u64 = (1 << BYTES_BITS) - 1;
const MESSAGES_FIELD_MAX: u64 = (1 << MESSAGES_BITS) - 1;
const REQUESTS_FIELD_MAX: u64 = (1 << REQUESTS_BITS) - 1;

#[inline]
fn packed(bytes: u64, messages: u64, requests: u64) -> u64 {
    (requests << REQUESTS_SHIFT) | (messages << BYTES_BITS) | bytes
}

#[inline]
fn packed_bytes(word: u64) -> u64 {
    word & BYTES_FIELD_MAX
}

#[inline]
fn packed_messages(word: u64) -> u64 {
    (word >> BYTES_BITS) & MESSAGES_FIELD_MAX
}

#[inline]
fn packed_requests(word: u64) -> u64 {
    word >> REQUESTS_SHIFT
}

#[inline]
fn packed_delta_fits(bytes: u64, messages: u64, requests: u64) -> bool {
    bytes <= BYTES_FIELD_MAX && messages <= MESSAGES_FIELD_MAX && requests <= REQUESTS_FIELD_MAX
}

pub struct Reservation {
    account: ResourceAccount,
    amount: Resources,
}

pub(crate) struct EnvelopeCharge {
    account: ResourceAccount,
    bytes: u32,
    messages: u8,
    gated: bool,
}

const _: () = assert!(std::mem::size_of::<EnvelopeCharge>() <= 16);

impl ResourceAccount {
    pub fn vm(limit: Resources) -> Self {
        Self::create(ResourceLevel::Vm, limit, None, 0)
    }

    pub fn vm_accounted(limit: Resources) -> Result<Self, String> {
        let bootstrap = arc_inner_bytes::<AccountNode>()
            + SHARD_TABLE_BYTES as u64
            + arc_inner_bytes::<Mutex<()>>()
            + crate::native_sync::MUTEX_BYTES as u64;
        if limit.bytes < bootstrap {
            return Err("resource_exhausted at Vm account during bootstrap".into());
        }
        Ok(Self::create(ResourceLevel::Vm, limit, None, bootstrap))
    }

    pub fn tenant(&self, limit: Resources) -> Result<Self, String> {
        self.child(ResourceLevel::Vm, ResourceLevel::Tenant, limit)
    }

    pub fn process(&self, limit: Resources) -> Result<Self, String> {
        self.child(ResourceLevel::Tenant, ResourceLevel::Process, limit)
    }

    pub fn tenant_accounted(&self, limit: Resources) -> Result<Self, String> {
        self.child_accounted(ResourceLevel::Vm, ResourceLevel::Tenant, limit)
    }

    pub fn process_accounted(&self, limit: Resources) -> Result<Self, String> {
        self.child_accounted(ResourceLevel::Tenant, ResourceLevel::Process, limit)
    }

    pub fn level(&self) -> ResourceLevel {
        self.node.level
    }

    pub fn limit(&self) -> Resources {
        self.node.limit
    }

    pub fn used(&self) -> Resources {
        let _guard = self
            .node
            .gate
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.drain_credits();
        let packed_word = self.node.used[0].load(Ordering::Acquire);
        Resources {
            bytes: packed_bytes(packed_word),
            processes: self.node.used[1].load(Ordering::Acquire),
            messages: packed_messages(packed_word),
            requests: packed_requests(packed_word),
        }
    }

    #[inline]
    pub(super) fn try_add_dim(&self, index: usize, delta: u64) -> bool {
        // Bytes, messages, and requests share the packed word; deltas that
        // exceed their field widths are rejected as exhaustion.
        match index {
            0 => return self.try_add_packed(delta, 0, 0),
            2 => return self.try_add_packed(0, delta, 0),
            3 => return self.try_add_packed(0, 0, delta),
            _ => {}
        }
        let counter = &self.node.used[1];
        let limit = self.node.limit.processes;
        let mut current = counter.load(Ordering::Relaxed);
        loop {
            let Some(next) = current.checked_add(delta).filter(|&next| next <= limit) else {
                return false;
            };
            match counter.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    #[inline]
    pub(super) fn drain_credits(&self) {
        let Some(shards) = self.node.credits.as_deref() else {
            return;
        };
        for shard in shards.iter() {
            let word = shard.0.swap(0, Ordering::AcqRel);
            if word != 0 {
                self.node.used[0].fetch_sub(word, Ordering::Release);
            }
        }
    }

    #[inline]
    pub(super) fn try_add_packed_delta_central(
        &self,
        bytes: u64,
        messages: u64,
        requests: u64,
        delta: u64,
    ) -> bool {
        let counter = &self.node.used[0];
        let limit = self.node.limit;
        let mut current = counter.load(Ordering::Relaxed);
        loop {
            if packed_bytes(current) + bytes > limit.bytes
                || packed_messages(current) + messages > limit.messages
                || packed_requests(current) + requests > limit.requests
            {
                return false;
            }
            let next = current + delta;
            match counter.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    #[inline]
    fn deposit_shard_credit(&self, shard: &CreditShard, bytes: u64, messages: u64, requests: u64) {
        let mut current = shard.0.load(Ordering::Relaxed);
        loop {
            let cb = packed_bytes(current);
            let cm = packed_messages(current);
            let cr = packed_requests(current);
            let keep_b = bytes.min(CREDIT_MAX_BYTES.saturating_sub(cb));
            let keep_m = messages.min(CREDIT_MAX_MESSAGES.saturating_sub(cm));
            let keep_r = requests.min(CREDIT_MAX_REQUESTS.saturating_sub(cr));
            let keep_delta = packed(keep_b, keep_m, keep_r);
            if keep_delta == 0 {
                self.node.used[0].fetch_sub(packed(bytes, messages, requests), Ordering::Relaxed);
                return;
            }
            match shard.0.compare_exchange_weak(
                current,
                current + keep_delta,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    let overflow = packed(bytes - keep_b, messages - keep_m, requests - keep_r);
                    if overflow != 0 {
                        self.node.used[0].fetch_sub(overflow, Ordering::Relaxed);
                    }
                    return;
                }
                Err(actual) => current = actual,
            }
        }
    }

    /// One CAS attempt on the shared bytes+messages+requests word using a
    /// prevalidated, prepacked `delta`: all three fields must satisfy their
    /// dimension limits for the whole add to land. On shared `Vm`/`Tenant`
    /// accounts, fast-path reservations draw from a thread-sharded local credit
    /// cache and only touch central `used[0]` on batch refills or exhaustion.
    #[inline]
    pub(super) fn try_add_packed_delta(
        &self,
        bytes: u64,
        messages: u64,
        requests: u64,
        delta: u64,
    ) -> bool {
        let Some(shards) = self.node.credits.as_deref() else {
            return self.try_add_packed_delta_central(bytes, messages, requests, delta);
        };
        let shard = &shards[thread_credit_shard()];
        let mut current = shard.0.load(Ordering::Relaxed);
        while packed_bytes(current) >= bytes
            && packed_messages(current) >= messages
            && packed_requests(current) >= requests
        {
            match shard.0.compare_exchange_weak(
                current,
                current - delta,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
        // Refill local shard with a bounded batch when the request itself is small.
        let refill_b = if bytes > 0 && bytes <= CREDIT_BATCH_BYTES {
            CREDIT_BATCH_BYTES
        } else {
            0
        };
        let refill_m = if messages > 0 && messages <= CREDIT_BATCH_MESSAGES {
            CREDIT_BATCH_MESSAGES
        } else {
            0
        };
        let refill_r = if requests > 0 && requests <= CREDIT_BATCH_REQUESTS {
            CREDIT_BATCH_REQUESTS
        } else {
            0
        };
        if refill_b != 0 || refill_m != 0 || refill_r != 0 {
            let total_b = bytes + refill_b;
            let total_m = messages + refill_m;
            let total_r = requests + refill_r;
            if packed_delta_fits(total_b, total_m, total_r)
                && self.try_add_packed_delta_central(
                    total_b,
                    total_m,
                    total_r,
                    packed(total_b, total_m, total_r),
                )
            {
                self.deposit_shard_credit(shard, refill_b, refill_m, refill_r);
                return true;
            }
        }
        if self.try_add_packed_delta_central(bytes, messages, requests, delta) {
            return true;
        }
        // Reclaim unspent credits across all shards before declaring exhaustion.
        self.drain_credits();
        self.try_add_packed_delta_central(bytes, messages, requests, delta)
    }

    #[inline]
    pub(super) fn try_add_packed(&self, bytes: u64, messages: u64, requests: u64) -> bool {
        if !packed_delta_fits(bytes, messages, requests) {
            return false;
        }
        self.try_add_packed_delta(bytes, messages, requests, packed(bytes, messages, requests))
    }

    #[inline]
    pub(super) fn sub_dim(&self, index: usize, delta: u64) {
        match index {
            0 => self.sub_packed(delta, 0, 0),
            2 => self.sub_packed(0, delta, 0),
            3 => self.sub_packed(0, 0, delta),
            _ => {
                self.node.used[1].fetch_sub(delta, Ordering::Relaxed);
            }
        }
    }

    #[inline]
    pub(super) fn sub_packed(&self, bytes: u64, messages: u64, requests: u64) {
        if let Some(shards) = self.node.credits.as_deref() {
            if bytes <= CREDIT_MAX_BYTES
                && messages <= CREDIT_MAX_MESSAGES
                && requests <= CREDIT_MAX_REQUESTS
            {
                let shard = &shards[thread_credit_shard()];
                self.deposit_shard_credit(shard, bytes, messages, requests);
                return;
            }
        }
        self.node.used[0].fetch_sub(packed(bytes, messages, requests), Ordering::Relaxed);
    }

    pub(super) fn reserve_dim_status(&self, index: usize, delta: u64) -> Result<(), ResourceLevel> {
        if delta == 0 {
            return Ok(());
        }
        if !self.try_add_dim(index, delta) {
            return Err(self.level());
        }
        if let Some(parent) = self.node.parent.as_ref() {
            if !parent.try_add_dim(index, delta) {
                self.sub_dim(index, delta);
                return Err(parent.level());
            }
            if let Some(root) = parent.node.parent.as_ref() {
                if !root.try_add_dim(index, delta) {
                    parent.sub_dim(index, delta);
                    self.sub_dim(index, delta);
                    return Err(root.level());
                }
            }
        }
        Ok(())
    }

    pub(super) fn refund_dim_all(&self, index: usize, delta: u64) {
        if delta == 0 {
            return;
        }
        self.sub_dim(index, delta);
        if let Some(parent) = self.node.parent.as_ref() {
            parent.sub_dim(index, delta);
            if let Some(root) = parent.node.parent.as_ref() {
                root.sub_dim(index, delta);
            }
        }
    }

    /// Packed admission for the whole `Process -> Tenant -> VM` chain in one
    /// packed CAS per level: bytes, messages, and requests move together.
    pub(super) fn reserve_packed_status(
        &self,
        bytes: u64,
        messages: u64,
        requests: u64,
    ) -> Result<(), ResourceLevel> {
        if !packed_delta_fits(bytes, messages, requests) {
            return Err(self.level());
        }
        let delta = packed(bytes, messages, requests);
        if !self.try_add_packed_delta(bytes, messages, requests, delta) {
            return Err(self.level());
        }
        if let Some(parent) = self.node.parent.as_ref() {
            if !parent.try_add_packed_delta(bytes, messages, requests, delta) {
                self.sub_packed(bytes, messages, requests);
                return Err(parent.level());
            }
            if let Some(root) = parent.node.parent.as_ref() {
                if !root.try_add_packed_delta(bytes, messages, requests, delta) {
                    parent.sub_packed(bytes, messages, requests);
                    self.sub_packed(bytes, messages, requests);
                    return Err(root.level());
                }
            }
        }
        Ok(())
    }

    pub(super) fn refund_packed_all(&self, bytes: u64, messages: u64, requests: u64) {
        self.sub_packed(bytes, messages, requests);
        if let Some(parent) = self.node.parent.as_ref() {
            parent.sub_packed(bytes, messages, requests);
            if let Some(root) = parent.node.parent.as_ref() {
                root.sub_packed(bytes, messages, requests);
            }
        }
    }
}

impl Reservation {
    pub fn resize_bytes(&mut self, target_bytes: u64) -> Result<(), String> {
        debug_assert!(
            self.amount.processes == 0 && self.amount.messages == 0 && self.amount.requests == 0
        );
        if target_bytes > self.amount.bytes {
            let extra = self.account.reserve(Resources {
                bytes: target_bytes - self.amount.bytes,
                ..Resources::default()
            })?;
            self.merge(extra);
        } else if target_bytes < self.amount.bytes {
            self.shrink_bytes(target_bytes);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
