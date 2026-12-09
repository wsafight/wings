use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::{CancellationToken, Reservation, ResourceAccount, Resources};

pub const MAX_HOSTCALL_PAYLOAD_BYTES: usize = 65536;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostcallError {
    Unauthorized(String),
    UnknownCapability(String),
    Cancelled,
    Timeout,
    PayloadTooLarge,
    ResourceExhausted(String),
    ExecutionFailed(String),
}

impl std::fmt::Display for HostcallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized(cap) => write!(f, "hostcall capability not granted: {cap}"),
            Self::UnknownCapability(cap) => write!(f, "unknown hostcall capability: {cap}"),
            Self::Cancelled => write!(f, "hostcall cancelled"),
            Self::Timeout => write!(f, "hostcall timed out"),
            Self::PayloadTooLarge => write!(f, "hostcall payload exceeds 65536 bytes"),
            Self::ResourceExhausted(msg) => write!(f, "hostcall resource exhausted: {msg}"),
            Self::ExecutionFailed(msg) => write!(f, "hostcall failed: {msg}"),
        }
    }
}

impl std::error::Error for HostcallError {}

#[derive(Clone, Debug)]
pub struct CapabilityGrant {
    allowed: BTreeSet<String>,
    max_response_bytes: usize,
}

impl Default for CapabilityGrant {
    fn default() -> Self {
        Self::new(std::iter::empty::<&str>())
    }
}

impl CapabilityGrant {
    pub fn new(capabilities: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            allowed: capabilities.into_iter().map(Into::into).collect(),
            max_response_bytes: MAX_HOSTCALL_PAYLOAD_BYTES,
        }
    }

    pub fn allow(mut self, capability: impl Into<String>) -> Self {
        self.allowed.insert(capability.into());
        self
    }

    pub fn with_max_response_bytes(mut self, bytes: usize) -> Self {
        self.max_response_bytes = bytes.min(MAX_HOSTCALL_PAYLOAD_BYTES);
        self
    }

    pub fn allows(&self, capability: &str) -> bool {
        self.allowed.contains(capability)
    }

    pub fn max_response_bytes(&self) -> usize {
        self.max_response_bytes
    }
}

pub struct HostcallResponse {
    data: Vec<u8>,
    _charge: Reservation,
}

impl HostcallResponse {
    pub fn from_bytes(
        account: &ResourceAccount,
        max_bytes: usize,
        bytes: &[u8],
    ) -> Result<Self, HostcallError> {
        if bytes.len() > max_bytes || bytes.len() > MAX_HOSTCALL_PAYLOAD_BYTES {
            return Err(HostcallError::PayloadTooLarge);
        }
        let charge = account
            .reserve(Resources {
                bytes: bytes.len() as u64,
                ..Resources::default()
            })
            .map_err(HostcallError::ResourceExhausted)?;
        let mut data = Vec::new();
        data.try_reserve_exact(bytes.len())
            .map_err(|e| HostcallError::ResourceExhausted(e.to_string()))?;
        data.extend_from_slice(bytes);
        Ok(Self {
            data,
            _charge: charge,
        })
    }

    /// Takes ownership of an already-built response buffer instead of
    /// copying it. The charge covers the buffer's full capacity, since that
    /// is what stays allocated until the response is dropped.
    pub fn from_vec(
        account: &ResourceAccount,
        max_bytes: usize,
        data: Vec<u8>,
    ) -> Result<Self, HostcallError> {
        if data.len() > max_bytes || data.len() > MAX_HOSTCALL_PAYLOAD_BYTES {
            return Err(HostcallError::PayloadTooLarge);
        }
        let charge = account
            .reserve(Resources {
                bytes: data.capacity() as u64,
                ..Resources::default()
            })
            .map_err(HostcallError::ResourceExhausted)?;
        Ok(Self {
            data,
            _charge: charge,
        })
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.data
    }

    pub fn charged_bytes(&self) -> u64 {
        self._charge.amount().bytes
    }
}

pub struct HostcallContext<'a> {
    pub account: &'a ResourceAccount,
    pub cancellation: &'a CancellationToken,
    pub deadline: Instant,
    pub max_response_bytes: usize,
}

