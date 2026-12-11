//! Lock-free counter operations behind `ResourceAccount`: the packed
//! bytes+messages word, the processes+requests word, and the thread-sharded
//! credit caches that keep the shared VM and tenant accounts off cross-core
//! cache lines.

use super::*;

impl ResourceAccount {
    #[inline]
    pub(super) fn try_add_dim(&self, index: usize, delta: u64) -> bool {
        // Deltas that exceed a field's width are rejected as exhaustion.
        match index {
            0 => self.try_add_packed(delta, 0),
            1 => self.try_add_processes(delta),
            2 => self.try_add_packed(0, delta),
            _ => self.try_add_requests(delta),
        }
    }

    #[inline]
    fn try_add_processes(&self, delta: u64) -> bool {
        if delta > COUNT_FIELD_MAX {
            return false;
        }
        let counter = &self.node.used[1];
        let limit = self.node.limit.processes;
        let mut current = counter.load(Ordering::Relaxed);
        loop {
            // `limit` is at most `COUNT_FIELD_MAX`, so a successful add never
            // carries into the requests half.
            if counted_processes(current) + delta > limit {
                return false;
            }
            match counter.compare_exchange_weak(
                current,
                current + delta,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    #[inline]
    fn try_add_requests_central(&self, delta: u64) -> bool {
        let counter = &self.node.used[1];
        let limit = self.node.limit.requests;
        let mut current = counter.load(Ordering::Relaxed);
        loop {
            if counted_requests(current) + delta > limit {
                return false;
            }
            match counter.compare_exchange_weak(
                current,
                current + (delta << COUNT_BITS),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    #[inline]
    fn sub_requests_central(&self, delta: u64) {
        self.node.used[1].fetch_sub(delta << COUNT_BITS, Ordering::Relaxed);
    }

    /// Counts `delta` in-flight requests. On shared `Vm`/`Tenant` accounts the
    /// fast path draws from a thread-sharded credit cache and touches the
    /// central counter only on batch refills or exhaustion.
    #[inline]
    pub(super) fn try_add_requests(&self, delta: u64) -> bool {
        if delta > COUNT_FIELD_MAX {
            return false;
        }
        let Some(shards) = self.node.credits.as_deref() else {
            return self.try_add_requests_central(delta);
        };
        let shard = &shards[thread_credit_shard()].1;
        let mut credit = shard.load(Ordering::Relaxed);
        while credit >= delta {
            match shard.compare_exchange_weak(
                credit,
                credit - delta,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => credit = actual,
            }
        }
        if delta <= CREDIT_BATCH_REQUESTS
            && self.try_add_requests_central(delta + CREDIT_BATCH_REQUESTS)
        {
            self.deposit_requests_credit(shard, CREDIT_BATCH_REQUESTS);
            return true;
        }
        if self.try_add_requests_central(delta) {
            return true;
        }
        // Reclaim unspent credits across all shards before declaring exhaustion.
        self.drain_credits();
        self.try_add_requests_central(delta)
    }

    #[inline]
    fn deposit_requests_credit(&self, shard: &AtomicU64, amount: u64) {
        let mut credit = shard.load(Ordering::Relaxed);
        loop {
            let keep = amount.min(CREDIT_MAX_REQUESTS.saturating_sub(credit));
            if keep == 0 {
                self.sub_requests_central(amount);
                return;
            }
            match shard.compare_exchange_weak(
                credit,
                credit + keep,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    if amount > keep {
                        self.sub_requests_central(amount - keep);
                    }
                    return;
                }
                Err(actual) => credit = actual,
            }
        }
    }

    #[inline]
    pub(super) fn sub_requests(&self, delta: u64) {
        if let Some(shards) = self.node.credits.as_deref() {
            if delta <= CREDIT_MAX_REQUESTS {
                self.deposit_requests_credit(&shards[thread_credit_shard()].1, delta);
                return;
            }
        }
        self.sub_requests_central(delta);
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
            let requests = shard.1.swap(0, Ordering::AcqRel);
            if requests != 0 {
                self.sub_requests_central(requests);
            }
        }
    }

    #[inline]
    pub(super) fn try_add_packed_delta_central(
        &self,
        bytes: u64,
        messages: u64,
        delta: u64,
    ) -> bool {
        let counter = &self.node.used[0];
        let limit = self.node.limit;
        let mut current = counter.load(Ordering::Relaxed);
        loop {
            if packed_bytes(current) + bytes > limit.bytes
                || packed_messages(current) + messages > limit.messages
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
    fn deposit_shard_credit(&self, shard: &CreditShard, bytes: u64, messages: u64) {
        let mut current = shard.0.load(Ordering::Relaxed);
        loop {
            let cb = packed_bytes(current);
            let cm = packed_messages(current);
            let keep_b = bytes.min(CREDIT_MAX_BYTES.saturating_sub(cb));
            let keep_m = messages.min(CREDIT_MAX_MESSAGES.saturating_sub(cm));
            let keep_delta = packed(keep_b, keep_m);
            if keep_delta == 0 {
                self.node.used[0].fetch_sub(packed(bytes, messages), Ordering::Relaxed);
                return;
            }
            match shard.0.compare_exchange_weak(
                current,
                current + keep_delta,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    let overflow = packed(bytes - keep_b, messages - keep_m);
                    if overflow != 0 {
                        self.node.used[0].fetch_sub(overflow, Ordering::Relaxed);
                    }
                    return;
                }
                Err(actual) => current = actual,
            }
        }
    }

    /// One CAS attempt on the shared bytes+messages word using a prevalidated,
    /// prepacked `delta`: both fields must satisfy their dimension limits for
    /// the whole add to land. On shared `Vm`/`Tenant` accounts, fast-path
    /// reservations draw from a thread-sharded local credit cache and only
    /// touch central `used[0]` on batch refills or exhaustion.
    #[inline]
    pub(super) fn try_add_packed_delta(&self, bytes: u64, messages: u64, delta: u64) -> bool {
        let Some(shards) = self.node.credits.as_deref() else {
            return self.try_add_packed_delta_central(bytes, messages, delta);
        };
        let shard = &shards[thread_credit_shard()];
        let mut current = shard.0.load(Ordering::Relaxed);
        while packed_bytes(current) >= bytes && packed_messages(current) >= messages {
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
        if refill_b != 0 || refill_m != 0 {
            let total_b = bytes + refill_b;
            let total_m = messages + refill_m;
            if packed_delta_fits(total_b, total_m)
                && self.try_add_packed_delta_central(total_b, total_m, packed(total_b, total_m))
            {
                self.deposit_shard_credit(shard, refill_b, refill_m);
                return true;
            }
        }
        if self.try_add_packed_delta_central(bytes, messages, delta) {
            return true;
        }
        // Reclaim unspent credits across all shards before declaring exhaustion.
        self.drain_credits();
        self.try_add_packed_delta_central(bytes, messages, delta)
    }

    #[inline]
    pub(super) fn try_add_packed(&self, bytes: u64, messages: u64) -> bool {
        if !packed_delta_fits(bytes, messages) {
            return false;
        }
        self.try_add_packed_delta(bytes, messages, packed(bytes, messages))
    }

    #[inline]
    pub(super) fn sub_dim(&self, index: usize, delta: u64) {
        match index {
            0 => self.sub_packed(delta, 0),
            1 => {
                self.node.used[1].fetch_sub(delta, Ordering::Relaxed);
            }
            2 => self.sub_packed(0, delta),
            _ => self.sub_requests(delta),
        }
    }

    #[inline]
    pub(super) fn sub_packed(&self, bytes: u64, messages: u64) {
        if let Some(shards) = self.node.credits.as_deref() {
            if bytes <= CREDIT_MAX_BYTES && messages <= CREDIT_MAX_MESSAGES {
                let shard = &shards[thread_credit_shard()];
                self.deposit_shard_credit(shard, bytes, messages);
                return;
            }
        }
        self.node.used[0].fetch_sub(packed(bytes, messages), Ordering::Relaxed);
    }
}
