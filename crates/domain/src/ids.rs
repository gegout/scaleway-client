//! Typed identifiers (spec 2.2).
//!
//! Provider identifiers are opaque strings validated for shape only. Local
//! identifiers (deployment, attempt, operation) are UUIDs generated here.

use serde::{Deserialize, Serialize};
use std::fmt;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdError {
    #[error("{kind} must not be empty")]
    Empty { kind: &'static str },
    #[error("{kind} is too long ({len} > {max})")]
    TooLong {
        kind: &'static str,
        len: usize,
        max: usize,
    },
    #[error("{kind} contains a character that is not allowed")]
    InvalidCharacter { kind: &'static str },
    #[error("{kind} is not a valid UUID")]
    NotUuid { kind: &'static str },
}

const MAX_ID_LEN: usize = 128;

fn validate(kind: &'static str, value: &str) -> Result<(), IdError> {
    if value.is_empty() {
        return Err(IdError::Empty { kind });
    }
    if value.len() > MAX_ID_LEN {
        return Err(IdError::TooLong {
            kind,
            len: value.len(),
            max: MAX_ID_LEN,
        });
    }
    // Identifiers travel into argument vectors and SQL parameters. They are
    // never interpolated into a shell, but a strict alphabet still keeps
    // untrusted upstream data from smuggling control characters (SEC-05).
    let ok = value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'));
    if ok {
        Ok(())
    } else {
        Err(IdError::InvalidCharacter { kind })
    }
}

macro_rules! string_id {
    ($(#[$doc:meta])* $name:ident, $kind:literal) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Result<Self, IdError> {
                let value = value.into();
                validate($kind, &value)?;
                Ok(Self(value))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = IdError;
            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

string_id!(
    /// Provider ID of a block or instance snapshot.
    SnapshotId,
    "snapshot id"
);
string_id!(
    /// Provider ID of a volume.
    VolumeId,
    "volume id"
);
string_id!(
    /// Provider ID of an instance (server).
    InstanceId,
    "instance id"
);
string_id!(
    /// Provider ID of a flexible public IP.
    PublicIpId,
    "public ip id"
);
string_id!(
    /// Scaleway project ID.
    ProjectId,
    "project id"
);
string_id!(
    /// Scaleway organization ID.
    OrganizationId,
    "organization id"
);
string_id!(
    /// Local environment name, e.g. `nemotron`.
    EnvironmentId,
    "environment id"
);
string_id!(
    /// Availability zone, e.g. `fr-par-2`.
    Zone,
    "zone"
);
string_id!(
    /// Commercial instance type, e.g. `L40S-1-48G`.
    CommercialType,
    "commercial type"
);
string_id!(
    /// Local profile alias.
    ProfileName,
    "profile name"
);

macro_rules! uuid_id {
    ($(#[$doc:meta])* $name:ident, $kind:literal) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(Uuid);

        impl $name {
            pub fn generate() -> Self {
                Self(Uuid::new_v4())
            }

            pub fn parse(value: &str) -> Result<Self, IdError> {
                Uuid::parse_str(value)
                    .map(Self)
                    .map_err(|_| IdError::NotUuid { kind: $kind })
            }

            pub fn as_uuid(&self) -> Uuid {
                self.0
            }

            /// 32 lowercase hex characters, no hyphens.
            pub fn simple(&self) -> String {
                self.0.simple().to_string()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0.hyphenated())
            }
        }
    };
}

uuid_id!(
    /// One deployment of an environment revision.
    DeploymentId,
    "deployment id"
);
uuid_id!(
    /// One provisioning attempt on one hardware candidate.
    AttemptId,
    "attempt id"
);
uuid_id!(
    /// One durable operation (OPS-01).
    OperationId,
    "operation id"
);
uuid_id!(
    /// One instance of a catalog service (design v2, section 5).
    ServiceInstanceId,
    "service instance id"
);
uuid_id!(
    /// One budget reservation (design v2, section 7).
    ReservationId,
    "reservation id"
);

/// Kind of a cloud resource scaleway-client reasons about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    Server,
    Volume,
    PublicIp,
    Snapshot,
}

impl ResourceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Server => "server",
            Self::Volume => "volume",
            Self::PublicIp => "public_ip",
            Self::Snapshot => "snapshot",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "server" => Some(Self::Server),
            "volume" => Some(Self::Volume),
            "public_ip" => Some(Self::PublicIp),
            "snapshot" => Some(Self::Snapshot),
            _ => None,
        }
    }
}

/// A reference to one provider resource.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ResourceRef {
    pub kind: ResourceKind,
    pub id: String,
}

impl ResourceRef {
    pub fn server(id: &InstanceId) -> Self {
        Self {
            kind: ResourceKind::Server,
            id: id.as_str().to_owned(),
        }
    }
    pub fn volume(id: &VolumeId) -> Self {
        Self {
            kind: ResourceKind::Volume,
            id: id.as_str().to_owned(),
        }
    }
    pub fn public_ip(id: &PublicIpId) -> Self {
        Self {
            kind: ResourceKind::PublicIp,
            id: id.as_str().to_owned(),
        }
    }
    pub fn snapshot(id: &SnapshotId) -> Self {
        Self {
            kind: ResourceKind::Snapshot,
            id: id.as_str().to_owned(),
        }
    }
}

impl fmt::Display for ResourceRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.kind.as_str(), self.id)
    }
}