impl<'a> HostcallContext<'a> {
    pub fn check_control(&self) -> Result<(), HostcallError> {
        if self.cancellation.is_cancelled() {
            return Err(HostcallError::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(HostcallError::Timeout);
        }
        Ok(())
    }

    pub fn respond(&self, bytes: &[u8]) -> Result<HostcallResponse, HostcallError> {
        self.check_control()?;
        HostcallResponse::from_bytes(self.account, self.max_response_bytes, bytes)
    }

    /// Like `respond`, but moves `bytes` into the response without copying.
    pub fn respond_owned(&self, bytes: Vec<u8>) -> Result<HostcallResponse, HostcallError> {
        self.check_control()?;
        HostcallResponse::from_vec(self.account, self.max_response_bytes, bytes)
    }
}

/// A trusted, bounded, nonblocking callback. The scheduler invokes it inline
/// on an actor worker, outside the scheduler lock. Implementations must not
/// wait for I/O, another actor, or a contended host service. Check
/// [`HostcallContext::check_control`] during any multi-step work; deadlines and
/// cancellation cannot interrupt a native callback or undo host side effects.
pub trait HostCapability: Send + Sync {
    fn name(&self) -> &str;
    fn invoke(
        &self,
        context: &HostcallContext<'_>,
        payload: &[u8],
    ) -> Result<HostcallResponse, HostcallError>;
}

#[derive(Clone, Default)]
pub struct HostCapabilityRegistry {
    capabilities: Arc<RwLock<BTreeMap<String, Arc<dyn HostCapability>>>>,
}

impl HostCapabilityRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_builtins() -> Self {
        let registry = Self::new();
        registry.register(Arc::new(ClockCapability));
        registry
    }

    pub fn register(&self, capability: Arc<dyn HostCapability>) {
        if let Ok(mut guard) = self.capabilities.write() {
            guard.insert(capability.name().to_string(), capability);
        }
    }

    pub fn call(
        &self,
        grant: &CapabilityGrant,
        account: &ResourceAccount,
        cancellation: &CancellationToken,
        timeout: Duration,
        capability: &str,
        payload: &[u8],
    ) -> Result<HostcallResponse, HostcallError> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(HostcallError::Timeout)?;
        let context = HostcallContext {
            account,
            cancellation,
            deadline,
            max_response_bytes: grant.max_response_bytes(),
        };
        context.check_control()?;
        if payload.len() > MAX_HOSTCALL_PAYLOAD_BYTES {
            return Err(HostcallError::PayloadTooLarge);
        }
        if !grant.allows(capability) {
            return Err(HostcallError::Unauthorized(capability.to_string()));
        }
        let handler = self
            .capabilities
            .read()
            .ok()
            .and_then(|guard| guard.get(capability).cloned())
            .ok_or_else(|| HostcallError::UnknownCapability(capability.to_string()))?;
        context.check_control()?;
        let response = handler.invoke(&context, payload);
        context.check_control()?;
        let response = response?;
        if response.as_slice().len() > context.max_response_bytes {
            return Err(HostcallError::PayloadTooLarge);
        }
        Ok(response)
    }
}

/// Built-in read-only wall-clock capability returning big-endian `u64` UNIX
/// epoch milliseconds.
pub struct ClockCapability;

impl HostCapability for ClockCapability {
    fn name(&self) -> &str {
        "clock.now_ms"
    }

