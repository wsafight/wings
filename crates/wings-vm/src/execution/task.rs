use super::*;

impl ScalarTask {
    pub fn new(process: ScalarProcess) -> Self {
        Self {
            invocation: None,
            process,
            last: None,
            effects_enabled: false,
        }
    }

    pub(crate) fn enable_effects(&mut self) {
        self.effects_enabled = true;
    }

    pub(crate) fn take_effect(&mut self) -> Option<ProcessEffect> {
        self.invocation
            .as_mut()
            .and_then(|active| active.effect.take())
            .map(|effect| *effect)
    }

    pub(crate) fn acknowledge_effect(&mut self, status: u32, value: i64) {
        self.invocation
            .as_mut()
            .expect("active effect invocation")
            .acknowledgement = Some((status, value, None));
    }

    pub(crate) fn acknowledge_effect_bytes(&mut self, status: u32, bytes: Box<[u8]>) {
        self.invocation
            .as_mut()
            .expect("active effect invocation")
            .acknowledgement = Some((status, 0, Some(bytes)));
    }

    pub fn module(&self) -> &ScalarModule {
        self.process.module()
    }

    pub fn is_active(&self) -> bool {
        self.invocation.is_some()
    }

    pub fn snapshot(&self) -> Option<ExecutionSnapshot> {
        self.invocation
            .as_ref()
            .map(|active| active.snapshot)
            .or(self.last)
    }

    pub fn heap_stats(&self) -> Option<HeapStats> {
        match self.invocation.as_ref() {
            Some(active) => active.snapshot.heap,
            None => self.process.heap_stats(),
        }
    }

    pub(crate) fn committed_state(&self) -> i64 {
        self.process.state
    }

    pub(crate) fn byte_state_snapshot(&self) -> Option<crate::ByteStateSnapshot> {
        if self.process.module.manifest().state != wings_abi::ValueType::BytesRef {
            return None;
        }
        self.process.heap.as_deref()?.byte_state_snapshot()
    }

    pub fn start(
        &mut self,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
        cancellation: &CancellationToken,
        preemption: &PreemptionToken,
        pool: &StackPool,
    ) -> Result<(), String> {
        self.start_kind(
            handler,
            arguments,
            max_steps,
            || (cancellation.clone(), preemption.clone()),
            pool,
            false,
            &ListPayload::default(),
            &mut BytePayload::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_kind(
        &mut self,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
        controls: impl FnOnce() -> (CancellationToken, PreemptionToken),
        pool: &StackPool,
        system: bool,
        lists: &ListPayload,
        bytes: &mut BytePayload,
    ) -> Result<(), String> {
        if self.is_active() {
            return Err("scalar task already has an active invocation".into());
        }
        let handler = self.process.validate_handler_payload_internal(
            handler,
            arguments,
            system,
            self.effects_enabled,
            lists,
            bytes,
        )?;
        self.invocation = Some(Invocation::new(
            &mut self.process,
            handler,
            arguments,
            false,
            max_steps,
            controls,
            pool,
            self.effects_enabled,
            lists,
            bytes,
        )?);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_scheduled(
        &mut self,
        handler_index: usize,
        arguments: &[i64],
        max_steps: u64,
        controls: impl FnOnce() -> (CancellationToken, PreemptionToken),
        pool: &StackPool,
        lists: &ListPayload,
        bytes: &mut BytePayload,
    ) -> Result<(), String> {
        if self.is_active() {
            return Err("scalar task already has an active invocation".into());
        }
        if self.process.failed {
            return Err(crate::VmError::ProcessFailed.into());
        }
        if handler_index >= self.process.module.inner.entries.len() {
            return Err("handler belongs to a different module".into());
        }
        self.invocation = Some(Invocation::new(
            &mut self.process,
            handler_index,
            arguments,
            true,
            max_steps,
            controls,
            pool,
            self.effects_enabled,
            lists,
            bytes,
        )?);
        Ok(())
    }

    pub fn resume(&mut self, max_slice_steps: u64) -> Result<ExecutionStatus, String> {
        resume_invocation(
            &mut self.process,
            &mut self.invocation,
            &mut self.last,
            max_slice_steps,
            None,
        )
    }

    pub(crate) fn resume_with_fibers(
        &mut self,
        max_slice_steps: u64,
        fibers: &mut WorkerFibers,
    ) -> Result<ExecutionStatus, String> {
        resume_invocation(
            &mut self.process,
            &mut self.invocation,
            &mut self.last,
            max_slice_steps,
            Some(fibers),
        )
    }

    pub fn into_process(mut self) -> ScalarProcess {
        if self.invocation.is_some() {
            self.process.failed = true;
            self.invocation.take();
        }
        self.process
    }
}
