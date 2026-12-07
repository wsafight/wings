use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::{
    CancellationToken, CapabilityGrant, HostcallContext, HostcallError, HostcallResponse,
    MAX_HOSTCALL_PAYLOAD_BYTES, Reservation, ResourceAccount, Resources,
};

pub const DEFAULT_ASYNC_DRIVER_WORKERS: usize = 2;
pub const DEFAULT_ASYNC_DRIVER_MAX_INFLIGHT: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AsyncDriverConfig {
    pub workers: usize,
    pub max_inflight: usize,
}

impl Default for AsyncDriverConfig {
    fn default() -> Self {
        Self {
            workers: DEFAULT_ASYNC_DRIVER_WORKERS,
            max_inflight: DEFAULT_ASYNC_DRIVER_MAX_INFLIGHT,
        }
    }
}

/// A controlled native I/O capability executed on the dedicated asynchronous
/// driver pool, never on an actor worker thread and never pinning a managed
/// coroutine stack.
pub trait AsyncHostCapability: Send + Sync {
    fn name(&self) -> &str;
    fn execute(
        &self,
        context: &HostcallContext<'_>,
        payload: &[u8],
    ) -> Result<HostcallResponse, HostcallError>;
}

pub(crate) type AsyncCompletion = Box<dyn FnOnce(u64, u32, Option<HostcallResponse>) + Send>;

struct PendingJob {
    request_id: u64,
    handler: Arc<dyn AsyncHostCapability>,
    account: ResourceAccount,
    cancellation: CancellationToken,
    deadline: Instant,
    max_response_bytes: usize,
    payload: Vec<u8>,
    _payload_charge: Reservation,
    on_complete: AsyncCompletion,
}

struct QueueState {
    jobs: VecDeque<PendingJob>,
    inflight: usize,
    closed: bool,
    started: bool,
}

struct DriverInner {
    config: AsyncDriverConfig,
    capabilities: RwLock<BTreeMap<String, Arc<dyn AsyncHostCapability>>>,
    queue: Mutex<QueueState>,
    wake: Condvar,
    threads: Mutex<Vec<JoinHandle<()>>>,
    next_id: AtomicU64,
    closed: AtomicBool,
}

#[derive(Clone)]
pub(crate) struct AsyncDriver {
    inner: Arc<DriverInner>,
}

impl AsyncDriver {
    pub(crate) fn new(config: AsyncDriverConfig) -> Self {
        let workers = config.workers.clamp(1, 16);
        let max_inflight = config.max_inflight.clamp(1, 65536);
        Self {
            inner: Arc::new(DriverInner {
                config: AsyncDriverConfig {
                    workers,
                    max_inflight,
                },
                capabilities: RwLock::new(BTreeMap::new()),
                queue: crate::native_sync::mutex(QueueState {
                    jobs: VecDeque::new(),
                    inflight: 0,
                    closed: false,
                    started: false,
                }),
                wake: Condvar::new(),
                threads: crate::native_sync::mutex(Vec::new()),
                next_id: AtomicU64::new(1),
                closed: AtomicBool::new(false),
            }),
        }
    }

