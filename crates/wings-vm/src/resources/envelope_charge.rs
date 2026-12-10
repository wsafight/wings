use super::*;

impl EnvelopeCharge {
    pub(crate) fn into_raw(self) -> (u32, bool, bool) {
        let mut me = std::mem::ManuallyDrop::new(self);
        let bytes = me.bytes;
        let has_msg = me.messages != 0;
        let gated = me.gated;
        // Safety: `ManuallyDrop` skips `EnvelopeCharge::drop` (which would
        // refund the charge); we still drop the owned `ResourceAccount` `Arc`.
        unsafe { std::ptr::drop_in_place(&mut me.account) };
        (bytes, has_msg, gated)
    }

    pub(crate) fn from_raw(
        account: &ResourceAccount,
        bytes: u32,
        has_msg: bool,
        gated: bool,
    ) -> Self {
        Self {
            account: account.clone(),
            bytes,
            messages: u8::from(has_msg),
            gated,
        }
    }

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

impl Reservation {
    #[inline]
    pub(crate) fn into_raw_bytes(self) -> u64 {
        let mut me = std::mem::ManuallyDrop::new(self);
        debug_assert!(
            me.amount.processes == 0 && me.amount.messages == 0 && me.amount.requests == 0
        );
        let bytes = me.amount.bytes;
        // Safety: `ManuallyDrop` skips `Reservation::drop` (which would refund
        // the charge); we still drop the owned `ResourceAccount` `Arc`.
        unsafe { std::ptr::drop_in_place(&mut me.account) };
        bytes
    }

    #[inline]
    pub(crate) fn into_raw_actor_bytes(self) -> u64 {
        let mut me = std::mem::ManuallyDrop::new(self);
        debug_assert!(
            me.amount.processes == 1 && me.amount.messages == 0 && me.amount.requests == 0
        );
        let bytes = me.amount.bytes;
        unsafe { std::ptr::drop_in_place(&mut me.account) };
        bytes
    }

    #[inline]
    pub(crate) fn from_raw_bytes(account: &ResourceAccount, bytes: u64) -> Self {
        Self {
            account: account.clone(),
            amount: Resources {
                bytes,
                ..Resources::default()
            },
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
            if let Some(parent) = self.account.node.parent.as_ref() {
                parent.sub_node(self.amount);
                if let Some(root) = parent.node.parent.as_ref() {
                    root.sub_node(self.amount);
                }
            }
        }
    }
}
