use super::*;

impl ScalarWorker {
    pub fn spawn(
        &mut self,
        module: &ScalarModule,
        limits: Resources,
        mailbox_capacity: usize,
    ) -> Result<Pid, String> {
        self.spawn_configured(module, limits, mailbox_capacity, None)
    }

    pub fn spawn_with_heap(
        &mut self,
        module: &ScalarModule,
        limits: Resources,
        mailbox_capacity: usize,
        heap_records: usize,
    ) -> Result<Pid, String> {
        self.spawn_configured(module, limits, mailbox_capacity, Some(heap_records))
    }

    pub(crate) fn spawn_configured(
        &mut self,
        module: &ScalarModule,
        limits: Resources,
        mailbox_capacity: usize,
        heap_records: Option<usize>,
    ) -> Result<Pid, String> {
        module.validate_vm(&self.tenant)?;
        if !(1..=MAX_MAILBOX).contains(&mailbox_capacity) {
            return Err("mailbox requires 1..=64 messages".into());
        }
        let index = self
            .slots
            .iter()
            .position(|slot| slot.actor.is_none() && slot.generation != 0)
            .ok_or("worker process table exhausted")?;
        let capability =
            wings_abi::encode_capability(self.identity, index as u32, self.slots[index].generation)
                .ok_or("process capabilities exhausted")?;
        let bytes = std::mem::size_of::<Actor>()
            + mailbox_capacity * std::mem::size_of::<Option<Message>>();
        let charge = self.tenant.reserve(Resources {
            bytes: bytes as u64,
            processes: 1,
            ..Resources::default()
        })?;
        let account = self.tenant.process_accounted(limits)?;
        let mut charge = charge;
        charge.transfer(&account)?;
        let mailbox = Mailbox {
            slots: storage(mailbox_capacity, || None)?,
            head: 0,
            count: 0,
        };
        let pool = self.pool.for_process(&account)?;
        let process = match heap_records {
            Some(capacity) => module.instantiate_with_heap(&pool, &account, capacity)?,
            None => module.instantiate_in_pool(&pool)?,
        };
        let mut task = ScalarTask::new(process);
        task.enable_effects();
        self.slots[index].actor = Some(Actor {
            ingress: None,
            capability,
            heap_records,
            task,
            active: None,
            mailbox,
            pool,
            account,
            _charge: charge,
        });
        Ok(self.pid(index))
    }

    pub fn send(
        &mut self,
        pid: Pid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
    ) -> Result<(), String> {
        self.enqueue(pid, handler, arguments, max_steps, None)
    }

