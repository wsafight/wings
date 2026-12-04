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

#[repr(align(64))]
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

#[repr(C, align(64))]
struct AccountNode {
    // Read-mostly hierarchy & limit metadata stays in MESI Shared state on
    // line 0, separated from the hot atomic counters below and from `Arc`'s
    // refcount word.
    limit: Resources,
    parent: Option<Reservation>,
    gate: Arc<Mutex<()>>,
    // Per-shard local credit cache for shared `Vm` and `Tenant` accounts so
    // hot message/request reservations avoid cross-core contention on `used[0]`.
    // `Process` accounts keep this `None` (0 extra bytes per actor).
    credits: Option<Box<[CreditShard; CREDIT_SHARDS]>>,
    level: ResourceLevel,
    accounted_root: bool,
    // `[0]` packs bytes + messages + requests, `[1]` holds processes.
    used: PaddedCounters,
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
        let bootstrap = (std::mem::size_of::<AccountNode>()
            + SHARD_TABLE_BYTES
            + std::mem::size_of::<Mutex<()>>()
            + 4 * std::mem::size_of::<usize>()
            + crate::native_sync::MUTEX_BYTES) as u64;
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
    fn try_add_dim(&self, index: usize, delta: u64) -> bool {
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
    fn drain_credits(&self) {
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
    fn try_add_packed_delta_central(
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
    fn try_add_packed_delta(&self, bytes: u64, messages: u64, requests: u64, delta: u64) -> bool {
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
    fn try_add_packed(&self, bytes: u64, messages: u64, requests: u64) -> bool {
        if !packed_delta_fits(bytes, messages, requests) {
            return false;
        }
        self.try_add_packed_delta(bytes, messages, requests, packed(bytes, messages, requests))
    }

    #[inline]
    fn sub_dim(&self, index: usize, delta: u64) {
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
    fn sub_packed(&self, bytes: u64, messages: u64, requests: u64) {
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

    fn reserve_dim_status(&self, index: usize, delta: u64) -> Result<(), ResourceLevel> {
        if delta == 0 {
            return Ok(());
        }
        if !self.try_add_dim(index, delta) {
            return Err(self.level());
        }
        if let Some(parent) = self.node.parent.as_ref().map(|parent| &parent.account) {
            if !parent.try_add_dim(index, delta) {
                self.sub_dim(index, delta);
                return Err(parent.level());
            }
            if let Some(root) = parent.node.parent.as_ref().map(|parent| &parent.account) {
                if !root.try_add_dim(index, delta) {
                    parent.sub_dim(index, delta);
                    self.sub_dim(index, delta);
                    return Err(root.level());
                }
            }
        }
        Ok(())
    }

    fn refund_dim_all(&self, index: usize, delta: u64) {
        if delta == 0 {
            return;
        }
        self.sub_dim(index, delta);
        if let Some(parent) = self.node.parent.as_ref().map(|parent| &parent.account) {
            parent.sub_dim(index, delta);
            if let Some(root) = parent.node.parent.as_ref().map(|parent| &parent.account) {
                root.sub_dim(index, delta);
            }
        }
    }

    /// Packed admission for the whole `Process -> Tenant -> VM` chain in one
    /// packed CAS per level: bytes, messages, and requests move together.
    fn reserve_packed_status(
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
        if let Some(parent) = self.node.parent.as_ref().map(|parent| &parent.account) {
            if !parent.try_add_packed_delta(bytes, messages, requests, delta) {
                self.sub_packed(bytes, messages, requests);
                return Err(parent.level());
            }
            if let Some(root) = parent.node.parent.as_ref().map(|parent| &parent.account) {
                if !root.try_add_packed_delta(bytes, messages, requests, delta) {
                    parent.sub_packed(bytes, messages, requests);
                    self.sub_packed(bytes, messages, requests);
                    return Err(root.level());
                }
            }
        }
        Ok(())
    }

    fn refund_packed_all(&self, bytes: u64, messages: u64, requests: u64) {
        self.sub_packed(bytes, messages, requests);
        if let Some(parent) = self.node.parent.as_ref().map(|parent| &parent.account) {
            parent.sub_packed(bytes, messages, requests);
            if let Some(root) = parent.node.parent.as_ref().map(|parent| &parent.account) {
                root.sub_packed(bytes, messages, requests);
            }
        }
    }

    fn try_add_node(&self, amount: Resources) -> bool {
        if amount.is_zero() {
            return true;
        }
        if let Some((index, delta)) = amount.single_dimension() {
            return self.try_add_dim(index, delta);
        }
        if let Some((bytes, messages, requests)) = amount.packed_dimensions() {
            return self.try_add_packed(bytes, messages, requests);
        }
        let deltas = amount.as_array();
        for index in 0..4 {
            let delta = deltas[index];
            if delta == 0 {
                continue;
            }
            if !self.try_add_dim(index, delta) {
                for (rollback, &added) in deltas[..index].iter().enumerate() {
                    if added != 0 {
                        self.sub_dim(rollback, added);
                    }
                }
                return false;
            }
        }
        true
    }

    fn sub_node(&self, amount: Resources) {
        if let Some((index, delta)) = amount.single_dimension() {
            self.sub_dim(index, delta);
            return;
        }
        if let Some((bytes, messages, requests)) = amount.packed_dimensions() {
            self.sub_packed(bytes, messages, requests);
            return;
        }
        let deltas = amount.as_array();
        for (index, &delta) in deltas.iter().enumerate() {
            if delta != 0 {
                self.sub_dim(index, delta);
            }
        }
    }

    pub(crate) fn is_child_of(&self, parent: &Self) -> bool {
        self.node
            .parent
            .as_ref()
            .is_some_and(|owner| owner.account.same(parent))
    }

    #[inline]
    pub(crate) fn reserve_bytes(&self, bytes: u64) -> Result<Reservation, String> {
        self.reserve_dim_status(0, bytes)
            .map(|()| Reservation {
                account: self.clone(),
                amount: Resources {
                    bytes,
                    ..Resources::default()
                },
            })
            .map_err(|level| String::from(crate::VmError::ResourceExhausted(level)))
    }

    pub fn reserve(&self, amount: Resources) -> Result<Reservation, String> {
        self.reserve_checked(amount).map_err(String::from)
    }

    pub(crate) fn reserve_checked(&self, amount: Resources) -> Result<Reservation, crate::VmError> {
        self.reserve_status(amount)
            .map_err(crate::VmError::ResourceExhausted)
    }

    pub(crate) fn reserve_envelope(&self, bytes: u64) -> Result<EnvelopeCharge, crate::VmError> {
        let compact_bytes =
            u32::try_from(bytes).map_err(|_| crate::VmError::ResourceExhausted(self.level()))?;
        self.reserve_packed_status(bytes, 1, 0)
            .map_err(crate::VmError::ResourceExhausted)?;
        Ok(EnvelopeCharge {
            account: self.clone(),
            bytes: compact_bytes,
            messages: 1,
            gated: false,
        })
    }

    /// Reserves both an envelope (`bytes + messages: 1`) and an ingress
    /// request (`requests: 1`) in a single 3-level packed CAS, then splits the
    /// ownership into independent drop handles.
    pub(crate) fn reserve_request_envelope(
        &self,
        bytes: u64,
    ) -> Result<(EnvelopeCharge, Reservation), crate::VmError> {
        let compact_bytes =
            u32::try_from(bytes).map_err(|_| crate::VmError::ResourceExhausted(self.level()))?;
        self.reserve_packed_status(bytes, 1, 1)
            .map_err(crate::VmError::ResourceExhausted)?;
        Ok((
            EnvelopeCharge {
                account: self.clone(),
                bytes: compact_bytes,
                messages: 1,
                gated: false,
            },
            Reservation {
                account: self.clone(),
                amount: Resources {
                    requests: 1,
                    ..Resources::default()
                },
            },
        ))
    }

    #[inline]
    pub(crate) fn try_add_bytes_local(&self, bytes: u64) -> bool {
        self.try_add_packed(bytes, 0, 0)
    }

    #[inline]
    pub(crate) fn sub_bytes_local(&self, bytes: u64) {
        self.sub_packed(bytes, 0, 0);
    }

    pub(crate) fn reserve_status(&self, amount: Resources) -> Result<Reservation, ResourceLevel> {
        if amount.is_zero() {
            return Ok(Reservation {
                account: self.clone(),
                amount,
            });
        }
        if let Some((index, delta)) = amount.single_dimension() {
            self.reserve_dim_status(index, delta)?;
            return Ok(Reservation {
                account: self.clone(),
                amount,
            });
        }
        let _guard = amount.is_multi_dimensional().then(|| {
            self.node
                .gate
                .lock()
                .unwrap_or_else(|error| error.into_inner())
        });
        if !self.try_add_node(amount) {
            return Err(self.level());
        }
        if let Some(parent) = self.node.parent.as_ref().map(|parent| &parent.account) {
            if !parent.try_add_node(amount) {
                self.sub_node(amount);
                return Err(parent.level());
            }
            if let Some(root) = parent.node.parent.as_ref().map(|parent| &parent.account) {
                if !root.try_add_node(amount) {
                    parent.sub_node(amount);
                    self.sub_node(amount);
                    return Err(root.level());
                }
            }
        }
        Ok(Reservation {
            account: self.clone(),
            amount,
        })
    }

    fn create(
        level: ResourceLevel,
        limit: Resources,
        parent: Option<Reservation>,
        bootstrap: u64,
    ) -> Self {
        let gate = parent.as_ref().map_or_else(
            || Arc::new(crate::native_sync::mutex(())),
            |parent| parent.account.node.gate.clone(),
        );
        let credits = if level != ResourceLevel::Process {
            Some(Box::new(std::array::from_fn(|_| {
                CreditShard(AtomicU64::new(0))
            })))
        } else {
            None
        };
        Self {
            node: Arc::new(AccountNode {
                level,
                accounted_root: bootstrap != 0,
                // Packed-counter ceilings: limits above the field widths are
                // saturated since `used` could never report past them anyway.
                limit: Resources {
                    bytes: limit.bytes.min(BYTES_FIELD_MAX),
                    processes: limit.processes,
                    messages: limit.messages.min(MESSAGES_FIELD_MAX),
                    requests: limit.requests.min(REQUESTS_FIELD_MAX),
                },
                parent,
                credits,
                used: PaddedCounters([AtomicU64::new(bootstrap), AtomicU64::new(0)]),
                gate,
            }),
        }
    }

    fn child(
        &self,
        required: ResourceLevel,
        level: ResourceLevel,
        limit: Resources,
    ) -> Result<Self, String> {
        if self.has_accounted_root() {
            return self.child_accounted(required, level, limit);
        }
        if self.level() != required {
            return Err("resource account hierarchy must be VM -> tenant -> process".into());
        }
        Ok(Self::create(
            level,
            limit,
            Some(Reservation {
                account: self.clone(),
                amount: Resources::default(),
            }),
            0,
        ))
    }

    fn child_accounted(
        &self,
        required: ResourceLevel,
        level: ResourceLevel,
        limit: Resources,
    ) -> Result<Self, String> {
        if self.level() != required {
            return Err("resource account hierarchy must be VM -> tenant -> process".into());
        }
        let shard_bytes = if level == ResourceLevel::Tenant {
            SHARD_TABLE_BYTES
        } else {
            0
        };
        let charge = self.reserve(Resources {
            bytes: (std::mem::size_of::<AccountNode>()
                + shard_bytes
                + 2 * std::mem::size_of::<usize>()) as u64,
            ..Resources::default()
        })?;
        Ok(Self::create(level, limit, Some(charge), 0))
    }

    fn path(&self) -> [Option<&Self>; 3] {
        let parent = self.node.parent.as_ref().map(|parent| &parent.account);
        let root =
            parent.and_then(|parent| parent.node.parent.as_ref().map(|parent| &parent.account));
        [Some(self), parent, root]
    }

    fn root(&self) -> &Self {
        self.path()
            .into_iter()
            .flatten()
            .last()
            .expect("account root")
    }

    pub(crate) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.node, &other.node)
    }

    pub(crate) fn same_vm(&self, other: &Self) -> bool {
        self.root().same(other.root())
    }

    pub(crate) fn has_accounted_root(&self) -> bool {
        self.root().node.accounted_root
    }
}

impl Reservation {
    pub fn amount(&self) -> Resources {
        self.amount
    }

    #[inline]
    pub(crate) fn account(&self) -> &ResourceAccount {
        &self.account
    }

    pub(crate) fn merge(&mut self, mut other: Self) {
        debug_assert!(self.account.same(&other.account));
        self.amount = self.amount.add_unchecked(other.amount);
        other.amount = Resources::default();
    }

    #[inline]
    pub(crate) fn merge_envelope(&mut self, mut charge: EnvelopeCharge) {
        debug_assert!(self.account.same(&charge.account));
        self.amount = self.amount.add_unchecked(Resources {
            bytes: u64::from(charge.bytes),
            messages: u64::from(charge.messages),
            ..Resources::default()
        });
        charge.bytes = 0;
        charge.messages = 0;
    }

    pub fn transfer(&mut self, target: &ResourceAccount) -> Result<(), String> {
        self.transfer_checked(target).map_err(String::from)
    }

    pub(crate) fn transfer_checked(
        &mut self,
        target: &ResourceAccount,
    ) -> Result<(), crate::VmError> {
        if self.account.same(target) {
            return Ok(());
        }
        if target.is_child_of(&self.account) {
            if self.amount.is_zero() {
                self.account = target.clone();
                return Ok(());
            }
            let guard = self.amount.is_multi_dimensional().then(|| {
                target
                    .node
                    .gate
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
            });
            if !target.try_add_node(self.amount) {
                return Err(crate::VmError::ResourceExhausted(target.level()));
            }
            drop(guard);
            self.account = target.clone();
            return Ok(());
        }
        if self.account.is_child_of(target) {
            if !self.amount.is_zero() {
                let guard = self.amount.is_multi_dimensional().then(|| {
                    target
                        .node
                        .gate
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                });
                self.account.sub_node(self.amount);
                drop(guard);
            }
            self.account = target.clone();
            return Ok(());
        }
        if !self.account.root().same(target.root()) {
            return Err(crate::VmError::Other(
                "resource transfer requires the same VM account",
            ));
        }
        if self.amount.is_zero() {
            self.account = target.clone();
            return Ok(());
        }
        let guard = self.amount.is_multi_dimensional().then(|| {
            target
                .node
                .gate
                .lock()
                .unwrap_or_else(|error| error.into_inner())
        });
        let source_path = self.account.path();
        let target_path = target.path();
        for (depth, node) in target_path.iter().enumerate() {
            if let Some(node) = node {
                let shared = source_path.iter().flatten().any(|source| node.same(source));
                if !shared && !node.try_add_node(self.amount) {
                    let level = node.level();
                    for previous in target_path[..depth].iter().flatten() {
                        if !source_path
                            .iter()
                            .flatten()
                            .any(|source| previous.same(source))
                        {
                            previous.sub_node(self.amount);
                        }
                    }
                    return Err(crate::VmError::ResourceExhausted(level));
                }
            }
        }
        for node in source_path.into_iter().flatten() {
            if !target_path
                .iter()
                .flatten()
                .any(|target_node| node.same(target_node))
            {
                node.sub_node(self.amount);
            }
        }
        drop(guard);
        self.account = target.clone();
        Ok(())
    }
}

impl EnvelopeCharge {
    pub(crate) fn from_reservation(reservation: Reservation) -> Self {
        let reservation = std::mem::ManuallyDrop::new(reservation);
        let amount = reservation.amount;
        debug_assert!(amount.processes == 0 && amount.requests == 0 && amount.messages <= 1);
        let gated = amount.is_multi_dimensional();
        // Safety: `ManuallyDrop` prevents `Reservation::drop` from running,
        // so moving `account` transfers ownership without an `Arc` clone/drop.
        let account = unsafe { std::ptr::read(&reservation.account) };
        Self {
            account,
            bytes: u32::try_from(amount.bytes).expect("envelope charge bytes fits in u32"),
            messages: amount.messages as u8,
            gated,
        }
    }

    pub(crate) fn into_reservation(self) -> Reservation {
        let me = std::mem::ManuallyDrop::new(self);
        // Safety: `ManuallyDrop` prevents `EnvelopeCharge::drop` from running,
        // transferring `account` and its charge without an `Arc` clone/drop.
        let account = unsafe { std::ptr::read(&me.account) };
        Reservation {
            account,
            amount: Resources {
                bytes: u64::from(me.bytes),
                messages: u64::from(me.messages),
                ..Resources::default()
            },
        }
    }
}

impl Drop for EnvelopeCharge {
    fn drop(&mut self) {
        if self.bytes == 0 && self.messages == 0 {
            return;
        }
        let _guard = self.gated.then(|| {
            self.account
                .node
                .gate
                .lock()
                .unwrap_or_else(|error| error.into_inner())
        });
        if self.messages != 0 || self.bytes != 0 {
            self.account
                .refund_packed_all(u64::from(self.bytes), u64::from(self.messages), 0);
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some((index, delta)) = self.amount.single_dimension() {
            self.account.refund_dim_all(index, delta);
            return;
        }
        if !self.amount.is_zero() {
            let _guard = self.amount.is_multi_dimensional().then(|| {
                self.account
                    .node
                    .gate
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
            });
            self.account.sub_node(self.amount);
            if let Some(parent) = self
                .account
                .node
                .parent
                .as_ref()
                .map(|parent| &parent.account)
            {
                parent.sub_node(self.amount);
                if let Some(root) = parent.node.parent.as_ref().map(|parent| &parent.account) {
                    root.sub_node(self.amount);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
