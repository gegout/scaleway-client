//! Application errors. One stable, machine-readable shape shared by the CLI
//! and the local MCP server (CLI-03, MCP-01).

use scwc_domain::{FailureClass, ResourceRef};
use serde::{Deserialize, Serialize};

/// Stable error kinds. Each maps to one documented exit code (CLI-04, OD-8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// Anything not covered below.
    Failure,
    /// Usage or configuration error.
    Usage,
    /// A required capability is not supported by the installed upstream.
    CapabilityUnsupported,
    /// Authentication or permission error.
    AuthPermission,
    /// Capacity exhausted on every hardware candidate.
    CapacityExhausted,
    /// Refused by policy or budget.
    PolicyRefused,
    /// Cleanup incomplete: resources may still bill.
    CleanupIncomplete,
    /// Ambiguous ownership: operator action needed.
    AmbiguousOwnership,
    /// Another process holds the lock or lease.
    Busy,
    /// Interrupted by a signal or cancelled.
    Interrupted,
}

impl ErrorKind {
    pub const ALL: [ErrorKind; 10] = [
        Self::Failure,
        Self::Usage,
        Self::CapabilityUnsupported,
        Self::AuthPermission,
        Self::CapacityExhausted,
        Self::PolicyRefused,
        Self::CleanupIncomplete,
        Self::AmbiguousOwnership,
        Self::Busy,
        Self::Interrupted,
    ];

    /// Exit code numbers chosen under OD-8. Documented in the README and
    /// `docs/lifecycle.md`. Success is 0.
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Failure => 1,
            Self::Usage => 2,
            Self::CapabilityUnsupported => 3,
            Self::AuthPermission => 4,
            Self::CapacityExhausted => 5,
            Self::PolicyRefused => 6,
            Self::CleanupIncomplete => 7,
            Self::AmbiguousOwnership => 8,
            Self::Busy => 9,
            Self::Interrupted => 130,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Failure => "failure",
            Self::Usage => "usage",
            Self::CapabilityUnsupported => "capability_unsupported",
            Self::AuthPermission => "auth_permission",
            Self::CapacityExhausted => "capacity_exhausted",
            Self::PolicyRefused => "policy_refused",
            Self::CleanupIncomplete => "cleanup_incomplete",
            Self::AmbiguousOwnership => "ambiguous_ownership",
            Self::Busy => "busy",
            Self::Interrupted => "interrupted",
        }
    }
}

/// The error every use case returns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct AppError {
    pub kind: ErrorKind,
    pub class: Option<FailureClass>,
    /// Sanitized message. Never contains a secret (INV-5).
    pub message: String,
    /// Resources that may still exist and bill.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remaining: Vec<ResourceRef>,
    /// Human-readable cost exposure of `remaining`, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_exposure: Option<String>,
    /// Command that resumes recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<String>,
}

impl AppError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            class: None,
            message: message.into(),
            remaining: Vec::new(),
            cost_exposure: None,
            recovery: None,
        }
    }

    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Usage, message)
    }

    pub fn failure(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Failure, message)
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::CapabilityUnsupported, message).with_class(FailureClass::Contract)
    }

    pub fn policy(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::PolicyRefused, message).with_class(FailureClass::Policy)
    }

    pub fn ambiguous(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::AmbiguousOwnership, message).with_class(FailureClass::Ambiguous)
    }

    pub fn with_class(mut self, class: FailureClass) -> Self {
        self.class = Some(class);
        self
    }

    pub fn with_remaining(mut self, remaining: Vec<ResourceRef>) -> Self {
        self.remaining = remaining;
        self
    }

    pub fn with_recovery(mut self, recovery: impl Into<String>) -> Self {
        self.recovery = Some(recovery.into());
        self
    }

    pub fn with_cost_exposure(mut self, exposure: Option<String>) -> Self {
        self.cost_exposure = exposure;
        self
    }

    /// Map a failure class to the error kind used when a workflow stops on it.
    pub fn from_class(class: FailureClass, message: impl Into<String>) -> Self {
        let kind = match class {
            FailureClass::Capacity => ErrorKind::CapacityExhausted,
            FailureClass::Authentication | FailureClass::Permission => ErrorKind::AuthPermission,
            FailureClass::Configuration => ErrorKind::Usage,
            FailureClass::Contract => ErrorKind::CapabilityUnsupported,
            FailureClass::Cancellation => ErrorKind::Interrupted,
            FailureClass::Policy => ErrorKind::PolicyRefused,
            FailureClass::Ambiguous => ErrorKind::AmbiguousOwnership,
            FailureClass::Incompatible
            | FailureClass::Timeout
            | FailureClass::Health
            | FailureClass::Network
            | FailureClass::StateWrite => ErrorKind::Failure,
        };
        Self::new(kind, message).with_class(class)
    }
}

pub type AppResult<T> = Result<T, AppError>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn exit_codes_are_distinct_and_nonzero() {
        let codes: BTreeSet<u8> = ErrorKind::ALL.iter().map(|k| k.exit_code()).collect();
        assert_eq!(codes.len(), ErrorKind::ALL.len());
        assert!(!codes.contains(&0));
        let names: BTreeSet<&str> = ErrorKind::ALL.iter().map(|k| k.code()).collect();
        assert_eq!(names.len(), ErrorKind::ALL.len());
    }

    #[test]
    fn errors_serialize_to_a_stable_shape() {
        let e = AppError::from_class(FailureClass::Capacity, "all candidates out of stock");
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["kind"], "capacity_exhausted");
        assert_eq!(v["class"], "capacity");
        assert_eq!(v["message"], "all candidates out of stock");
        assert!(v.get("remaining").is_none());
    }
}
