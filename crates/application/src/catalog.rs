//! Catalog use cases (design v2, section 4): register, validate, look up,
//! search, remove, export and import hardware profiles, applications,
//! services and budget policies. Artifacts are exposed read-only as the
//! fourth entity type.
//!
//! A stored `name@version` is immutable. Local files a manifest refers to
//! are read at registration, so a registered application is self-contained.

use crate::error::{AppError, AppResult};
use crate::lifecycle::deploy::store_error;
use crate::ports::{AuditEntry, Ports};
use crate::redact::sanitize;
use async_trait::async_trait;
use scwc_domain::*;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// Upper bound for a manifest file (1 MiB), and for each file it embeds.
pub const MAX_MANIFEST_BYTES: usize = MAX_EMBEDDED_BYTES;
/// Document kind of service instances (design section 3).
pub const SERVICE_INSTANCE_KIND: &str = "service.instance";
const BUDGET_POLICY_KIND: &str = "budget.policy";

/// Local files and TOML. Implemented by an adapter: the application layer
/// has no file system and no TOML parser of its own.
#[async_trait]
pub trait ManifestIo: Send + Sync {
    fn toml_to_json(&self, text: &str) -> Result<serde_json::Value, String>;
    fn json_to_toml(&self, value: &serde_json::Value) -> Result<String, String>;
    fn absolute(&self, path: &Path) -> Result<PathBuf, String>;
    async fn is_dir(&self, path: &Path) -> bool;
    async fn exists(&self, path: &Path) -> bool;
    /// Read a regular file of at most `max_bytes`.
    async fn read(&self, path: &Path, max_bytes: usize) -> Result<Vec<u8>, String>;
    /// Regular files directly inside `dir`, sorted.
    async fn list_files(&self, dir: &Path) -> Result<Vec<PathBuf>, String>;
    async fn create_dir_all(&self, dir: &Path) -> Result<(), String>;
    /// Create a file. Fails when it exists: nothing is ever overwritten.
    async fn write_new(&self, path: &Path, text: &str) -> Result<(), String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestFormat {
    Toml,
    Json,
}

impl ManifestFormat {
    /// `.json` is JSON; everything else is TOML.
    pub fn of(path: &Path) -> Self {
        match path.extension().and_then(|e| e.to_str()) {
            Some(ext) if ext.eq_ignore_ascii_case("json") => Self::Json,
            _ => Self::Toml,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegisterOutcome {
    /// A new `name@version` was stored.
    Created,
    /// Identical content was already stored. Nothing was written.
    Unchanged,
    /// A budget policy replaced the previous one for its scope.
    Updated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registered {
    pub kind: EntityKind,
    pub name: String,
    pub version: Version,
    /// Storage key: `name@version`, or the scope of a budget.
    pub key: String,
    pub outcome: RegisterOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationReport {
    pub kind: EntityKind,
    pub name: String,
    pub version: Version,
    pub key: String,
    /// What `register` would do.
    pub would: RegisterOutcome,
    /// Things worth knowing that do not block registration.
    pub notes: Vec<String>,
}

/// One search or list result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogSummary {
    pub kind: EntityKind,
    pub name: String,
    /// `None` for artifacts, which have no version.
    pub version: Option<Version>,
    pub description: String,
    pub tags: Vec<String>,
    /// Kind-specific facts, e.g. `candidates`, `gpu_model`, `provenance`.
    pub details: BTreeMap<String, String>,
}

/// One catalog entity, as `get` returns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "entity", rename_all = "snake_case")]
pub enum CatalogItem {
    Hardware(HardwareProfile),
    Application(ApplicationDef),
    Service(ServiceDef),
    Budget(BudgetPolicy),
    Artifact(Artifact),
}

impl CatalogItem {
    pub fn kind(&self) -> EntityKind {
        match self {
            Self::Hardware(_) => EntityKind::Hardware,
            Self::Application(_) => EntityKind::Application,
            Self::Service(_) => EntityKind::Service,
            Self::Budget(_) => EntityKind::Budget,
            Self::Artifact(_) => EntityKind::Artifact,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Removed {
    pub kind: EntityKind,
    pub key: String,
}

#[derive(Clone)]
pub struct Catalog {
    ports: Ports,
    io: Arc<dyn ManifestIo>,
}

fn invalid(e: impl std::fmt::Display) -> AppError {
    AppError::usage(e.to_string())
}

fn corrupt(kind: &str, key: &str, e: impl std::fmt::Display) -> AppError {
    store_error(crate::ports::StoreError::Failure(format!(
        "corrupt {kind} record {key}: {e}"
    )))
}

fn document_kind(kind: EntityKind) -> AppResult<&'static str> {
    kind.document_kind().ok_or_else(|| {
        AppError::usage("artifacts are not manifests; they are managed by the artifact commands")
    })
}

/// A path inside the manifest directory: relative, with no `..`.
fn local_path(base: &Path, reference: &str, what: &str) -> AppResult<PathBuf> {
    let path = Path::new(reference);
    let inside = !reference.is_empty()
        && path
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    if !inside {
        return Err(AppError::usage(format!(
            "{what} {reference:?} must be a relative path inside the manifest directory (no '..', not absolute)"
        )));
    }
    Ok(base.join(path))
}

fn lineage_text(lineage: &Lineage) -> String {
    match lineage {
        Lineage::Imported => "imported (not created by scaleway-client)".to_owned(),
        Lineage::Captured {
            environment,
            revision,
            parent,
            ..
        } => match parent {
            Some(parent) => format!(
                "captured from environment {environment} revision {revision}, parent {parent}"
            ),
            None => format!("captured from environment {environment} revision {revision}"),
        },
    }
}

fn artifact_summary(a: &Artifact) -> CatalogSummary {
    let mut tags = vec![
        a.kind.as_str().to_owned(),
        a.state.as_str().to_owned(),
        a.zone.as_str().to_owned(),
        if a.managed { "managed" } else { "imported" }.to_owned(),
    ];
    if a.protected {
        tags.push("protected".to_owned());
    }
    let mut details = BTreeMap::new();
    details.insert("provenance".to_owned(), lineage_text(&a.lineage));
    details.insert("project".to_owned(), a.project.as_str().to_owned());
    details.insert("zone".to_owned(), a.zone.as_str().to_owned());
    details.insert("state".to_owned(), a.state.as_str().to_owned());
    details.insert("protected".to_owned(), a.protected.to_string());
    details.insert("managed".to_owned(), a.managed.to_string());
    if !a.validated_hardware.is_empty() {
        details.insert(
            "validated_hardware".to_owned(),
            a.validated_hardware
                .iter()
                .map(|h| h.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        );
    }
    if let Some(at) = a.captured_at {
        details.insert("captured_at".to_owned(), at.to_rfc3339());
    }
    let description = [
        a.application.as_deref(),
        a.application_version.as_deref(),
        a.os.as_deref(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ");
    CatalogSummary {
        kind: EntityKind::Artifact,
        name: a.provider_id.clone(),
        version: None,
        description,
        tags,
        details,
    }
}

/// Add what makes an artifact usable as an inference snap appliance.
fn describe_appliance(
    summary: &mut CatalogSummary,
    record: &crate::inference_build::ApplianceRecord,
) {
    let Some(meta) = &record.artifact else {
        return;
    };
    let model = meta.model.as_deref().unwrap_or("unknown model");
    summary.description = format!(
        "inference snap appliance {}: snap {} serving {model} behind an authenticated \
         OpenAI-compatible endpoint ({}); {}",
        record.name,
        meta.snap,
        if record.manifest.tls() {
            "HTTPS, port 443"
        } else {
            "HTTP, port 80"
        },
        if record.state == crate::inference_build::ApplianceState::Validated {
            "validated by a restore"
        } else {
            "NOT validated by a restore"
        }
    );
    for tag in [
        "inference",
        "inference-snap-appliance",
        record.name.as_str(),
        meta.snap.as_str(),
        meta.snapshot_name.as_str(),
        record.state.as_str(),
    ] {
        if !summary.tags.iter().any(|t| t == tag) {
            summary.tags.push(tag.to_owned());
        }
    }
    let details = &mut summary.details;
    details.insert("appliance".to_owned(), record.name.clone());
    details.insert(
        "appliance_state".to_owned(),
        record.state.as_str().to_owned(),
    );
    details.insert("snapshot_name".to_owned(), meta.snapshot_name.clone());
    details.insert("snap".to_owned(), meta.snap.clone());
    details.insert("model".to_owned(), model.to_owned());
    if let Some(engine) = &meta.engine {
        details.insert("engine".to_owned(), engine.clone());
    }
    if let Some(gpu) = &meta.gpu_name {
        details.insert("gpu".to_owned(), gpu.clone());
    }
    if !meta.potential_hardware.is_empty() {
        details.insert(
            "potential_hardware".to_owned(),
            meta.potential_hardware.join(", "),
        );
    }
    details.insert(
        "deploy".to_owned(),
        format!(
            "scaleway-client inference-snap deploy --artifact {} (MCP: inference_snap_deploy)",
            record.name
        ),
    );
}

fn candidates_text(candidates: &[CatalogCandidate]) -> String {
    candidates
        .iter()
        .map(|c| match &c.zone {
            Some(zone) => format!("{} ({zone})", c.commercial_type),
            None => c.commercial_type.as_str().to_owned(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn summary(manifest: &Manifest) -> CatalogSummary {
    let mut details = BTreeMap::new();
    match manifest {
        Manifest::Hardware(h) => {
            details.insert("candidates".to_owned(), candidates_text(&h.candidates));
            if let Some(model) = &h.requirements.gpu_model {
                details.insert("gpu_model".to_owned(), model.clone());
            }
            if let Some(n) = h.requirements.min_gpus {
                details.insert("min_gpus".to_owned(), n.to_string());
            }
            if let Some(price) = &h.max_hourly_price {
                details.insert("max_hourly_price".to_owned(), price.to_string());
            }
        }
        Manifest::Application(a) => {
            if let Some(recipe) = &a.install.recipe {
                details.insert(
                    "recipe".to_owned(),
                    format!("{}@{}", recipe.name, recipe.version),
                );
            }
            if !a.install.containers.is_empty() {
                details.insert(
                    "containers".to_owned(),
                    a.install
                        .containers
                        .iter()
                        .map(|c| c.image.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                );
            }
            if !a.endpoints.is_empty() {
                details.insert(
                    "endpoints".to_owned(),
                    a.endpoints
                        .iter()
                        .map(|e| format!("{}:{}", e.name, e.port))
                        .collect::<Vec<_>>()
                        .join(", "),
                );
            }
        }
        Manifest::Service(s) => {
            match &s.hardware {
                Some(h) => details.insert("hardware".to_owned(), h.to_string()),
                None => details.insert("candidates".to_owned(), candidates_text(&s.candidates)),
            };
            if let Some(app) = &s.application {
                details.insert("application".to_owned(), app.to_string());
            }
            details.insert(
                "suspend_mode".to_owned(),
                s.policy.suspend_mode.as_str().to_owned(),
            );
        }
        Manifest::Budget(b) => {
            details.insert("scope".to_owned(), b.scope.to_string());
            if !b.limits.is_empty() {
                details.insert(
                    "limits".to_owned(),
                    b.limits
                        .iter()
                        .map(|l| format!("{} {} per {}", l.amount, l.currency.as_str(), l.window))
                        .collect::<Vec<_>>()
                        .join(", "),
                );
            }
        }
    }
    CatalogSummary {
        kind: manifest.kind(),
        name: manifest.name().to_owned(),
        version: Some(manifest.version().clone()),
        description: manifest.description().to_owned(),
        tags: manifest.tags().to_vec(),
        details,
    }
}

fn matches(summary: &CatalogSummary, terms: &[String], tags: &[String]) -> bool {
    let has_tags = tags.iter().all(|wanted| {
        summary
            .tags
            .iter()
            .any(|tag| tag.eq_ignore_ascii_case(wanted))
    });
    if !has_tags {
        return false;
    }
    let mut haystack = format!("{} {}", summary.name, summary.description);
    for tag in &summary.tags {
        haystack.push(' ');
        haystack.push_str(tag);
    }
    for value in summary.details.values() {
        haystack.push(' ');
        haystack.push_str(value);
    }
    let haystack = haystack.to_lowercase();
    terms.iter().all(|term| haystack.contains(term.as_str()))
}

impl Catalog {
    pub fn new(ports: Ports, io: Arc<dyn ManifestIo>) -> Self {
        Self { ports, io }
    }

    // --- parsing ------------------------------------------------------------

    /// Parse and validate one manifest. Local file references are left as
    /// written; see [`Catalog::resolve_files`].
    pub fn parse(&self, text: &str, format: ManifestFormat, origin: &str) -> AppResult<Manifest> {
        if text.len() > MAX_MANIFEST_BYTES {
            return Err(AppError::usage(format!("{origin}: larger than 1 MiB")));
        }
        let value: serde_json::Value = match format {
            ManifestFormat::Toml => self
                .io
                .toml_to_json(text)
                .map_err(|e| AppError::usage(format!("{origin}: {e}")))?,
            ManifestFormat::Json => {
                serde_json::from_str(text).map_err(|e| AppError::usage(format!("{origin}: {e}")))?
            }
        };
        let kind = value
            .get("kind")
            .and_then(|k| k.as_str())
            .ok_or_else(|| AppError::usage(format!("{origin}: kind is missing")))?;
        match EntityKind::parse(kind) {
            Ok(EntityKind::Artifact) | Err(_) => {
                return Err(AppError::usage(format!(
                    "{origin}: {}",
                    CatalogError::Kind(kind.to_owned())
                )));
            }
            Ok(_) => {}
        }
        // Errors name keys and types. They never echo manifest values.
        let manifest: Manifest = serde_json::from_value(value)
            .map_err(|e| AppError::usage(format!("{origin}: {}", sanitize(&e.to_string()))))?;
        manifest
            .validate()
            .map_err(|e| AppError::usage(format!("{origin}: {e}")))?;
        Ok(manifest)
    }

    /// Read the local files an application refers to, relative to
    /// `base_dir`, and embed their content. With no `base_dir` a manifest
    /// that refers to a file is refused.
    pub async fn resolve_files(
        &self,
        manifest: Manifest,
        base_dir: Option<&Path>,
    ) -> AppResult<Manifest> {
        let Manifest::Application(mut app) = manifest else {
            return Ok(manifest);
        };
        if !app.has_unresolved_files() {
            return Ok(Manifest::Application(app));
        }
        let Some(base) = base_dir else {
            return Err(AppError::usage(format!(
                "application {} refers to local files; register it from a manifest file, or inline the content",
                app.name
            )));
        };
        for step in &mut app.install.steps {
            let Some(script) = step.script.take() else {
                continue;
            };
            let path = local_path(base, &script, "install.steps.script")?;
            step.run = Some(self.read_text(&path).await?);
        }
        for file in &mut app.install.files {
            if file.content.is_some() {
                continue;
            }
            let Some(source) = &file.source else { continue };
            let path = local_path(base, source, "install.files.source")?;
            file.content = Some(self.read_text(&path).await?);
            file.source = Some(
                self.io
                    .absolute(&path)
                    .map_err(AppError::usage)?
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        app.validate().map_err(invalid)?;
        Ok(Manifest::Application(app))
    }

    async fn read_text(&self, path: &Path) -> AppResult<String> {
        let bytes = self
            .io
            .read(path, MAX_EMBEDDED_BYTES)
            .await
            .map_err(AppError::usage)?;
        String::from_utf8(bytes).map_err(|_| {
            AppError::usage(format!(
                "{} is not UTF-8 text; only text files can be embedded in an application",
                path.display()
            ))
        })
    }

    /// Read, parse and resolve one manifest file. Nothing is stored.
    pub async fn load(&self, path: &Path) -> AppResult<Manifest> {
        let origin = path.display().to_string();
        let bytes = self
            .io
            .read(path, MAX_MANIFEST_BYTES)
            .await
            .map_err(AppError::usage)?;
        let text = String::from_utf8(bytes)
            .map_err(|_| AppError::usage(format!("{origin}: not UTF-8 text")))?;
        let manifest = self.parse(&text, ManifestFormat::of(path), &origin)?;
        let base = path.parent().filter(|p| !p.as_os_str().is_empty());
        self.resolve_files(manifest, Some(base.unwrap_or(Path::new("."))))
            .await
            .map_err(|mut e| {
                e.message = format!("{origin}: {}", e.message);
                e
            })
    }

    // --- storage helpers ------------------------------------------------------

    async fn documents<T: DeserializeOwned>(&self, kind: &str) -> AppResult<Vec<(String, T)>> {
        self.ports
            .catalog
            .list_documents(kind)
            .await
            .map_err(store_error)?
            .into_iter()
            .map(|(key, json)| {
                serde_json::from_str::<T>(&json)
                    .map(|value| (key.clone(), value))
                    .map_err(|e| corrupt(kind, &key, e))
            })
            .collect()
    }

    async fn document<T: DeserializeOwned>(&self, kind: &str, key: &str) -> AppResult<Option<T>> {
        self.ports
            .catalog
            .get_document(kind, key)
            .await
            .map_err(store_error)?
            .map(|json| serde_json::from_str::<T>(&json).map_err(|e| corrupt(kind, key, e)))
            .transpose()
    }

    /// Versions of `name` stored under `kind`, ascending.
    async fn versions(&self, kind: EntityKind, name: &str) -> AppResult<Vec<Version>> {
        let prefix = format!("{name}@");
        let mut versions: Vec<Version> = self
            .ports
            .catalog
            .list_documents(document_kind(kind)?)
            .await
            .map_err(store_error)?
            .into_iter()
            .filter_map(|(key, _)| {
                key.strip_prefix(&prefix)
                    .and_then(|v| Version::parse(v).ok())
            })
            .collect();
        versions.sort();
        Ok(versions)
    }

    /// The exact `name@version` a reference means now: the given version,
    /// or the highest one stored.
    pub async fn resolve(&self, kind: EntityKind, reference: &CatalogRef) -> AppResult<CatalogRef> {
        let version = match &reference.version {
            Some(v) => v.clone(),
            None => self
                .versions(kind, &reference.name)
                .await?
                .pop()
                .ok_or_else(|| {
                    AppError::usage(format!("{kind} {} is not in the catalog", reference.name))
                })?,
        };
        Ok(CatalogRef::exact(&reference.name, &version))
    }

    async fn entity<T: DeserializeOwned>(
        &self,
        kind: EntityKind,
        reference: &CatalogRef,
    ) -> AppResult<T> {
        let exact = self.resolve(kind, reference).await?;
        let key = exact.to_string();
        self.document(document_kind(kind)?, &key)
            .await?
            .ok_or_else(|| AppError::usage(format!("{kind} {key} is not in the catalog")))
    }

    pub async fn hardware(&self, reference: &CatalogRef) -> AppResult<HardwareProfile> {
        self.entity(EntityKind::Hardware, reference).await
    }

    pub async fn application(&self, reference: &CatalogRef) -> AppResult<ApplicationDef> {
        self.entity(EntityKind::Application, reference).await
    }

    pub async fn service(&self, reference: &CatalogRef) -> AppResult<ServiceDef> {
        self.entity(EntityKind::Service, reference).await
    }

    async fn budget_by_name(&self, name: &str) -> AppResult<Option<BudgetPolicy>> {
        Ok(self
            .documents::<BudgetPolicy>(BUDGET_POLICY_KIND)
            .await?
            .into_iter()
            .map(|(_, policy)| policy)
            .find(|policy| policy.name == name))
    }

    /// One entity. An unversioned reference means the highest version. For
    /// an artifact the reference name is its provider ID; for a budget, the
    /// policy name.
    pub async fn get(&self, kind: EntityKind, reference: &str) -> AppResult<CatalogItem> {
        if kind == EntityKind::Artifact {
            return self
                .ports
                .catalog
                .get_artifact(reference)
                .await
                .map_err(store_error)?
                .map(CatalogItem::Artifact)
                .ok_or_else(|| {
                    AppError::usage(format!("artifact {reference} is not in the catalog"))
                });
        }
        let reference = CatalogRef::parse(reference).map_err(invalid)?;
        Ok(match kind {
            EntityKind::Hardware => CatalogItem::Hardware(self.hardware(&reference).await?),
            EntityKind::Application => {
                CatalogItem::Application(self.application(&reference).await?)
            }
            EntityKind::Service => CatalogItem::Service(self.service(&reference).await?),
            EntityKind::Budget | EntityKind::Artifact => {
                CatalogItem::Budget(self.budget_by_name(&reference.name).await?.ok_or_else(
                    || AppError::usage(format!("budget {} is not in the catalog", reference.name)),
                )?)
            }
        })
    }

    // --- registration ---------------------------------------------------------

    /// References of a service that must resolve, and notes that do not
    /// block registration.
    async fn check_references(&self, manifest: &Manifest) -> AppResult<Vec<String>> {
        let mut notes = Vec::new();
        match manifest {
            Manifest::Service(service) => {
                let what = format!("service {}", service.name);
                if let Some(hardware) = &service.hardware {
                    let profile = self
                        .hardware(hardware)
                        .await
                        .map_err(|e| AppError::usage(format!("{what}: {}", e.message)))?;
                    // A snapshot or artifact base is zonal (INV-7).
                    if !matches!(service.base.source(), Some(ServiceBaseSource::Image(_)))
                        && profile.candidates.iter().any(|c| c.zone.is_some())
                    {
                        return Err(AppError::usage(format!(
                            "{what}: hardware {hardware} lists zones, which is allowed only when the service boots from an image label"
                        )));
                    }
                }
                if let Some(application) = &service.application {
                    let app = self
                        .application(application)
                        .await
                        .map_err(|e| AppError::usage(format!("{what}: {}", e.message)))?;
                    if let Some(chat) = &service.chat {
                        let endpoint = match &chat.endpoint {
                            Some(name) => app.endpoints.iter().find(|e| &e.name == name),
                            None => app.chat_endpoint(),
                        };
                        match endpoint {
                            None => {
                                return Err(AppError::usage(format!(
                                    "{what}: chat needs an openai endpoint in application {application}"
                                )));
                            }
                            Some(e) if e.scheme == Scheme::Http && !chat.allow_plain_http => {
                                return Err(AppError::usage(format!(
                                    "{what}: endpoint {} uses plain HTTP; set chat.allow_plain_http = true to accept that token and content travel unencrypted",
                                    e.name
                                )));
                            }
                            Some(_) => {}
                        }
                    }
                } else if service.chat.is_some() {
                    return Err(AppError::usage(format!(
                        "{what}: chat needs an application with an openai endpoint"
                    )));
                }
                if let Some(ServiceBaseSource::Artifact(id)) = service.base.source() {
                    let artifact = self
                        .ports
                        .catalog
                        .get_artifact(&id)
                        .await
                        .map_err(store_error)?
                        .ok_or_else(|| {
                            AppError::usage(format!("{what}: artifact {id} is not in the catalog"))
                        })?;
                    if artifact.state != ArtifactState::Available {
                        return Err(AppError::usage(format!(
                            "{what}: artifact {id} is {}, not available",
                            artifact.state.as_str()
                        )));
                    }
                }
                if service.ssh.is_none() && service.application.is_some() {
                    notes.push(
                        "no [ssh] section: the application cannot be installed or checked on the guest"
                            .to_owned(),
                    );
                }
            }
            Manifest::Application(app) => {
                if let Some(recipe) = &app.install.recipe {
                    match self.ports.installers.get(&recipe.name, &recipe.version) {
                        Some(installer) => {
                            let descriptor = installer.descriptor();
                            for secret in &descriptor.secret_refs {
                                if !app.secret_env.contains_key(secret) {
                                    notes.push(format!(
                                        "recipe {} needs the secret reference {secret} in [secret_env]",
                                        recipe.name
                                    ));
                                }
                            }
                        }
                        None => notes.push(format!(
                            "recipe {}@{} is not known to this build",
                            recipe.name, recipe.version
                        )),
                    }
                }
            }
            Manifest::Hardware(_) | Manifest::Budget(_) => {}
        }
        Ok(notes)
    }

    /// What `register` would do with a self-contained manifest.
    async fn plan(&self, manifest: &Manifest) -> AppResult<(String, RegisterOutcome, String)> {
        manifest.validate().map_err(invalid)?;
        if let Manifest::Application(app) = manifest
            && app.has_unresolved_files()
        {
            return Err(AppError::usage(format!(
                "application {} still refers to local files; load it with Catalog::load or resolve_files first",
                app.name
            )));
        }
        let kind = document_kind(manifest.kind())?;
        let key = manifest.key();
        let json = match manifest {
            Manifest::Hardware(e) => serde_json::to_string(e),
            Manifest::Application(e) => serde_json::to_string(e),
            Manifest::Service(e) => serde_json::to_string(e),
            Manifest::Budget(e) => serde_json::to_string(e),
        }
        .map_err(|e| AppError::failure(e.to_string()))?;
        let same = match manifest {
            Manifest::Hardware(e) => self
                .document::<HardwareProfile>(kind, &key)
                .await?
                .map(|s| &s == e),
            Manifest::Application(e) => self
                .document::<ApplicationDef>(kind, &key)
                .await?
                .map(|s| &s == e),
            Manifest::Service(e) => self
                .document::<ServiceDef>(kind, &key)
                .await?
                .map(|s| &s == e),
            Manifest::Budget(e) => self
                .document::<BudgetPolicy>(kind, &key)
                .await?
                .map(|s| &s == e),
        };
        let outcome = match (same, manifest) {
            (None, _) => RegisterOutcome::Created,
            (Some(true), _) => RegisterOutcome::Unchanged,
            // A budget policy is configuration, not a versioned artifact.
            (Some(false), Manifest::Budget(_)) => RegisterOutcome::Updated,
            (Some(false), _) => {
                return Err(AppError::usage(format!(
                    "{} {key} is already registered with different content; a stored name@version is immutable, register a new version instead",
                    manifest.kind()
                )));
            }
        };
        if let Manifest::Budget(policy) = manifest
            && let Some(other) = self.budget_by_name(&policy.name).await?
            && other.scope != policy.scope
        {
            return Err(AppError::usage(format!(
                "budget name {} is already used by the policy for scope {}",
                policy.name, other.scope
            )));
        }
        Ok((key, outcome, json))
    }

    /// Validate without writing: the entity itself, then its references.
    pub async fn validate(&self, manifest: &Manifest) -> AppResult<ValidationReport> {
        let (key, would, _) = self.plan(manifest).await?;
        let notes = self.check_references(manifest).await?;
        Ok(ValidationReport {
            kind: manifest.kind(),
            name: manifest.name().to_owned(),
            version: manifest.version().clone(),
            key,
            would,
            notes,
        })
    }

    pub async fn validate_file(&self, path: &Path) -> AppResult<ValidationReport> {
        let manifest = self.load(path).await?;
        self.validate(&manifest).await
    }

    /// Store a self-contained manifest. Identical content is a no-op;
    /// different content under a stored `name@version` is refused.
    pub async fn register(&self, manifest: &Manifest, actor: &str) -> AppResult<Registered> {
        let (key, outcome, json) = self.plan(manifest).await?;
        self.check_references(manifest).await?;
        let kind = manifest.kind();
        if outcome != RegisterOutcome::Unchanged {
            let now = self.ports.clock.now();
            self.ports
                .catalog
                .put_document(document_kind(kind)?, &key, &json, now)
                .await
                .map_err(store_error)?;
            let entry = AuditEntry::new(
                now,
                actor,
                "catalog.register",
                &format!("{kind}/{key}"),
                "done",
            )
            .with_detail(&serde_json::json!({ "outcome": outcome }));
            self.ports
                .catalog
                .append_audit(&entry)
                .await
                .map_err(store_error)?;
        }
        Ok(Registered {
            kind,
            name: manifest.name().to_owned(),
            version: manifest.version().clone(),
            key,
            outcome,
        })
    }

    pub async fn register_file(&self, path: &Path, actor: &str) -> AppResult<Registered> {
        let manifest = self.load(path).await?;
        self.register(&manifest, actor).await
    }

    /// Register manifest text. `base_dir` is where local file references
    /// are read from; without it they are refused.
    pub async fn register_text(
        &self,
        text: &str,
        format: ManifestFormat,
        base_dir: Option<&Path>,
        actor: &str,
    ) -> AppResult<Registered> {
        let manifest = self.parse(text, format, "manifest")?;
        let manifest = self.resolve_files(manifest, base_dir).await?;
        self.register(&manifest, actor).await
    }

    // --- listing and search -----------------------------------------------------

    async fn manifests(&self, kind: EntityKind) -> AppResult<Vec<Manifest>> {
        let doc = document_kind(kind)?;
        let mut all: Vec<Manifest> = match kind {
            EntityKind::Hardware => self
                .documents::<HardwareProfile>(doc)
                .await?
                .into_iter()
                .map(|(_, e)| Manifest::Hardware(e))
                .collect(),
            EntityKind::Application => self
                .documents::<ApplicationDef>(doc)
                .await?
                .into_iter()
                .map(|(_, e)| Manifest::Application(e))
                .collect(),
            EntityKind::Service => self
                .documents::<ServiceDef>(doc)
                .await?
                .into_iter()
                .map(|(_, e)| Manifest::Service(e))
                .collect(),
            EntityKind::Budget | EntityKind::Artifact => self
                .documents::<BudgetPolicy>(doc)
                .await?
                .into_iter()
                .map(|(_, e)| Manifest::Budget(e))
                .collect(),
        };
        all.sort_by(|a, b| (a.name(), a.version()).cmp(&(b.name(), b.version())));
        Ok(all)
    }

    /// Every stored entity of `kind`, every version, sorted by name then
    /// version. `None` lists all five kinds.
    pub async fn list(&self, kind: Option<EntityKind>) -> AppResult<Vec<CatalogSummary>> {
        let kinds: Vec<EntityKind> = match kind {
            Some(k) => vec![k],
            None => EntityKind::ALL.to_vec(),
        };
        let mut out = Vec::new();
        for kind in kinds {
            if kind == EntityKind::Artifact {
                let artifacts = self
                    .ports
                    .catalog
                    .list_artifacts()
                    .await
                    .map_err(store_error)?;
                // An artifact that is the snapshot of an inference snap
                // appliance is listed as such, so that a search for the
                // snap, the model or "inference" finds it.
                let appliances: Vec<crate::inference_build::ApplianceRecord> = self
                    .ports
                    .catalog
                    .list_documents(crate::inference_build::DOC_KIND)
                    .await
                    .map_err(store_error)?
                    .into_iter()
                    .filter_map(|(_, json)| serde_json::from_str(&json).ok())
                    .collect();
                out.extend(artifacts.iter().map(|artifact| {
                    let mut summary = artifact_summary(artifact);
                    if let Some(record) = appliances.iter().find(|r| {
                        r.artifact
                            .as_ref()
                            .is_some_and(|a| a.snapshot_id == artifact.provider_id)
                    }) {
                        describe_appliance(&mut summary, record);
                    }
                    summary
                }));
            } else {
                out.extend(self.manifests(kind).await?.iter().map(summary));
            }
        }
        Ok(out)
    }

    /// Case-insensitive search. Every word of `query` must appear in the
    /// name, description, tags or details (for hardware: candidate types
    /// and GPU model; for artifacts: provenance). Every tag of `tags` must
    /// be present. Only the highest version of each name is returned; the
    /// `versions` detail lists the others. Deleted artifacts are left out.
    pub async fn search(
        &self,
        query: &str,
        kind: Option<EntityKind>,
        tags: &[String],
    ) -> AppResult<Vec<CatalogSummary>> {
        let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let mut latest: BTreeMap<(EntityKind, String), (CatalogSummary, Vec<String>)> =
            BTreeMap::new();
        for item in self.list(kind).await? {
            if item.kind == EntityKind::Artifact
                && item.details.get("state").map(String::as_str) == Some("deleted")
            {
                continue;
            }
            let id = (item.kind, item.name.clone());
            let version = item.version.as_ref().map(Version::to_string);
            match latest.get_mut(&id) {
                // `list` is sorted by version: the later item is the higher one.
                Some((kept, versions)) => {
                    versions.extend(version);
                    *kept = item;
                }
                None => {
                    latest.insert(id, (item, version.into_iter().collect()));
                }
            }
        }
        Ok(latest
            .into_values()
            .map(|(mut item, versions)| {
                if versions.len() > 1 {
                    item.details
                        .insert("versions".to_owned(), versions.join(", "));
                }
                item
            })
            .filter(|item| matches(item, &terms, tags))
            .collect())
    }

    // --- removal ----------------------------------------------------------------

    /// Non-destroyed service instances.
    async fn live_instances(&self) -> AppResult<Vec<ServiceInstance>> {
        Ok(self
            .documents::<ServiceInstance>(SERVICE_INSTANCE_KIND)
            .await?
            .into_iter()
            .map(|(_, instance)| instance)
            .filter(|instance| !instance.state.is_terminal())
            .collect())
    }

    /// Remove one `name@version` (an unversioned reference means the
    /// highest version). Refused while a non-destroyed service instance or
    /// another catalog entry refers to it.
    pub async fn remove(
        &self,
        kind: EntityKind,
        reference: &str,
        actor: &str,
    ) -> AppResult<Removed> {
        let key = match kind {
            EntityKind::Artifact => {
                return Err(AppError::usage(
                    "artifacts are removed with the artifact delete flow, which plans first and never touches a protected artifact",
                ));
            }
            EntityKind::Budget => {
                let reference = CatalogRef::parse(reference).map_err(invalid)?;
                self.budget_by_name(&reference.name)
                    .await?
                    .ok_or_else(|| {
                        AppError::usage(format!("budget {} is not in the catalog", reference.name))
                    })?
                    .scope
                    .to_string()
            }
            EntityKind::Hardware | EntityKind::Application | EntityKind::Service => {
                let reference = CatalogRef::parse(reference).map_err(invalid)?;
                let exact = self.resolve(kind, &reference).await?;
                let key = exact.to_string();
                let version = exact.version.clone().unwrap_or_else(Version::initial);
                let mut users = Vec::new();
                if kind == EntityKind::Service {
                    for instance in self.live_instances().await? {
                        if instance.service_name == exact.name
                            && instance.service_version == version
                        {
                            users.push(format!(
                                "service instance {} ({})",
                                instance.id, instance.state
                            ));
                        }
                    }
                } else {
                    let remaining = self
                        .versions(kind, &exact.name)
                        .await?
                        .into_iter()
                        .filter(|v| v != &version)
                        .count();
                    for service in self.documents::<ServiceDef>("catalog.service").await? {
                        let reference = match kind {
                            EntityKind::Hardware => &service.1.hardware,
                            _ => &service.1.application,
                        };
                        let Some(r) = reference else { continue };
                        let pinned = r.version.as_ref() == Some(&version);
                        // An unversioned reference is satisfied by any
                        // version that stays.
                        let last = r.version.is_none() && remaining == 0;
                        if r.name == exact.name && (pinned || last) {
                            users.push(format!("service {}", service.0));
                        }
                    }
                }
                if !users.is_empty() {
                    return Err(AppError::policy(format!(
                        "{kind} {key} is still referenced by {}; remove or destroy those first",
                        users.join(", ")
                    )));
                }
                key
            }
        };
        let removed = self
            .ports
            .catalog
            .delete_document(document_kind(kind)?, &key)
            .await
            .map_err(store_error)?;
        if !removed {
            return Err(AppError::usage(format!(
                "{kind} {key} is not in the catalog"
            )));
        }
        let entry = AuditEntry::new(
            self.ports.clock.now(),
            actor,
            "catalog.remove",
            &format!("{kind}/{key}"),
            "done",
        );
        self.ports
            .catalog
            .append_audit(&entry)
            .await
            .map_err(store_error)?;
        Ok(Removed { kind, key })
    }

    // --- export and import --------------------------------------------------------

    /// Write one TOML file per stored entity into `dir`. If any target
    /// file exists nothing is written.
    pub async fn export(&self, dir: &Path) -> AppResult<Vec<PathBuf>> {
        let mut files = Vec::new();
        for kind in [
            EntityKind::Hardware,
            EntityKind::Application,
            EntityKind::Service,
            EntityKind::Budget,
        ] {
            for manifest in self.manifests(kind).await? {
                let name = match &manifest {
                    Manifest::Budget(b) => format!("budget-{}.toml", b.name),
                    other => format!("{kind}-{}-{}.toml", other.name(), other.version()),
                };
                let value = serde_json::to_value(&manifest)
                    .map_err(|e| AppError::failure(e.to_string()))?;
                let text = self.io.json_to_toml(&value).map_err(AppError::failure)?;
                files.push((dir.join(name), text));
            }
        }
        for (path, _) in &files {
            if self.io.exists(path).await {
                return Err(AppError::usage(format!(
                    "{} already exists; export never overwrites a file",
                    path.display()
                )));
            }
        }
        self.io
            .create_dir_all(dir)
            .await
            .map_err(AppError::failure)?;
        let mut written = Vec::new();
        for (path, text) in files {
            self.io
                .write_new(&path, &text)
                .await
                .map_err(AppError::failure)?;
            written.push(path);
        }
        Ok(written)
    }

    /// Register one manifest file, or every `.toml` and `.json` file
    /// directly inside a directory. Hardware and applications are
    /// registered before the services that refer to them. Every file is
    /// parsed before anything is stored.
    pub async fn import(&self, path: &Path, actor: &str) -> AppResult<Vec<Registered>> {
        let files: Vec<PathBuf> = if self.io.is_dir(path).await {
            self.io
                .list_files(path)
                .await
                .map_err(AppError::usage)?
                .into_iter()
                .filter(|p| {
                    matches!(
                        p.extension().and_then(|e| e.to_str()),
                        Some(ext) if ext.eq_ignore_ascii_case("toml") || ext.eq_ignore_ascii_case("json")
                    )
                })
                .collect()
        } else {
            vec![path.to_path_buf()]
        };
        if files.is_empty() {
            return Err(AppError::usage(format!(
                "{} has no .toml or .json manifest",
                path.display()
            )));
        }
        let mut manifests = Vec::new();
        for file in &files {
            manifests.push((self.load(file).await?, file.display().to_string()));
        }
        let order = |m: &Manifest| match m {
            Manifest::Hardware(_) => 0,
            Manifest::Application(_) => 1,
            Manifest::Service(_) => 2,
            Manifest::Budget(_) => 3,
        };
        manifests.sort_by_key(|(m, _)| order(m));
        let mut registered = Vec::new();
        for (manifest, origin) in &manifests {
            registered.push(self.register(manifest, actor).await.map_err(|mut e| {
                e.message = format!("{origin}: {}", e.message);
                e
            })?);
        }
        Ok(registered)
    }
}
