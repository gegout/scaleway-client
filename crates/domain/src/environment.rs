//! Environment definitions (CAT-01). An environment is a versioned
//! deployment definition, not an instance.

use crate::ids::{CommercialType, EnvironmentId, ProfileName, SnapshotId, VolumeId, Zone};
use crate::policy::{CostPolicy, ExitPolicy, RetentionPolicy};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// What a deployment boots from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum BaseSource {
    /// A fixed snapshot. Never substituted during fallback (INV-7).
    Snapshot(SnapshotId),
    /// A provider base image label, used by builds (BUILD-01).
    Image(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareCandidate {
    pub commercial_type: CommercialType,
    /// Shown in the plan, e.g. "may cost more while only one GPU is used".
    pub note: Option<String>,
    /// The candidate needs a passing guest inference check to be accepted
    /// (LIFE-02, H100).
    pub requires_inference_check: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallerRef {
    pub recipe: String,
    pub version: String,
    /// Typed by the recipe at preflight. Never passed to a shell.
    pub params: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scheme {
    Http,
    Https,
}

impl Scheme {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointDef {
    pub name: String,
    pub scheme: Scheme,
    pub port: u16,
    /// Path prefix, e.g. `/v1`.
    pub base_path: String,
}

/// Inference-specific settings (spec section 8).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatSpec {
    /// Name of the endpoint in `endpoints` that serves the chat API.
    pub endpoint: String,
    pub model: String,
    pub temperature: f64,
    pub max_tokens: u32,
    pub system_prompt: Option<String>,
    /// Reference to the bearer token. Never the token itself (INV-5).
    pub api_key_ref: Option<String>,
    /// Plain HTTP exposes token and content. It must be accepted in the
    /// manifest; there is no runtime prompt (SEC-04, CHAT-01).
    pub allow_plain_http: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmokeTest {
    pub prompt: String,
    pub max_tokens: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HealthSpec {
    /// Poll `GET <base>/models` and require the chat model to be listed.
    pub models_probe: bool,
    /// Small bounded inference request before `Ready` (CHAT-02).
    pub smoke_test: Option<SmokeTest>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshSpec {
    pub user: String,
    pub port: u16,
    /// Reference to the private key file or secret.
    pub key_ref: String,
    /// Pinned `known_hosts` line(s) for the guest. When absent, the first
    /// contact of a new deployment is recorded and any later change is
    /// refused (SEC-04).
    pub pinned_host_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Timeouts {
    pub api_call_secs: u64,
    pub startup_secs: u64,
    pub cleanup_secs: u64,
    pub poll_interval_secs: u64,
}

impl Timeouts {
    /// CFG-03 defaults.
    pub fn spec_defaults() -> Self {
        Self {
            api_call_secs: 30,
            startup_secs: 1200,
            cleanup_secs: 600,
            poll_interval_secs: 5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnvironmentRevision {
    pub id: EnvironmentId,
    /// Monotonic revision number. A revision is immutable once deployed.
    pub revision: u32,
    pub description: String,
    pub profile: ProfileName,
    pub zone: Zone,
    pub base: BaseSource,
    /// Size of the root volume in GB when booting from an image. `None`
    /// keeps the image default. Ignored for a snapshot base, whose volume
    /// has the snapshot's size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_volume_gb: Option<u32>,
    pub installer: Option<InstallerRef>,
    /// Ordered fallback list. One attempt per candidate (CFG-03).
    pub candidates: Vec<HardwareCandidate>,
    pub endpoints: Vec<EndpointDef>,
    pub health: HealthSpec,
    pub chat: Option<ChatSpec>,
    pub ssh: Option<SshSpec>,
    /// Named secret references (never secret values).
    pub secret_refs: BTreeMap<String, String>,
    /// Explicitly retained volumes to attach. Detached on cleanup, never
    /// deleted.
    pub retained_volumes: Vec<VolumeId>,
    pub cost: CostPolicy,
    pub retention: RetentionPolicy,
    pub exit_policy: ExitPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnvironmentError {
    #[error("environment {0}: at least one hardware candidate is required")]
    NoCandidates(String),
    #[error("environment {env}: hardware candidate {candidate} is listed twice")]
    DuplicateCandidate { env: String, candidate: String },
    #[error("environment {env}: chat endpoint {endpoint:?} is not defined in endpoints")]
    UnknownChatEndpoint { env: String, endpoint: String },
    #[error(
        "environment {env}: endpoint {endpoint:?} uses plain HTTP; set allow_plain_http = true to accept that token and content travel unencrypted"
    )]
    PlainHttpNotAccepted { env: String, endpoint: String },
    #[error("environment {env}: health checks need a chat section")]
    HealthWithoutChat { env: String },
    #[error("environment {env}: {message}")]
    Invalid { env: String, message: String },
}

impl EnvironmentRevision {
    /// Reject contradictions before any mutation (CFG-02).
    pub fn validate(&self) -> Result<(), EnvironmentError> {
        let env = self.id.as_str().to_owned();
        if self.candidates.is_empty() {
            return Err(EnvironmentError::NoCandidates(env));
        }
        for (i, c) in self.candidates.iter().enumerate() {
            if self.candidates[..i]
                .iter()
                .any(|p| p.commercial_type == c.commercial_type)
            {
                return Err(EnvironmentError::DuplicateCandidate {
                    env,
                    candidate: c.commercial_type.as_str().to_owned(),
                });
            }
            if !self.cost.allowed_hardware.is_empty()
                && !self.cost.allowed_hardware.contains(&c.commercial_type)
            {
                return Err(EnvironmentError::Invalid {
                    env,
                    message: format!(
                        "candidate {} is not in cost.allowed_hardware",
                        c.commercial_type
                    ),
                });
            }
        }
        let mut names = std::collections::BTreeSet::new();
        for e in &self.endpoints {
            if !names.insert(e.name.as_str()) {
                return Err(EnvironmentError::Invalid {
                    env,
                    message: format!("endpoint {:?} is defined twice", e.name),
                });
            }
            if e.port == 0 {
                return Err(EnvironmentError::Invalid {
                    env,
                    message: format!("endpoint {:?} has port 0", e.name),
                });
            }
        }
        match &self.chat {
            Some(chat) => {
                let Some(endpoint) = self.endpoints.iter().find(|e| e.name == chat.endpoint) else {
                    return Err(EnvironmentError::UnknownChatEndpoint {
                        env,
                        endpoint: chat.endpoint.clone(),
                    });
                };
                if endpoint.scheme == Scheme::Http && !chat.allow_plain_http {
                    return Err(EnvironmentError::PlainHttpNotAccepted {
                        env,
                        endpoint: endpoint.name.clone(),
                    });
                }
                if chat.model.trim().is_empty() {
                    return Err(EnvironmentError::Invalid {
                        env,
                        message: "chat.model must not be empty".into(),
                    });
                }
                if !(0.0..=2.0).contains(&chat.temperature) {
                    return Err(EnvironmentError::Invalid {
                        env,
                        message: "chat.temperature must be between 0 and 2".into(),
                    });
                }
                if chat.max_tokens == 0 {
                    return Err(EnvironmentError::Invalid {
                        env,
                        message: "chat.max_tokens must be positive".into(),
                    });
                }
            }
            None => {
                if self.health.models_probe || self.health.smoke_test.is_some() {
                    return Err(EnvironmentError::HealthWithoutChat { env });
                }
            }
        }
        if self.candidates.iter().any(|c| c.requires_inference_check)
            && self.health.smoke_test.is_none()
        {
            return Err(EnvironmentError::Invalid {
                env,
                message: "a candidate requires an inference check but health.smoke_test is not set"
                    .into(),
            });
        }
        Ok(())
    }

    pub fn chat_endpoint(&self) -> Option<&EndpointDef> {
        let chat = self.chat.as_ref()?;
        self.endpoints.iter().find(|e| e.name == chat.endpoint)
    }

    /// The fixed snapshot, when the environment boots from one.
    pub fn fixed_snapshot(&self) -> Option<&SnapshotId> {
        match &self.base {
            BaseSource::Snapshot(id) => Some(id),
            BaseSource::Image(_) => None,
        }
    }
}

/// Base URL of an endpoint on a verified public IPv4 (CHAT-01).
pub fn endpoint_base_url(endpoint: &EndpointDef, ipv4: std::net::Ipv4Addr) -> String {
    let path = endpoint.base_path.trim_end_matches('/');
    let path = if path.is_empty() || path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    format!(
        "{}://{}:{}{}",
        endpoint.scheme.as_str(),
        ipv4,
        endpoint.port,
        path
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn nemotron() -> EnvironmentRevision {
        let cand = |s: &str, check: bool| HardwareCandidate {
            commercial_type: CommercialType::new(s).unwrap(),
            note: None,
            requires_inference_check: check,
        };
        EnvironmentRevision {
            root_volume_gb: None,
            id: EnvironmentId::new("nemotron").unwrap(),
            revision: 1,
            description: "Nemotron reference".into(),
            profile: ProfileName::new("default").unwrap(),
            zone: Zone::new("fr-par-2").unwrap(),
            base: BaseSource::Snapshot(
                SnapshotId::new("1b552e81-401d-4c15-b0b2-3c89e2d46c28").unwrap(),
            ),
            installer: None,
            candidates: vec![
                cand("L40S-1-48G", false),
                cand("L40S-2-48G", false),
                cand("H100-1-80G", true),
            ],
            endpoints: vec![EndpointDef {
                name: "chat".into(),
                scheme: Scheme::Http,
                port: 8330,
                base_path: "/v1".into(),
            }],
            health: HealthSpec {
                models_probe: true,
                smoke_test: Some(SmokeTest {
                    prompt: "Reply with OK.".into(),
                    max_tokens: 16,
                }),
            },
            chat: Some(ChatSpec {
                endpoint: "chat".into(),
                model: "nemotron-3-nano-30b-a3b-q4-k-m".into(),
                temperature: 0.7,
                max_tokens: 4096,
                system_prompt: None,
                api_key_ref: Some("file:nemotron_api_key".into()),
                allow_plain_http: true,
            }),
            ssh: None,
            secret_refs: BTreeMap::new(),
            retained_volumes: vec![],
            cost: CostPolicy::default(),
            retention: RetentionPolicy::default(),
            exit_policy: ExitPolicy::KeepRunning,
        }
    }

    #[test]
    fn reference_environment_is_valid() {
        let env = nemotron();
        env.validate().unwrap();
        assert_eq!(
            endpoint_base_url(
                env.chat_endpoint().unwrap(),
                std::net::Ipv4Addr::new(51, 15, 0, 9)
            ),
            "http://51.15.0.9:8330/v1"
        );
        assert_eq!(
            env.fixed_snapshot().unwrap().as_str(),
            "1b552e81-401d-4c15-b0b2-3c89e2d46c28"
        );
    }

    #[test]
    fn plain_http_needs_explicit_acceptance() {
        let mut env = nemotron();
        env.chat.as_mut().unwrap().allow_plain_http = false;
        assert!(matches!(
            env.validate(),
            Err(EnvironmentError::PlainHttpNotAccepted { .. })
        ));
        env.endpoints[0].scheme = Scheme::Https;
        env.validate().unwrap();
    }

    #[test]
    fn contradictions_are_rejected() {
        let mut env = nemotron();
        env.candidates.clear();
        assert!(matches!(
            env.validate(),
            Err(EnvironmentError::NoCandidates(_))
        ));

        let mut env = nemotron();
        env.candidates.push(env.candidates[0].clone());
        assert!(matches!(
            env.validate(),
            Err(EnvironmentError::DuplicateCandidate { .. })
        ));

        let mut env = nemotron();
        env.chat.as_mut().unwrap().endpoint = "nope".into();
        assert!(matches!(
            env.validate(),
            Err(EnvironmentError::UnknownChatEndpoint { .. })
        ));

        let mut env = nemotron();
        env.chat = None;
        assert!(matches!(
            env.validate(),
            Err(EnvironmentError::HealthWithoutChat { .. })
        ));

        let mut env = nemotron();
        env.health.smoke_test = None;
        assert!(matches!(
            env.validate(),
            Err(EnvironmentError::Invalid { .. })
        ));

        let mut env = nemotron();
        env.cost.allowed_hardware = vec![CommercialType::new("L40S-1-48G").unwrap()];
        assert!(matches!(
            env.validate(),
            Err(EnvironmentError::Invalid { .. })
        ));
    }
}