    fn invoke(
        &self,
        context: &HostcallContext<'_>,
        _payload: &[u8],
    ) -> Result<HostcallResponse, HostcallError> {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0u64, |d| d.as_millis().min(u64::MAX as u128) as u64);
        context.respond(&now_ms.to_be_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EchoCapability;

    impl HostCapability for EchoCapability {
        fn name(&self) -> &str {
            "test.echo"
        }

        fn invoke(
            &self,
            context: &HostcallContext<'_>,
            payload: &[u8],
        ) -> Result<HostcallResponse, HostcallError> {
            context.respond(payload)
        }
    }

    fn test_accounts(bytes: u64) -> (ResourceAccount, ResourceAccount, ResourceAccount) {
        let limit = Resources {
            bytes,
            processes: 4,
            messages: 4,
            requests: 4,
        };
        let vm = ResourceAccount::vm(limit);
        let tenant = vm.tenant(limit).unwrap();
        let process = tenant.process(limit).unwrap();
        (vm, tenant, process)
    }

    #[test]
    fn owned_response_charges_capacity_without_copying_and_enforces_limits() {
        let (vm, _, process) = test_accounts(256);
        let mut data = Vec::with_capacity(64);
        data.extend_from_slice(b"abc");
        let ptr = data.as_ptr();
        let capacity = data.capacity() as u64;
        let response = HostcallResponse::from_vec(&process, 16, data).unwrap();
        assert_eq!(response.as_slice(), b"abc");
        assert_eq!(
            response.as_slice().as_ptr(),
            ptr,
            "owned response must not copy"
        );
        assert_eq!(response.charged_bytes(), capacity);
        assert_eq!(vm.used().bytes, capacity);
        drop(response);
        assert_eq!(vm.used(), Resources::default());

        assert_eq!(
            HostcallResponse::from_vec(&process, 2, b"abc".to_vec()).err(),
            Some(HostcallError::PayloadTooLarge)
        );
        assert!(matches!(
            HostcallResponse::from_vec(&process, 16, Vec::with_capacity(512)),
            Err(HostcallError::ResourceExhausted(_))
        ));
        assert_eq!(vm.used(), Resources::default());
    }

    #[test]
    fn expired_hostcall_is_not_dispatched_and_cancellation_supersedes_callback_errors() {
        struct CancelCapability(std::sync::atomic::AtomicBool);

        impl HostCapability for CancelCapability {
            fn name(&self) -> &str {
                "test.cancel"
            }

            fn invoke(
                &self,
                context: &HostcallContext<'_>,
                _payload: &[u8],
            ) -> Result<HostcallResponse, HostcallError> {
                self.0.store(true, std::sync::atomic::Ordering::Relaxed);
                context.cancellation.cancel();
                Err(HostcallError::ExecutionFailed("callback error".into()))
            }
        }

        let (_, _, process) = test_accounts(256);
        let registry = HostCapabilityRegistry::new();
        let callback = Arc::new(CancelCapability(false.into()));
        registry.register(callback.clone());
        let grant = CapabilityGrant::new(["test.cancel"]);
        let cancel = CancellationToken::default();
        let call = |timeout| registry.call(&grant, &process, &cancel, timeout, "test.cancel", &[]);
        assert_eq!(call(Duration::ZERO).err(), Some(HostcallError::Timeout));
        assert!(!callback.0.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(
            call(Duration::from_secs(1)).err(),
            Some(HostcallError::Cancelled)
        );
        assert!(callback.0.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn enforces_capability_grants_cancellation_and_three_level_accounting() {
        let (vm, _tenant, process) = test_accounts(256);
        let registry = HostCapabilityRegistry::with_builtins();
        registry.register(Arc::new(EchoCapability));
        let grant =
            CapabilityGrant::new(["clock.now_ms", "test.echo"]).with_max_response_bytes(128);
        let cancel = CancellationToken::default();

        // Unauthorized capability rejected without charging.
        assert_eq!(
            registry
                .call(
                    &CapabilityGrant::new(["clock.now_ms"]),
                    &process,
                    &cancel,
                    Duration::from_secs(1),
                    "test.echo",
                    b"hi",
                )
                .err(),
            Some(HostcallError::Unauthorized("test.echo".into()))
        );
        assert_eq!(vm.used(), Resources::default());

        // Clock capability succeeds and charges 8 bytes until dropped.
        let now = registry
            .call(
                &grant,
                &process,
                &cancel,
                Duration::from_secs(1),
                "clock.now_ms",
                &[],
            )
            .unwrap();
        assert_eq!(now.as_slice().len(), 8);
        assert_eq!(vm.used().bytes, 8);
        drop(now);
        assert_eq!(vm.used(), Resources::default());

        // Response exceeding grant max_response_bytes is rejected cleanly.
        assert_eq!(
            registry
                .call(
                    &grant,
                    &process,
                    &cancel,
                    Duration::from_secs(1),
                    "test.echo",
                    &[1u8; 200],
                )
                .err(),
            Some(HostcallError::PayloadTooLarge)
        );

        // Cancelled token short-circuits before dispatch.
        cancel.cancel();
        assert_eq!(
            registry
                .call(
                    &grant,
                    &process,
                    &cancel,
                    Duration::from_secs(1),
                    "clock.now_ms",
                    &[],
                )
                .err(),
            Some(HostcallError::Cancelled)
        );
        assert_eq!(vm.used(), Resources::default());
    }
}
