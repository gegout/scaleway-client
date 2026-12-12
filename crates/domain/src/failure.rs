//! Failure classes and the fallback decision (LIFE-04).

use serde::{Deserialize, Serialize};

/// Structural failure class. Adapters classify; the domain decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    /// The provider reported the product out of stock.
    Capacity,
    /// Proven incompatibility specific to one hardware candidate.
    Incompatible,
    Authentication,
    Permission,
    Configuration,
    /// Upstream tool missing, schema drift, or an unknown result shape.
    Contract,
    Timeout,
    Health,
    Network,
    Cancellation,
    /// The local journal or catalog could not be written.
    StateWrite,
    /// Refused by a cost or safety policy.
    Policy,
    /// The outcome of a mutation is unknown (lost response, unknown error).
    Ambiguous,
}

/// What the lifecycle engine does after a failed attempt has been compensated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackDecision {
    /// Compensate, verify cleanup, then try the next hardware candidate.
    TryNextCandidate,
    /// Compensate and stop.
    Stop,
    /// Reconcile inventory first, then compensate and stop.
    ReconcileThenStop,
}

impl FailureClass {
    pub const ALL: [FailureClass; 13] = [
        Self::Capacity,
        Self::Incompatible,
        Self::Authentication,
        Self::Permission,
        Self::Configuration,
        Self::Contract,
        Self::Timeout,
        Self::Health,
        Self::Network,
        Self::Cancellation,
        Self::StateWrite,
        Self::Policy,
        Self::Ambiguous,
    ];

    /// The LIFE-04 table. Only capacity and proven candidate-specific
    /// incompatibility allow a next candidate, and only after verified
    /// cleanup. Everything unknown is treated as ambiguous.
    pub fn fallback_decision(self) -> FallbackDecision {
        match self {
            Self::Capacity | Self::Incompatible => FallbackDecision::TryNextCandidate,
            Self::Ambiguous => FallbackDecision::ReconcileThenStop,
            Self::Authentication
            | Self::Permission
            | Self::Configuration
            | Self::Contract
            | Self::Timeout
            | Self::Health
            | Self::Network
            | Self::Cancellation
            | Self::StateWrite
            | Self::Policy => FallbackDecision::Stop,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Capacity => "capacity",
            Self::Incompatible => "incompatible",
            Self::Authentication => "authentication",
            Self::Permission => "permission",
            Self::Configuration => "configuration",
            Self::Contract => "contract",
            Self::Timeout => "timeout",
            Self::Health => "health",
            Self::Network => "network",
            Self::Cancellation => "cancellation",
            Self::StateWrite => "state_write",
            Self::Policy => "policy",
            Self::Ambiguous => "ambiguous",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.as_str() == value)
    }
}

impl std::fmt::Display for FailureClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether a product can run a given artifact. Unknown is never "proven".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status", content = "reason")]
pub enum Compatibility {
    Proven,
    Unknown,
    Incompatible(String),
}

/// "Product is offered" is distinct from "capacity exists now" (LIFE-01).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    Available,
    Scarce,
    OutOfStock,
    /// The product is not offered in this zone at all.
    NotOffered,
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_capacity_and_proven_incompatibility_try_the_next_candidate() {
        for class in FailureClass::ALL {
            let decision = class.fallback_decision();
            match class {
                FailureClass::Capacity | FailureClass::Incompatible => {
                    assert_eq!(decision, FallbackDecision::TryNextCandidate);
                }
                FailureClass::Ambiguous => {
                    assert_eq!(decision, FallbackDecision::ReconcileThenStop);
                }
                _ => assert_eq!(decision, FallbackDecision::Stop, "{class}"),
            }
            assert_eq!(FailureClass::parse(class.as_str()), Some(class));
        }
    }
}