    pub fn request(
        &mut self,
        pid: Pid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
        timeout: Duration,
    ) -> Result<RequestId, String> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or("request deadline is out of range")?;
        let actor = self.actor(pid)?;
        let index = self
            .requests
            .iter()
            .position(|slot| slot.pending.is_none() && slot.generation != 0)
            .ok_or("request_table_full")?;
        let request = RequestId {
            worker: self.identity,
            slot: index as u32,
            generation: self.requests[index].generation,
        };
        let charge = actor.account.reserve(Resources {
            requests: 1,
            ..Resources::default()
        })?;
        self.enqueue(pid, handler, arguments, max_steps, Some(request))?;
        self.requests[index].pending = Some(PendingRequest {
            target: pid,
            deadline,
            outcome: None,
            completion: None,
            result_taken: false,
            publisher: true,
            _charge: charge,
        });
        Ok(request)
    }

    pub fn send_values(
        &mut self,
        pid: Pid,
        handler: &HandlerId,
        values: &[MessageValue<'_>],
        max_steps: u64,
    ) -> Result<(), String> {
        let message = self.host_message(pid, handler, values, false)?;
        self.enqueue_payload(
            pid,
            handler,
            &message.arguments[..message.count],
            max_steps,
            None,
            &message.lists,
            message.bytes,
        )
    }

    pub fn request_values(
        &mut self,
        pid: Pid,
        handler: &HandlerId,
        values: &[MessageValue<'_>],
        max_steps: u64,
        timeout: Duration,
    ) -> Result<RequestId, String> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or("request deadline is out of range")?;
        let message = self.host_message(pid, handler, values, true)?;
        let index = self
            .requests
            .iter()
            .position(|slot| slot.pending.is_none() && slot.generation != 0)
            .ok_or("request_table_full")?;
        let request = RequestId {
            worker: self.identity,
            slot: index as u32,
            generation: self.requests[index].generation,
        };
        let charge = self.actor(pid)?.account.reserve(Resources {
            requests: 1,
            ..Resources::default()
        })?;
        self.enqueue_payload(
            pid,
            handler,
            &message.arguments[..message.count],
            max_steps,
            Some(request),
            &message.lists,
            message.bytes,
        )?;
        self.requests[index].pending = Some(PendingRequest {
            target: pid,
            deadline,
            outcome: None,
            completion: None,
            result_taken: false,
            publisher: true,
            _charge: charge,
        });
        Ok(request)
    }

    pub(super) fn host_message(
        &self,
        pid: Pid,
        handler: &HandlerId,
        values: &[MessageValue<'_>],
        request: bool,
    ) -> Result<HostMessage, String> {
        let actor = self.actor(pid)?;
        if !Arc::ptr_eq(&actor.task.module().inner, &handler.module.inner)
            || handler.schema().is_completion()
            || handler.schema().reply.is_some() != request
        {
            return Err("host message module or handler mode mismatch".into());
        }
        if actor.mailbox.count == actor.mailbox.slots.len() {
            return Err("mailbox_full".into());
        }
        HostMessage::copy(handler, values, &actor.account)
    }

    pub fn take_reply(&mut self, request: RequestId) -> Result<Option<RequestOutcome>, String> {
        self.expire_requests();
        if self.pending(request)?.result_taken {
            return Err("stale or consumed request ID".into());
        }
        if self.pending(request)?.completion.is_some() {
            return Err("language request results require completion events".into());
        }
        let outcome = self.pending(request)?.outcome.clone();
        if outcome.is_some() {
            let slot = &mut self.requests[request.slot as usize];
            slot.pending
                .as_mut()
                .expect("validated request")
                .result_taken = true;
            retire_request(slot);
        }
        Ok(outcome)
    }

    pub fn cancel_request(&mut self, request: RequestId) -> Result<(), String> {
        self.expire_requests();
        if self.pending(request)?.result_taken {
            return Err("stale or consumed request ID".into());
        }
        if self.pending(request)?.completion.is_some() {
            return Err("language request cancellation requires its owner".into());
        }
        self.pending(request)?;
        self.select_request(request, RequestOutcome::Cancelled);
        Ok(())
    }

    pub(super) fn enqueue(
        &mut self,
        pid: Pid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
        request: Option<RequestId>,
    ) -> Result<(), String> {
        self.enqueue_payload(
            pid,
            handler,
            arguments,
            max_steps,
            request,
            &ListPayload::default(),
            BytePayload::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn enqueue_payload(
        &mut self,
        pid: Pid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
        request: Option<RequestId>,
        lists: &ListPayload,
        bytes: BytePayload,
    ) -> Result<(), String> {
        self.enqueue_payload_kind(
            pid, handler, arguments, max_steps, request, false, lists, bytes,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare_message_payload(
        &mut self,
        pid: Pid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
        request: Option<RequestId>,
        allow_pid: bool,
        require_mailbox_slot: bool,
        lists: &ListPayload,
        bytes: BytePayload,
    ) -> Result<Message, String> {
        self.prepare_message_payload_checked(
            pid,
            handler,
            arguments,
            max_steps,
            request,
            allow_pid,
            require_mailbox_slot,
            lists,
            bytes,
        )
        .map_err(String::from)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare_message_payload_checked(
        &mut self,
        pid: Pid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
        request: Option<RequestId>,
        allow_pid: bool,
        require_mailbox_slot: bool,
        lists: &ListPayload,
        mut bytes: BytePayload,
    ) -> Result<Message, crate::VmError> {
        let actor = self.actor_mut(pid).map_err(|_| crate::VmError::StalePid)?;
        if !std::sync::Arc::ptr_eq(&actor.task.module().inner, &handler.module.inner) {
            return Err(crate::VmError::Other(
                "handler ID belongs to a different module",
            ));
        }
        let schema = handler.schema();
        if schema.is_completion() {
            return Err(crate::VmError::Other(
                "completion events cannot be sent directly",
            ));
        }
        if schema.reply.is_some() != request.is_some() {
            return Err(crate::VmError::Other(
                "send requires a one-way handler; request requires a reply handler",
            ));
        }
        crate::message_values::validate_message_payload(
            &schema.parameters,
            arguments,
            false,
            allow_pid,
            lists,
            &bytes,
        )
        .map_err(|_| {
            crate::VmError::InvalidArguments("handler argument count or scalar type mismatch")
        })?;
        if require_mailbox_slot && actor.mailbox.count == actor.mailbox.slots.len() {
            return Err(crate::VmError::MailboxFull);
        }
        bytes.transfer_checked(&actor.account)?;
        let charge = actor.account.reserve_checked(Resources {
            messages: 1,
            bytes: std::mem::size_of::<Message>() as u64,
            ..Resources::default()
        })?;
        let mut owned_arguments = [0; MAX_ARGUMENTS];
        owned_arguments[..arguments.len()].copy_from_slice(arguments);
        Ok(Message {
            handler: handler.clone(),
            arguments: owned_arguments,
            count: arguments.len(),
            max_steps,
            request,
            system: false,
            external: None,
            lists: lists.clone(),
            bytes,
            _charge: charge,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn enqueue_payload_kind(
        &mut self,
        pid: Pid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
        request: Option<RequestId>,
        allow_pid: bool,
        lists: &ListPayload,
        bytes: BytePayload,
    ) -> Result<(), String> {
        let message = self.prepare_message_payload(
            pid, handler, arguments, max_steps, request, allow_pid, true, lists, bytes,
        )?;
        let actor = self.actor_mut(pid)?;
        let tail = (actor.mailbox.head + actor.mailbox.count) % actor.mailbox.slots.len();
        actor.mailbox.slots[tail] = Some(message);
        actor.mailbox.count += 1;
        Ok(())
    }
}