    pub(crate) fn register(&self, capability: Arc<dyn AsyncHostCapability>) {
        if let Ok(mut guard) = self.inner.capabilities.write() {
            guard.insert(capability.name().to_string(), capability);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn submit(
        &self,
        grant: &CapabilityGrant,
        account: &ResourceAccount,
        cancellation: &CancellationToken,
        timeout: Duration,
        capability: &str,
        payload: &[u8],
        on_complete: AsyncCompletion,
    ) -> Result<u64, HostcallError> {
        if self.inner.closed.load(Ordering::Acquire) || cancellation.is_cancelled() {
            return Err(HostcallError::Cancelled);
        }
        if payload.len() > MAX_HOSTCALL_PAYLOAD_BYTES {
            return Err(HostcallError::PayloadTooLarge);
        }
        if !grant.allows(capability) {
            return Err(HostcallError::Unauthorized(capability.to_string()));
        }
        let handler = self
            .inner
            .capabilities
            .read()
            .ok()
            .and_then(|guard| guard.get(capability).cloned())
            .ok_or_else(|| HostcallError::UnknownCapability(capability.to_string()))?;
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(HostcallError::Timeout)?;

        let payload_charge = account
            .reserve(Resources {
                bytes: (payload.len() + std::mem::size_of::<PendingJob>()) as u64,
                ..Resources::default()
            })
            .map_err(HostcallError::ResourceExhausted)?;
        let mut owned_payload = Vec::new();
        owned_payload
            .try_reserve_exact(payload.len())
            .map_err(|e| HostcallError::ResourceExhausted(e.to_string()))?;
        owned_payload.extend_from_slice(payload);

        let request_id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let should_spawn;
        {
            let mut state = self
                .inner
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.closed {
                return Err(HostcallError::Cancelled);
            }
            if state.inflight >= self.inner.config.max_inflight {
                return Err(HostcallError::ResourceExhausted(
                    "async I/O driver inflight limit reached".into(),
                ));
            }
            state.inflight += 1;
            state.jobs.push_back(PendingJob {
                request_id,
                handler,
                account: account.clone(),
                cancellation: cancellation.clone(),
                deadline,
                max_response_bytes: grant.max_response_bytes(),
                payload: owned_payload,
                _payload_charge: payload_charge,
                on_complete,
            });
            should_spawn = !state.started;
            if should_spawn {
                state.started = true;
            }
            self.inner.wake.notify_one();
        }
        if should_spawn {
            self.spawn_workers();
        }
        Ok(request_id)
    }

    fn spawn_workers(&self) {
        let mut threads = self
            .inner
            .threads
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !threads.is_empty() || self.inner.closed.load(Ordering::Acquire) {
            return;
        }
        for idx in 0..self.inner.config.workers {
            let inner = Arc::clone(&self.inner);
            if let Ok(handle) = std::thread::Builder::new()
                .name(format!("wings-io-driver-{idx}"))
                .spawn(move || driver_worker_loop(inner))
            {
                threads.push(handle);
            }
        }
    }

    pub(crate) fn shutdown(&self) {
        if self.inner.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let dropped_jobs = {
            let mut state = self
                .inner
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.closed = true;
            let jobs: Vec<_> = state.jobs.drain(..).collect();
            state.inflight = state.inflight.saturating_sub(jobs.len());
            self.inner.wake.notify_all();
            jobs
        };
        drop(dropped_jobs);
        let handles: Vec<_> = {
            let mut threads = self
                .inner
                .threads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            threads.drain(..).collect()
        };
        for handle in handles {
            let _ = handle.join();
        }
    }
}

fn driver_worker_loop(inner: Arc<DriverInner>) {
    loop {
        let job = {
            let mut state = inner
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if let Some(job) = state.jobs.pop_front() {
                    break Some(job);
                }
                if state.closed {
                    break None;
                }
                state = inner
                    .wake
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };
        let Some(job) = job else {
            return;
        };
        let PendingJob {
            request_id,
            handler,
            account,
            cancellation,
            deadline,
            max_response_bytes,
            payload,
            _payload_charge,
            on_complete,
        } = job;

        let ctx = HostcallContext {
            account: &account,
            cancellation: &cancellation,
            deadline,
            max_response_bytes,
        };
        let outcome = match ctx.check_control() {
            Ok(()) => handler.execute(&ctx, &payload),
            Err(err) => Err(err),
        };
        drop(_payload_charge);
        drop(payload);

        let (status, response) = match outcome {
            Ok(resp) if resp.as_slice().len() <= max_response_bytes => {
                (wings_abi::STATUS_OK, Some(resp))
            }
            Ok(_) => (wings_abi::STATUS_HOSTCALL_REJECTED, None),
            Err(HostcallError::Cancelled) => (wings_abi::STATUS_CANCELLED, None),
            Err(HostcallError::ResourceExhausted(_)) => (wings_abi::STATUS_HEAP_EXHAUSTED, None),
            Err(_) => (wings_abi::STATUS_HOSTCALL_REJECTED, None),
        };
        on_complete(request_id, status, response);

        let mut state = inner
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.inflight = state.inflight.saturating_sub(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    struct SlowReverseCapability {
        delay: Duration,
    }

    impl AsyncHostCapability for SlowReverseCapability {
        fn name(&self) -> &str {
            "io.reverse"
        }

        fn execute(
            &self,
            context: &HostcallContext<'_>,
            payload: &[u8],
        ) -> Result<HostcallResponse, HostcallError> {
            std::thread::sleep(self.delay);
            context.check_control()?;
            let mut out = payload.to_vec();
            out.reverse();
            context.respond(&out)
        }
    }

    #[test]
    fn async_driver_executes_off_worker_and_refunds_account_on_completion() {
        let limits = Resources {
            bytes: 2 << 20,
            processes: 4,
            ..Resources::default()
        };
        let vm = ResourceAccount::vm(limits);
        let tenant = vm.tenant_accounted(limits).unwrap();
        let process = tenant.process_accounted(limits).unwrap();
        let baseline = vm.used();

        let driver = AsyncDriver::new(AsyncDriverConfig {
            workers: 1,
            max_inflight: 4,
        });
        driver.register(Arc::new(SlowReverseCapability {
            delay: Duration::from_millis(15),
        }));

        let grant = CapabilityGrant::new(["io.reverse"]);
        let cancel = CancellationToken::default();
        let (tx, rx) = mpsc::channel();
        let caller_thread = std::thread::current().id();
        let req_id = driver
            .submit(
                &grant,
                &process,
                &cancel,
                Duration::from_secs(2),
                "io.reverse",
                b"wings-io",
                Box::new(move |id, status, resp| {
                    let worker_thread = std::thread::current().id();
                    let body = resp.map(|r| r.as_slice().to_vec()).unwrap_or_default();
                    let _ = tx.send((id, status, body, worker_thread));
                }),
            )
            .unwrap();
        let (done_id, status, body, worker_thread) =
            rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(done_id, req_id);
        assert_eq!(status, wings_abi::STATUS_OK);
        assert_eq!(body, b"oi-sgniw");
        assert_ne!(worker_thread, caller_thread);

        driver.shutdown();
        assert_eq!(vm.used(), baseline);
    }

    #[test]
    fn async_driver_enforces_capability_grant_and_cancellation() {
        let limits = Resources {
            bytes: 1 << 20,
            processes: 4,
            ..Resources::default()
        };
        let vm = ResourceAccount::vm(limits);
        let tenant = vm.tenant_accounted(limits).unwrap();
        let process = tenant.process_accounted(limits).unwrap();
        let baseline = vm.used();

        let driver = AsyncDriver::new(AsyncDriverConfig::default());
        driver.register(Arc::new(SlowReverseCapability {
            delay: Duration::ZERO,
        }));

        let empty_grant = CapabilityGrant::default();
        let cancel = CancellationToken::default();
        let err = driver
            .submit(
                &empty_grant,
                &process,
                &cancel,
                Duration::from_secs(1),
                "io.reverse",
                b"x",
                Box::new(|_, _, _| {}),
            )
            .unwrap_err();
        assert!(matches!(err, HostcallError::Unauthorized(_)));

        cancel.cancel();
        let grant = CapabilityGrant::new(["io.reverse"]);
        let err = driver
            .submit(
                &grant,
                &process,
                &cancel,
                Duration::from_secs(1),
                "io.reverse",
                b"x",
                Box::new(|_, _, _| {}),
            )
            .unwrap_err();
        assert_eq!(err, HostcallError::Cancelled);

        driver.shutdown();
        assert_eq!(vm.used(), baseline);
    }
}
