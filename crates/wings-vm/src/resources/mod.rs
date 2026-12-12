mod counters;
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

    // Bytes and messages share one packed counter word (see `packed` below), so
    // an envelope (`bytes + messages`) adds and refunds with a single atomic
    // CAS/fetch per account level and never touches the VM-wide `gate` mutex.
    // `processes` and `requests` are counted separately in `used[1]`.
    fn packed_dimensions(self) -> Option<(u64, u64)> {
        if self.processes == 0 && self.requests == 0 && (self.bytes != 0 || self.messages != 0) {
            Some((self.bytes, self.messages))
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

/// `[0]` packs bytes + messages, `[1]` counts processes (low half) and
/// requests (high half). Not cache-line padded: there is one node per actor, so padding (64 B of
/// alignment plus a 48 B `ArcInner` header gap) dominated per-actor cost,
/// while shared VM/tenant nodes already absorb hot-path traffic in their
/// per-shard `CreditShard` caches.
struct PaddedCounters([AtomicU64; 2]);

/// Per-thread-shard credit cache for the shared `Vm` and `Tenant` accounts:
/// `.0` holds packed bytes + messages credit, `.1` holds requests credit.
#[repr(align(64))]
struct CreditShard(AtomicU64, AtomicU64);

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
    /// The scheduler's per-actor cancellation word lives here instead of in
    /// a second Arc allocation. Independently created tokens still use their
    /// own `AccountedFlag` so cancelling one cannot cancel unrelated tokens.
    cancellation: crate::control_flag::FlagWord,
    // Per-shard local credit cache for shared `Vm` and `Tenant` accounts so
    // hot message/request reservations avoid cross-core contention on `used[0]`.
    // `Process` accounts keep this `None` (0 extra bytes per actor).
    credits: Option<Box<[CreditShard; CREDIT_SHARDS]>>,
    parent_charged_bytes: u32,
    level: ResourceLevel,
    accounted_root: bool,
    used: PaddedCounters,
}

const _: () = assert!(std::mem::size_of::<AccountNode>() <= 96);
const _: () = assert!(arc_inner_bytes::<AccountNode>() <= 112);

impl Drop for AccountNode {
    fn drop(&mut self) {
        if self.parent_charged_bytes != 0 {
            if let Some(parent) = &self.parent {
                parent.refund_bytes(u64::from(self.parent_charged_bytes));
            }
        }
    }
}

// Bytes and messages share counter word `used[0]`: bytes take the low
// `BYTES_BITS` and messages the high `MESSAGES_BITS`, so an envelope reservation
// touches one atomic per account level without acquiring `gate`. The split
// leaves a 256 GiB byte ceiling and a 67,108,863 in-flight message ceiling per
// account.
//
// Processes and requests share `used[1]`, 32 bits each (4,294,967,295 per
// account). Requests keep a thread-sharded credit cache on the shared `Vm` and
// `Tenant` accounts, so counting them stays off cross-core cache lines.
const BYTES_BITS: u32 = 38;
const MESSAGES_BITS: u32 = 26;
const BYTES_FIELD_MAX: u64 = (1 << BYTES_BITS) - 1;
const MESSAGES_FIELD_MAX: u64 = (1 << MESSAGES_BITS) - 1;
const COUNT_BITS: u32 = 32;
const COUNT_FIELD_MAX: u64 = (1 << COUNT_BITS) - 1;
const _: () = assert!(BYTES_BITS + MESSAGES_BITS == 64);

#[inline]
fn packed(bytes: u64, messages: u64) -> u64 {
    (messages << BYTES_BITS) | bytes
}

#[inline]
fn packed_bytes(word: u64) -> u64 {
    word & BYTES_FIELD_MAX
}

#[inline]
fn packed_messages(word: u64) -> u64 {
    word >> BYTES_BITS
}

#[inline]
fn packed_delta_fits(bytes: u64, messages: u64) -> bool {
    bytes <= BYTES_FIELD_MAX && messages <= MESSAGES_FIELD_MAX
}

#[inline]
fn counted_processes(word: u64) -> u64 {
    word & COUNT_FIELD_MAX
}

#[inline]
fn counted_requests(word: u64) -> u64 {
    word >> COUNT_BITS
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

    pub(crate) fn cancellation_word(&self) -> &crate::control_flag::FlagWord {
        &self.node.cancellation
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
        let counted = self.node.used[1].load(Ordering::Acquire);
        Resources {
            bytes: packed_bytes(packed_word),
            processes: counted_processes(counted),
            messages: packed_messages(packed_word),
            requests: counted_requests(counted),
        }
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

    /// Adds bytes, messages and requests on this level only: the packed word
    /// first (one CAS), then requests, undoing the packed add if requests are
    /// refused.
    #[inline]
    fn try_add_level(&self, bytes: u64, messages: u64, requests: u64) -> bool {
        if (bytes != 0 || messages != 0) && !self.try_add_packed(bytes, messages) {
            return false;
        }
        if requests != 0 && !self.try_add_requests(requests) {
            if bytes != 0 || messages != 0 {
                self.sub_packed(bytes, messages);
            }
            return false;
        }
        true
    }

    #[inline]
    fn sub_level(&self, bytes: u64, messages: u64, requests: u64) {
        if bytes != 0 || messages != 0 {
            self.sub_packed(bytes, messages);
        }
        if requests != 0 {
            self.sub_requests(requests);
        }
    }

    /// Admission for the whole `Process -> Tenant -> VM` chain without the
    /// VM-wide gate: bytes and messages move in one packed CAS per level,
    /// requests (when present) in one more.
    pub(super) fn reserve_packed_status(
        &self,
        bytes: u64,
        messages: u64,
        requests: u64,
    ) -> Result<(), ResourceLevel> {
        if !self.try_add_level(bytes, messages, requests) {
            return Err(self.level());
        }
        if let Some(parent) = self.node.parent.as_ref() {
            if !parent.try_add_level(bytes, messages, requests) {
                self.sub_level(bytes, messages, requests);
                return Err(parent.level());
            }
            if let Some(root) = parent.node.parent.as_ref() {
                if !root.try_add_level(bytes, messages, requests) {
                    parent.sub_level(bytes, messages, requests);
                    self.sub_level(bytes, messages, requests);
                    return Err(root.level());
                }
            }
        }
        Ok(())
    }

    pub(super) fn refund_packed_all(&self, bytes: u64, messages: u64, requests: u64) {
        self.sub_level(bytes, messages, requests);
        if let Some(parent) = self.node.parent.as_ref() {
            parent.sub_level(bytes, messages, requests);
            if let Some(root) = parent.node.parent.as_ref() {
                root.sub_level(bytes, messages, requests);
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
