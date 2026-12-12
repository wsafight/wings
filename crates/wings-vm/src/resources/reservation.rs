use super::*;

impl ResourceAccount {
    pub(super) fn try_add_node(&self, amount: Resources) -> bool {
        if amount.is_zero() {
            return true;
        }
        if let Some((index, delta)) = amount.single_dimension() {
            return self.try_add_dim(index, delta);
        }
        if let Some((bytes, messages)) = amount.packed_dimensions() {
            return self.try_add_packed(bytes, messages);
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

    pub(super) fn sub_node(&self, amount: Resources) {
        if let Some((index, delta)) = amount.single_dimension() {
            self.sub_dim(index, delta);
            return;
        }
        if let Some((bytes, messages)) = amount.packed_dimensions() {
            self.sub_packed(bytes, messages);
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
            .is_some_and(|owner| owner.same(parent))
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

    #[inline]
    pub(crate) fn refund_bytes(&self, bytes: u64) {
        if bytes != 0 {
            self.refund_dim_all(0, bytes);
        }
    }

    /// Refunds an actor's `{ bytes, processes: 1 }` reservation without holding
    /// a 40-byte `Reservation` inside `Actor`. Both dimensions refund through
    /// the lock-free per-dimension atomic paths — never the shared `gate`
    /// mutex — matching `reserve_actor`.
    pub(crate) fn refund_actor(&self, bytes: u64) {
        self.refund_dim_all(1, 1);
        self.refund_bytes(bytes);
    }

    /// Reserves the actor process slot and its control bytes as two
    /// independent single-dimension admissions. Splitting the pair keeps every
    /// spawn off the VM-wide `gate` mutex that a joint multi-dimensional
    /// reservation would otherwise serialize on; concurrent `used()` readers
    /// already observe admissions non-atomically across dimensions.
    pub(crate) fn reserve_actor(&self, bytes: u64) -> Result<Reservation, crate::VmError> {
        self.reserve_dim_status(1, 1)
            .map_err(crate::VmError::ResourceExhausted)?;
        match self.reserve_dim_status(0, bytes) {
            Ok(()) => Ok(Reservation {
                account: self.clone(),
                amount: Resources {
                    bytes,
                    processes: 1,
                    ..Resources::default()
                },
            }),
            Err(level) => {
                self.refund_dim_all(1, 1);
                Err(crate::VmError::ResourceExhausted(level))
            }
        }
    }

    pub fn reserve(&self, amount: Resources) -> Result<Reservation, String> {
        self.reserve_checked(amount).map_err(String::from)
    }

    pub(crate) fn reserve_checked(&self, amount: Resources) -> Result<Reservation, crate::VmError> {
        self.reserve_status(amount)
            .map_err(crate::VmError::ResourceExhausted)
    }

    pub(crate) fn reserve_envelope(&self, bytes: u64) -> Result<EnvelopeCharge, crate::VmError> {
        let compact_bytes = self.reserve_envelope_raw(bytes)?;
        Ok(EnvelopeCharge {
            account: self.clone(),
            bytes: compact_bytes,
            messages: 1,
            gated: false,
        })
    }

    #[inline]
    pub(crate) fn reserve_envelope_raw(&self, bytes: u64) -> Result<u32, crate::VmError> {
        let compact_bytes =
            u32::try_from(bytes).map_err(|_| crate::VmError::ResourceExhausted(self.level()))?;
        self.reserve_packed_status(bytes, 1, 0)
            .map_err(crate::VmError::ResourceExhausted)?;
        Ok(compact_bytes)
    }

    /// Reserves both an envelope (`bytes + messages: 1`) and an ingress
    /// request (`requests: 1`) across the three levels, then splits the
    /// ownership into independent handles without cloning `account` for the envelope.
    #[inline]
    pub(crate) fn reserve_request_envelope_raw(
        &self,
        bytes: u64,
    ) -> Result<(u32, Reservation), crate::VmError> {
        let compact_bytes =
            u32::try_from(bytes).map_err(|_| crate::VmError::ResourceExhausted(self.level()))?;
        self.reserve_packed_status(bytes, 1, 1)
            .map_err(crate::VmError::ResourceExhausted)?;
        Ok((
            compact_bytes,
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
    pub(crate) fn release_envelope_raw(&self, bytes: u64, messages: u64, gated: bool) {
        if bytes == 0 && messages == 0 {
            return;
        }
        let _guard = gated.then(|| {
            self.node
                .gate
                .lock()
                .unwrap_or_else(|error| error.into_inner())
        });
        self.refund_packed_all(bytes, messages, 0);
    }

    #[inline]
    pub(crate) fn try_add_bytes_local(&self, bytes: u64) -> bool {
        self.try_add_packed(bytes, 0)
    }

    #[inline]
    pub(crate) fn sub_bytes_local(&self, bytes: u64) {
        self.sub_packed(bytes, 0);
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
        if let Some(parent) = self.node.parent.as_ref() {
            if !parent.try_add_node(amount) {
                self.sub_node(amount);
                return Err(parent.level());
            }
            if let Some(root) = parent.node.parent.as_ref() {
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

    pub(super) fn create(
        level: ResourceLevel,
        limit: Resources,
        parent: Option<Reservation>,
        bootstrap: u64,
    ) -> Self {
        let gate = parent.as_ref().map_or_else(
            || Arc::new(crate::native_sync::mutex(())),
            |parent| parent.account.node.gate.clone(),
        );
        let (parent_account, parent_charged_bytes) = match parent {
            Some(charge) => {
                let account = charge.account.clone();
                let bytes = u32::try_from(charge.into_raw_bytes())
                    .expect("account node charge fits in u32");
                (Some(account), bytes)
            }
            None => (None, 0),
        };
        let credits = if level != ResourceLevel::Process {
            Some(Box::new(std::array::from_fn(|_| {
                CreditShard(AtomicU64::new(0), AtomicU64::new(0))
            })))
        } else {
            None
        };
        Self {
            node: Arc::new(AccountNode {
                level,
                accounted_root: bootstrap != 0,
                // Counter ceilings: limits above the field widths are saturated
                // since `used` could never report past them anyway.
                limit: Resources {
                    bytes: limit.bytes.min(BYTES_FIELD_MAX),
                    processes: limit.processes.min(COUNT_FIELD_MAX),
                    messages: limit.messages.min(MESSAGES_FIELD_MAX),
                    requests: limit.requests.min(COUNT_FIELD_MAX),
                },
                parent: parent_account,
                parent_charged_bytes,
                credits,
                used: PaddedCounters([AtomicU64::new(bootstrap), AtomicU64::new(0)]),
                gate,
                cancellation: crate::control_flag::FlagWord::default(),
            }),
        }
    }

    pub(super) fn child(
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

    pub(super) fn child_accounted(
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
            bytes: arc_inner_bytes::<AccountNode>() + shard_bytes as u64,
            ..Resources::default()
        })?;
        Ok(Self::create(level, limit, Some(charge), 0))
    }

    pub(super) fn path(&self) -> [Option<&Self>; 3] {
        let parent = self.node.parent.as_ref();
        let root = parent.and_then(|parent| parent.node.parent.as_ref());
        [Some(self), parent, root]
    }

    pub(super) fn root(&self) -> &Self {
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

    pub(crate) fn shrink_bytes(&mut self, target_bytes: u64) {
        debug_assert!(
            self.amount.processes == 0 && self.amount.messages == 0 && self.amount.requests == 0
        );
        if target_bytes < self.amount.bytes {
            let refund = self.amount.bytes - target_bytes;
            self.amount.bytes = target_bytes;
            self.account.refund_dim_all(0, refund);
        }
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
