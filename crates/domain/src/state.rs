//! Deployment state machine (spec 5.1).
//!
//! Every transition goes through [`DeploymentState::apply`]. Invalid
//! transitions are rejected here, in the domain layer.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentState {
    Planned,
    Creating,
    Booting,
    Networking,
    Validating,
    Ready,
    Compensating,
    Destroying,
    Closed,
    CleanupIncomplete,
}

/// Events that drive the state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StateEvent {
    /// The current happy-path phase finished; move to the next one.
    Advance,
    /// Any failure, timeout or cancellation before `Ready`.
    Fail,
    /// The operator (or `/kill`) asked to destroy a `Ready` deployment.
    DestroyRequested,
    /// Every owned resource was verified absent.
    CleanupVerified,
    /// At least one resource could not be verified absent or deleted.
    CleanupUnverified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid state transition: {from:?} on {event:?}")]
pub struct TransitionError {
    pub from: DeploymentState,
    pub event: StateEvent,
}

impl DeploymentState {
    pub const ALL: [DeploymentState; 10] = [
        Self::Planned,
        Self::Creating,
        Self::Booting,
        Self::Networking,
        Self::Validating,
        Self::Ready,
        Self::Compensating,
        Self::Destroying,
        Self::Closed,
        Self::CleanupIncomplete,
    ];

    pub fn apply(self, event: StateEvent) -> Result<Self, TransitionError> {
        use DeploymentState as S;
        use StateEvent as E;
        let next = match (self, event) {
            (S::Planned, E::Advance) => S::Creating,
            (S::Creating, E::Advance) => S::Booting,
            (S::Booting, E::Advance) => S::Networking,
            (S::Networking, E::Advance) => S::Validating,
            (S::Validating, E::Advance) => S::Ready,
            (S::Planned | S::Creating | S::Booting | S::Networking | S::Validating, E::Fail) => {
                S::Compensating
            }
            (S::Ready, E::DestroyRequested) => S::Destroying,
            (S::Compensating | S::Destroying | S::CleanupIncomplete, E::CleanupVerified) => {
                S::Closed
            }
            (S::Compensating | S::Destroying | S::CleanupIncomplete, E::CleanupUnverified) => {
                S::CleanupIncomplete
            }
            _ => {
                return Err(TransitionError { from: self, event });
            }
        };
        Ok(next)
    }

    /// States from which a failure triggers compensation.
    pub fn is_pre_ready(self) -> bool {
        matches!(
            self,
            Self::Planned | Self::Creating | Self::Booting | Self::Networking | Self::Validating
        )
    }

    /// `Closed` is the only state that allows a new attempt (INV-2).
    pub fn allows_new_attempt(self) -> bool {
        matches!(self, Self::Closed)
    }

    /// States in which cleanup must still run or be resumed.
    pub fn needs_cleanup(self) -> bool {
        self.is_pre_ready()
            || matches!(
                self,
                Self::Compensating | Self::Destroying | Self::CleanupIncomplete
            )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Creating => "creating",
            Self::Booting => "booting",
            Self::Networking => "networking",
            Self::Validating => "validating",
            Self::Ready => "ready",
            Self::Compensating => "compensating",
            Self::Destroying => "destroying",
            Self::Closed => "closed",
            Self::CleanupIncomplete => "cleanup_incomplete",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.as_str() == value)
    }
}

impl std::fmt::Display for DeploymentState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::DeploymentState as S;
    use super::StateEvent as E;

    #[test]
    fn happy_path_follows_the_spec_order() {
        let mut state = S::Planned;
        let expected = [
            S::Creating,
            S::Booting,
            S::Networking,
            S::Validating,
            S::Ready,
        ];
        for want in expected {
            state = state.apply(E::Advance).unwrap();
            assert_eq!(state, want);
        }
        state = state.apply(E::DestroyRequested).unwrap();
        assert_eq!(state, S::Destroying);
        assert_eq!(state.apply(E::CleanupVerified).unwrap(), S::Closed);
    }

    #[test]
    fn any_pre_ready_failure_goes_to_compensating() {
        for state in [
            S::Planned,
            S::Creating,
            S::Booting,
            S::Networking,
            S::Validating,
        ] {
            assert!(state.is_pre_ready());
            assert_eq!(state.apply(E::Fail).unwrap(), S::Compensating);
        }
    }

    #[test]
    fn cleanup_outcomes_match_the_transition_table() {
        assert_eq!(
            S::Compensating.apply(E::CleanupVerified).unwrap(),
            S::Closed
        );
        assert_eq!(
            S::Compensating.apply(E::CleanupUnverified).unwrap(),
            S::CleanupIncomplete
        );
        assert_eq!(
            S::Destroying.apply(E::CleanupUnverified).unwrap(),
            S::CleanupIncomplete
        );
        assert_eq!(
            S::CleanupIncomplete.apply(E::CleanupVerified).unwrap(),
            S::Closed
        );
        assert_eq!(
            S::CleanupIncomplete.apply(E::CleanupUnverified).unwrap(),
            S::CleanupIncomplete
        );
    }

    #[test]
    fn invalid_transitions_are_rejected() {
        // Exhaustively check the complement of the allowed table.
        let allowed: &[(S, E)] = &[
            (S::Planned, E::Advance),
            (S::Creating, E::Advance),
            (S::Booting, E::Advance),
            (S::Networking, E::Advance),
            (S::Validating, E::Advance),
            (S::Planned, E::Fail),
            (S::Creating, E::Fail),
            (S::Booting, E::Fail),
            (S::Networking, E::Fail),
            (S::Validating, E::Fail),
            (S::Ready, E::DestroyRequested),
            (S::Compensating, E::CleanupVerified),
            (S::Destroying, E::CleanupVerified),
            (S::CleanupIncomplete, E::CleanupVerified),
            (S::Compensating, E::CleanupUnverified),
            (S::Destroying, E::CleanupUnverified),
            (S::CleanupIncomplete, E::CleanupUnverified),
        ];
        let events = [
            E::Advance,
            E::Fail,
            E::DestroyRequested,
            E::CleanupVerified,
            E::CleanupUnverified,
        ];
        for state in S::ALL {
            for event in events {
                let ok = allowed.contains(&(state, event));
                assert_eq!(state.apply(event).is_ok(), ok, "{state:?} {event:?}");
            }
        }
        // A few that matter most, spelled out.
        assert!(S::Ready.apply(E::Fail).is_err());
        assert!(S::Closed.apply(E::Advance).is_err());
        assert!(S::Ready.apply(E::Advance).is_err());
        assert!(S::Compensating.apply(E::Advance).is_err());
    }

    #[test]
    fn only_closed_allows_a_new_attempt() {
        for state in S::ALL {
            assert_eq!(state.allows_new_attempt(), state == S::Closed);
            assert_eq!(S::parse(state.as_str()), Some(state));
        }
        assert!(S::CleanupIncomplete.needs_cleanup());
        assert!(!S::Ready.needs_cleanup());
        assert!(!S::Closed.needs_cleanup());
    }
}