/// How scaleway-client is allowed to treat a resource (CAT-03).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceClass {
    /// Seen in inventory or imported. Never mutated.
    ImportedUnmanaged,
    /// Golden artifact. Never deleted or mutated (INV-3).
    Protected,
    /// Kept across deployments. Detached on cleanup, never deleted.
    Retained,
    /// Created for one attempt. Deleted by cleanup.
    Disposable,
}

impl ResourceClass {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ImportedUnmanaged => "imported_unmanaged",
            Self::Protected => "protected",
            Self::Retained => "retained",
            Self::Disposable => "disposable",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "imported_unmanaged" => Some(Self::ImportedUnmanaged),
            "protected" => Some(Self::Protected),
            "retained" => Some(Self::Retained),
            "disposable" => Some(Self::Disposable),
            _ => None,
        }
    }

    /// Only disposable resources may ever be deleted by runtime cleanup.
    pub fn deletable_by_cleanup(&self) -> bool {
        matches!(self, Self::Disposable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_ids_reject_empty_long_and_odd_characters() {
        assert!(SnapshotId::new("1b552e81-401d-4c15-b0b2-3c89e2d46c28").is_ok());
        assert_eq!(
            SnapshotId::new(""),
            Err(IdError::Empty {
                kind: "snapshot id"
            })
        );
        assert!(matches!(
            InstanceId::new("a".repeat(200)),
            Err(IdError::TooLong { .. })
        ));
        assert!(matches!(
            Zone::new("fr-par-2; rm -rf /"),
            Err(IdError::InvalidCharacter { .. })
        ));
        assert!(matches!(
            VolumeId::new("abc\ndef"),
            Err(IdError::InvalidCharacter { .. })
        ));
    }

    #[test]
    fn string_id_serde_validates() {
        let ok: Zone = serde_json::from_str("\"fr-par-2\"").unwrap();
        assert_eq!(ok.as_str(), "fr-par-2");
        assert!(serde_json::from_str::<Zone>("\"\"").is_err());
        assert_eq!(serde_json::to_string(&ok).unwrap(), "\"fr-par-2\"");
    }

    #[test]
    fn uuid_ids_round_trip() {
        let id = DeploymentId::generate();
        assert_eq!(DeploymentId::parse(&id.to_string()).unwrap(), id);
        assert_eq!(id.simple().len(), 32);
        assert!(AttemptId::parse("nope").is_err());
    }

    #[test]
    fn only_disposable_resources_are_deletable_by_cleanup() {
        assert!(ResourceClass::Disposable.deletable_by_cleanup());
        for class in [
            ResourceClass::ImportedUnmanaged,
            ResourceClass::Protected,
            ResourceClass::Retained,
        ] {
            assert!(!class.deletable_by_cleanup());
            assert_eq!(ResourceClass::parse(class.as_str()), Some(class));
        }
    }
}
