use super::*;

pub(crate) struct EnvelopePayload {
    pub(crate) lists: Option<ListPayload>,
    pub(crate) bytes: Option<BytePayload>,
}

pub(crate) struct Envelope {
    pub(super) handler: u16,
    pub(super) fast_eligible: bool,
    pub(super) arguments: MessageArguments,
    pub(super) max_steps: u64,
    // List/byte payloads stay boxed behind `None` for scalar messages so the
    // envelope copies at claim, restore, and batch-pop time stay small.
    pub(super) payload: Option<Box<EnvelopePayload>>,
    pub(super) reply: Reply,
    pub(super) _charge: crate::resources::EnvelopeCharge,
}

const _: () = assert!(std::mem::size_of::<Envelope>() <= 96);

impl Envelope {
    #[inline]
    pub(crate) fn handler_index(&self) -> usize {
        usize::from(self.handler)
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn lists(&self) -> &ListPayload {
        self.payload
            .as_deref()
            .and_then(|p| p.lists.as_ref())
            .unwrap_or(ListPayload::empty_ref())
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn bytes(&self) -> &BytePayload {
        self.payload
            .as_deref()
            .and_then(|p| p.bytes.as_ref())
            .unwrap_or(BytePayload::empty_ref())
    }
}

pub(super) fn box_envelope_payload(
    lists: ListPayload,
    bytes: BytePayload,
) -> Option<Box<EnvelopePayload>> {
    let has_lists = lists.mask != 0 || !lists.is_empty();
    let has_bytes = !bytes.is_trivially_empty();
    if !has_lists && !has_bytes {
        return None;
    }
    Some(Box::new(EnvelopePayload {
        lists: has_lists.then_some(lists),
        bytes: has_bytes.then_some(bytes),
    }))
}

pub(super) fn envelope_fast_eligible(
    handler: &HandlerId,
    lists: &ListPayload,
    bytes: &BytePayload,
) -> bool {
    crate::execution::WorkerFibers::can_run_fast(handler, lists, bytes)
}

pub(super) enum Reply {
    None,
    External {
        table: Arc<ReplyTable>,
        generation: u32,
        slot: u16,
    },
    Language {
        generation: u64,
        slot: u32,
    },
}

const _: () = assert!(std::mem::size_of::<Reply>() == 16);

impl Reply {
    #[inline]
    pub(super) fn external(publisher: ReplyPublisher) -> Self {
        let (table, generation, slot) = publisher.into_parts();
        Self::External {
            table,
            generation,
            slot,
        }
    }

    #[inline]
    pub(super) fn language(key: RequestKey) -> Self {
        Self::Language {
            generation: key.generation,
            slot: key.slot,
        }
    }

    #[inline]
    pub(super) fn is_language(&self) -> bool {
        matches!(self, Self::Language { .. })
    }

    #[inline]
    pub(super) fn take_external(&mut self) -> Option<ReplyPublisher> {
        if matches!(self, Self::External { .. }) {
            let old = std::mem::ManuallyDrop::new(std::mem::replace(self, Self::None));
            let Self::External {
                table,
                generation,
                slot,
            } = &*old
            else {
                unreachable!()
            };
            // Safety: `old` is wrapped in `ManuallyDrop`, so `table` is moved out once
            // without running `Reply::drop`.
            let table = unsafe { std::ptr::read(table) };
            Some(ReplyPublisher::from_parts(table, *generation, *slot))
        } else {
            None
        }
    }

    #[inline]
    pub(super) fn take_language(&mut self) -> Option<RequestKey> {
        if let Self::Language { generation, slot } = *self {
            *self = Self::None;
            Some(RequestKey { slot, generation })
        } else {
            None
        }
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        let _ = self.take_external();
    }
}

#[derive(Clone, Copy)]
pub(super) struct RequestKey {
    pub(super) slot: u32,
    pub(super) generation: u64,
}

pub(super) struct RequestSlot {
    pub(super) generation: u64,
    pub(super) pending: Option<Pending>,
}

pub(super) struct Pending {
    pub(super) owner: SchedulerPid,
    pub(super) target: SchedulerPid,
    pub(super) capability: i64,
    pub(super) deadline: Instant,
    pub(super) outcome: Option<crate::RequestOutcome>,
    pub(super) publisher: bool,
    pub(super) completion: Option<Completion>,
    pub(super) _charge: Reservation,
}

pub(super) struct Completion {
    pub(super) handler: HandlerId,
    pub(super) max_steps: u64,
    pub(super) charge: Reservation,
}

pub(super) fn validate_scalar_module(
    module: &ScalarModule,
    stopping: bool,
    handler: &HandlerId,
    arguments: &[i64],
) -> Result<(), String> {
    if stopping || !Arc::ptr_eq(&module.inner, &handler.module.inner) {
        return Err("scheduler handler identity, phase or arguments mismatch".into());
    }
    let meta = handler.fast_meta();
    if meta.is_completion() {
        return Err("scheduler handler identity, phase or arguments mismatch".into());
    }
    if meta.all_plain_int() && arguments.len() == usize::from(meta.param_count) {
        return Ok(());
    }
    crate::message_values::validate_scalar_arguments(&handler.schema().parameters, arguments)
        .map_err(|err| format!("scheduler {err}"))
}

pub(super) fn validate_scalar(
    actor: &Actor,
    handler: &HandlerId,
    arguments: &[i64],
) -> Result<(), String> {
    validate_scalar_module(&actor.module, actor.stopping, handler, arguments)
}

pub(super) fn validate(
    actor: &Actor,
    handler: &HandlerId,
    arguments: &[i64],
    system: bool,
    lists: &ListPayload,
    bytes: &BytePayload,
) -> Result<(), String> {
    validate_checked(actor, handler, arguments, system, lists, bytes).map_err(|err| match err {
        crate::VmError::InvalidArguments(msg) => format!("scheduler {msg}"),
        other => String::from(other),
    })
}

pub(super) fn validate_checked(
    actor: &Actor,
    handler: &HandlerId,
    arguments: &[i64],
    system: bool,
    lists: &ListPayload,
    bytes: &BytePayload,
) -> Result<(), crate::VmError> {
    let schema = handler.schema();
    if actor.stopping
        || !Arc::ptr_eq(&actor.module.inner, &handler.module.inner)
        || schema.is_completion() != system
    {
        return Err(crate::VmError::Other(
            "scheduler handler identity, phase or arguments mismatch",
        ));
    }
    crate::message_values::validate_message_payload(
        &schema.parameters,
        arguments,
        system,
        true,
        lists,
        bytes,
    )
    .map_err(crate::VmError::InvalidArguments)
}

pub(super) fn envelope_precopied(
    actor: &Actor,
    handler: &HandlerId,
    arguments: &[i64],
    max_steps: u64,
    reply: Reply,
) -> Result<Envelope, String> {
    if actor.mailbox.count() >= actor.mailbox.capacity() {
        return Err(crate::VmError::MailboxFull.into());
    }
    let charge = actor.account.reserve_envelope(
        std::mem::size_of::<Envelope>() as u64 + MessageArguments::overflow_bytes(arguments.len()),
    )?;
    let arguments = MessageArguments::try_from_slice(arguments).map_err(String::from)?;
    let fast_eligible = handler.fast_meta().fast_scalar();
    Ok(Envelope {
        handler: handler.index as u16,
        fast_eligible,
        arguments,
        max_steps,
        payload: None,
        reply,
        _charge: charge,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn envelope(
    actor: &Actor,
    handler: &HandlerId,
    arguments: &[i64],
    max_steps: u64,
    lists: ListPayload,
    bytes: BytePayload,
    system: bool,
    reply: Reply,
) -> Result<Envelope, String> {
    envelope_checked(
        actor, handler, arguments, max_steps, lists, bytes, system, reply,
    )
    .map_err(String::from)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn envelope_checked(
    actor: &Actor,
    handler: &HandlerId,
    arguments: &[i64],
    max_steps: u64,
    lists: ListPayload,
    bytes: BytePayload,
    _system: bool,
    reply: Reply,
) -> Result<Envelope, crate::VmError> {
    if actor.mailbox.count() >= actor.mailbox.capacity() {
        return Err(crate::VmError::MailboxFull);
    }
    delayed_envelope_checked(actor, handler, arguments, max_steps, lists, bytes, reply)
}

pub(super) fn delayed_envelope_checked(
    actor: &Actor,
    handler: &HandlerId,
    arguments: &[i64],
    max_steps: u64,
    lists: ListPayload,
    mut bytes: BytePayload,
    reply: Reply,
) -> Result<Envelope, crate::VmError> {
    bytes.transfer_checked(&actor.account)?;
    let charge = actor.account.reserve_envelope(
        std::mem::size_of::<Envelope>() as u64
            + MessageArguments::overflow_bytes(arguments.len())
            + lists.overflow_bytes(),
    )?;
    let arguments = MessageArguments::try_from_slice(arguments).map_err(crate::VmError::Other)?;
    let fast_eligible = envelope_fast_eligible(handler, &lists, &bytes);
    Ok(Envelope {
        handler: handler.index as u16,
        fast_eligible,
        arguments,
        max_steps,
        payload: box_envelope_payload(lists, bytes),
        reply,
        _charge: charge,
    })
}
