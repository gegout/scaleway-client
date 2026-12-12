//! Artifacts and their protection rules (CAT-02, ART-03, INV-3).

use crate::ids::{CommercialType, EnvironmentId, ProjectId, Zone};
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Snapshot,
    PersistentVolume,
}

impl ArtifactKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Snapshot => "snapshot",
            Self::PersistentVolume => "persistent_volume",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "snapshot" => Some(Self::Snapshot),
            "persistent_volume" => Some(Self::PersistentVolume),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactState {
    /// Snapshot creation was requested; not yet verified available.
    Capturing,
    /// Verified available and registered.
    Available,
    /// Capture failed. The record is kept as evidence.
    Failed,
    /// Deleted through the explicit artifact deletion flow.
    Deleted,
}

impl ArtifactState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Capturing => "capturing",
            Self::Available => "available",
            Self::Failed => "failed",
            Self::Deleted => "deleted",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "capturing" => Some(Self::Capturing),
            "available" => Some(Self::Available),
            "failed" => Some(Self::Failed),
            "deleted" => Some(Self::Deleted),
            _ => None,
        }
    }
}

/// Where an artifact came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "origin")]
pub enum Lineage {
    /// Registered from an existing provider resource. Not created by us.
    Imported,
    /// Captured by a build of `environment` at `revision`, optionally on top
    /// of a parent artifact.
    Captured {
        environment: EnvironmentId,
        revision: u32,
        parent: Option<String>,
        source_volume: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    /// Provider ID (snapshot or volume ID).
    pub provider_id: String,
    pub kind: ArtifactKind,
    pub project: ProjectId,
    pub zone: Zone,
    pub lineage: Lineage,
    pub architecture: Option<String>,
    pub size_bytes: Option<u64>,
    pub storage_type: Option<String>,
    pub os: Option<String>,
    pub application: Option<String>,
    pub application_version: Option<String>,
    /// Hardware on which this artifact was validated by a health check.
    pub validated_hardware: Vec<CommercialType>,
    pub health_evidence: Option<String>,
    pub captured_at: Option<Timestamp>,
    /// Protected artifacts are never deleted or mutated.
    pub protected: bool,
    /// Managed artifacts were created by scaleway-client.
    pub managed: bool,
    pub state: ArtifactState,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ArtifactRefusal {
    #[error("artifact {0} is protected and cannot be deleted")]
    Protected(String),
    #[error("artifact {0} was imported and is not managed by scaleway-client")]
    Unmanaged(String),
    #[error("artifact {id} is still referenced by {references}")]
    Referenced { id: String, references: String },
    #[error("artifact {0} deletion was not explicitly authorized")]
    NotAuthorized(String),
    #[error("artifact {0} is not in a deletable state")]
    WrongState(String),
}

impl Artifact {
    /// An imported artifact: protected and unmanaged by default (CAT-02).
    pub fn imported(
        provider_id: String,
        kind: ArtifactKind,
        project: ProjectId,
        zone: Zone,
    ) -> Self {
        Self {
            provider_id,
            kind,
            project,
            zone,
            lineage: Lineage::Imported,
            architecture: None,
            size_bytes: None,
            storage_type: None,
            os: None,
            application: None,
            application_version: None,
            validated_hardware: Vec::new(),
            health_evidence: None,
            captured_at: None,
            protected: true,
            managed: false,
            state: ArtifactState::Available,
        }
    }

    /// Deletion gate (ART-03). `references` lists environments, deployments
    /// or child artifacts that still point at this artifact.
    pub fn check_deletable(
        &self,
        references: &[String],
        explicitly_authorized: bool,
    ) -> Result<(), ArtifactRefusal> {
        let id = self.provider_id.clone();
        if self.protected {
            return Err(ArtifactRefusal::Protected(id));
        }
        if !self.managed {
            return Err(ArtifactRefusal::Unmanaged(id));
        }
        if !references.is_empty() {
            return Err(ArtifactRefusal::Referenced {
                id,
                references: references.join(", "),
            });
        }
        if !matches!(self.state, ArtifactState::Available | ArtifactState::Failed) {
            return Err(ArtifactRefusal::WrongState(id));
        }
        if !explicitly_authorized {
            return Err(ArtifactRefusal::NotAuthorized(id));
        }
        Ok(())
    }
}

/// Result of a set of health checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HealthReport {
    pub checks: Vec<HealthCheck>,
    pub checked_at: Timestamp,
}

impl HealthReport {
    /// Healthy means at least one check ran and all passed. An empty report
    /// proves nothing.
    pub fn is_healthy(&self) -> bool {
        !self.checks.is_empty() && self.checks.iter().all(|c| c.ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn managed() -> Artifact {
        let mut a = Artifact::imported(
            "snap-1".into(),
            ArtifactKind::Snapshot,
            ProjectId::new("p").unwrap(),
            Zone::new("fr-par-2").unwrap(),
        );
        a.protected = false;
        a.managed = true;
        a
    }

    #[test]
    fn imported_artifacts_default_to_protected_and_unmanaged() {
        let a = Artifact::imported(
            "1b552e81-401d-4c15-b0b2-3c89e2d46c28".into(),
            ArtifactKind::Snapshot,
            ProjectId::new("p").unwrap(),
            Zone::new("fr-par-2").unwrap(),
        );
        assert!(a.protected);
        assert!(!a.managed);
        assert!(matches!(
            a.check_deletable(&[], true),
            Err(ArtifactRefusal::Protected(_))
        ));
    }

    #[test]
    fn deletion_refuses_unmanaged_referenced_and_unauthorized() {
        let mut a = managed();
        assert!(a.check_deletable(&[], true).is_ok());
        assert!(matches!(
            a.check_deletable(&[], false),
            Err(ArtifactRefusal::NotAuthorized(_))
        ));
        assert!(matches!(
            a.check_deletable(&["environment nemotron".into()], true),
            Err(ArtifactRefusal::Referenced { .. })
        ));
        a.managed = false;
        assert!(matches!(
            a.check_deletable(&[], true),
            Err(ArtifactRefusal::Unmanaged(_))
        ));
        let mut b = managed();
        b.state = ArtifactState::Capturing;
        assert!(matches!(
            b.check_deletable(&[], true),
            Err(ArtifactRefusal::WrongState(_))
        ));
    }

    #[test]
    fn empty_health_report_is_not_healthy() {
        assert!(!HealthReport::default().is_healthy());
        let ok = HealthReport {
            checks: vec![HealthCheck {
                name: "models".into(),
                ok: true,
                detail: String::new(),
            }],
            checked_at: Timestamp(1),
        };
        assert!(ok.is_healthy());
    }
}
