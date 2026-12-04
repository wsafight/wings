use std::fmt;

use crate::ResourceLevel;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmError {
    ResourceExhausted(ResourceLevel),
    MailboxFull,
    RequestTableFull,
    IngressFull,
    IngressClosed,
    SchedulerClosed,
    SchedulerDraining,
    WorkerIndexOutOfRange,
    StackPoolExhausted,
    StackPoolUnbound,
    ProcessFailed,
    HeapCapacityExhausted,
    StalePid,
    ForeignPid,
    UnknownHandler,
    InvalidHandler,
    InvalidCapability,
    InvalidArguments(&'static str),
    RequestTimedOut,
    RequestCancelled,
    RequestAlreadyConsumed,
    ManagedHandlerFailed,
    Other(&'static str),
}

impl VmError {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ResourceExhausted(ResourceLevel::Vm) => "resource_exhausted at Vm account",
            Self::ResourceExhausted(ResourceLevel::Tenant) => {
                "resource_exhausted at Tenant account"
            }
            Self::ResourceExhausted(ResourceLevel::Process) => {
                "resource_exhausted at Process account"
            }
            Self::MailboxFull => "mailbox_full",
            Self::RequestTableFull => "request_table_full",
            Self::IngressFull => "ingress_full",
            Self::IngressClosed => "ingress_closed",
            Self::SchedulerClosed => "scheduler is closed",
            Self::SchedulerDraining => "scheduler is draining",
            Self::WorkerIndexOutOfRange => "scheduler worker index out of range",
            Self::StackPoolExhausted => "execution stack pool exhausted",
            Self::StackPoolUnbound => "accounted stack pool must be bound to a process",
            Self::ProcessFailed => "scalar process has failed and must be restarted",
            Self::HeapCapacityExhausted => "record heap capacity exhausted",
            Self::StalePid => "stale scheduler Pid",
            Self::ForeignPid => "Pid belongs to another scheduler",
            Self::UnknownHandler => "unknown handler",
            Self::InvalidHandler => "invalid handler",
            Self::InvalidCapability => "invalid capability",
            Self::InvalidArguments(msg) => msg,
            Self::RequestTimedOut => "request timed out",
            Self::RequestCancelled => "request cancelled",
            Self::RequestAlreadyConsumed => "ingress request result has already been consumed",
            Self::ManagedHandlerFailed => "managed actor handler failed",
            Self::Other(msg) => msg,
        }
    }
}

impl fmt::Display for VmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::error::Error for VmError {}

impl From<VmError> for String {
    fn from(err: VmError) -> Self {
        Self::from(err.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vm_error_variants_have_stable_messages_and_conversions() {
        let cases = [
            (
                VmError::ResourceExhausted(ResourceLevel::Vm),
                "resource_exhausted at Vm account",
            ),
            (
                VmError::ResourceExhausted(ResourceLevel::Tenant),
                "resource_exhausted at Tenant account",
            ),
            (
                VmError::ResourceExhausted(ResourceLevel::Process),
                "resource_exhausted at Process account",
            ),
            (VmError::MailboxFull, "mailbox_full"),
            (VmError::RequestTableFull, "request_table_full"),
            (VmError::IngressFull, "ingress_full"),
            (VmError::IngressClosed, "ingress_closed"),
            (VmError::SchedulerClosed, "scheduler is closed"),
            (VmError::SchedulerDraining, "scheduler is draining"),
            (
                VmError::WorkerIndexOutOfRange,
                "scheduler worker index out of range",
            ),
            (
                VmError::StackPoolExhausted,
                "execution stack pool exhausted",
            ),
            (
                VmError::StackPoolUnbound,
                "accounted stack pool must be bound to a process",
            ),
            (
                VmError::ProcessFailed,
                "scalar process has failed and must be restarted",
            ),
            (
                VmError::HeapCapacityExhausted,
                "record heap capacity exhausted",
            ),
            (VmError::StalePid, "stale scheduler Pid"),
            (VmError::ForeignPid, "Pid belongs to another scheduler"),
            (VmError::UnknownHandler, "unknown handler"),
            (VmError::InvalidHandler, "invalid handler"),
            (VmError::InvalidCapability, "invalid capability"),
            (VmError::InvalidArguments("bad arg"), "bad arg"),
            (VmError::RequestTimedOut, "request timed out"),
            (VmError::RequestCancelled, "request cancelled"),
            (
                VmError::ManagedHandlerFailed,
                "managed actor handler failed",
            ),
            (VmError::Other("custom"), "custom"),
        ];

        for (err, expected) in cases {
            assert_eq!(err.as_str(), expected);
            assert_eq!(err.to_string(), expected);
            let as_string: String = err.into();
            assert_eq!(as_string, expected);
            let dyn_err: &dyn std::error::Error = &err;
            assert_eq!(dyn_err.to_string(), expected);
        }
    }
}
