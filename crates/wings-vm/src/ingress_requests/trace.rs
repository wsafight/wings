use super::*;

impl ReplyTable {
    #[inline]
    pub(crate) fn request_trace_enabled(&self) -> bool {
        self.request_trace.is_some()
    }

    pub(crate) fn enable_request_trace(&self) {
        if let Some(trace) = &self.request_trace {
            trace.enable();
        }
    }

    pub(crate) fn request_trace_snapshot(&self) -> Option<crate::RequestTraceSnapshot> {
        self.request_trace.as_ref().map(|trace| trace.snapshot())
    }

    pub(crate) fn trace_request_phase(
        &self,
        request: &IngressRequest,
        phase: u8,
        worker: Option<usize>,
        detail: u64,
    ) {
        self.trace_request(request, phase, worker, detail);
    }

    pub(crate) fn select_request_trace(&self, request: &IngressRequest, arguments: &[i64]) {
        let Some(trace) = &self.request_trace else {
            return;
        };
        let Some(label) = trace.label(arguments) else {
            return;
        };
        trace.select(label, request.slot, request.generation);
    }

    #[inline]
    pub(crate) fn record_trace(
        &self,
        slot: u16,
        generation: u32,
        phase: u8,
        worker: Option<usize>,
        detail: u64,
    ) {
        if let Some(trace) = &self.request_trace {
            trace.record(slot as usize, generation, phase, worker, detail);
        }
    }

    #[inline]
    pub(crate) fn trace_request(
        &self,
        request: &IngressRequest,
        phase: u8,
        worker: Option<usize>,
        detail: u64,
    ) {
        self.record_trace(
            request.slot as u16,
            request.generation,
            phase,
            worker,
            detail,
        );
    }
}
