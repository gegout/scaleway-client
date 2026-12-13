//! Small fakes for the non-cloud ports.

use async_trait::async_trait;
use scwc_adapters_local::SqliteStore;
use scwc_application::ports::*;
use scwc_application::records::*;
use scwc_domain::*;
use secrecy::SecretString;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

// --- clock ----------------------------------------------------------------------

/// A clock that advances only when something sleeps. Sleeping is instant.
pub struct FakeClock {
    now: AtomicI64,
    pub slept_secs: AtomicU64,
}

impl FakeClock {
    pub fn new(start: i64) -> Self {
        Self {
            now: AtomicI64::new(start),
            slept_secs: AtomicU64::new(0),
        }
    }
    pub fn advance(&self, secs: i64) {
        self.now.fetch_add(secs, Ordering::SeqCst);
    }
}

#[async_trait]
impl Clock for FakeClock {
    fn now(&self) -> Timestamp {
        Timestamp(self.now.load(Ordering::SeqCst))
    }
    async fn sleep(&self, secs: u64) {
        self.now
            .fetch_add(i64::try_from(secs).unwrap_or(i64::MAX), Ordering::SeqCst);
        self.slept_secs.fetch_add(secs, Ordering::SeqCst);
        tokio::task::yield_now().await;
    }
    fn jitter_ms(&self, _max_ms: u64) -> u64 {
        0
    }
    async fn sleep_ms(&self, _ms: u64) {
        tokio::task::yield_now().await;
    }
}

// --- progress ---------------------------------------------------------------------

#[derive(Default)]
pub struct RecordingProgress {
    pub events: Mutex<Vec<ProgressEvent>>,
}

impl RecordingProgress {
    pub fn text(&self) -> String {
        lock(&self.events)
            .iter()
            .map(|e| format!("{}: {}", e.phase, e.message))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl ProgressSink for RecordingProgress {
    fn emit(&self, event: ProgressEvent) {
        lock(&self.events).push(event);
    }
}

// --- credentials ------------------------------------------------------------------

#[derive(Default)]
pub struct FakeCredentials {
    secrets: Mutex<BTreeMap<String, String>>,
}

impl FakeCredentials {
    pub fn with(self, reference: &str, value: &str) -> Self {
        lock(&self.secrets).insert(reference.to_owned(), value.to_owned());
        self
    }
}

#[async_trait]
impl CredentialStore for FakeCredentials {
    async fn resolve(&self, reference: &str) -> Result<SecretString, CredentialError> {
        lock(&self.secrets)
            .get(reference)
            .map(|v| SecretString::from(v.clone()))
            .ok_or_else(|| CredentialError::NotFound(reference.to_owned()))
    }

    /// Deterministic: the n-th generated key ends in n, so a test can tell
    /// two keys of the same name apart.
    async fn generate(&self, name: &str) -> Result<SecretString, CredentialError> {
        let mut secrets = lock(&self.secrets);
        let n = secrets
            .get("generated-count")
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0)
            + 1;
        secrets.insert("generated-count".to_owned(), n.to_string());
        let key = format!("scwc-test-generated-key-{n:04}");
        secrets.insert(format!("{GENERATED_SCHEME}{name}"), key.clone());
        Ok(SecretString::from(key))
    }

    async fn forget(&self, name: &str) -> Result<(), CredentialError> {
        lock(&self.secrets).remove(&format!("{GENERATED_SCHEME}{name}"));
        Ok(())
    }
}

// --- inference --------------------------------------------------------------------

pub fn inference_error(kind: InferenceErrorKind, message: &str) -> InferenceError {
    InferenceError {
        kind,
        message: message.to_owned(),
        partial: String::new(),
        retry_after_secs: None,
    }
}

/// An appliance as seen from outside: an authenticated public port and
/// ports that must not answer.
#[derive(Debug, Clone)]
pub struct ApplianceSim {
    pub public_port: u16,
    pub model: String,
    /// The public port answers without a token (a broken proxy).
    pub accept_anonymous: bool,
    /// Other ports that answer from outside (a broken firewall).
    pub open_ports: Vec<u16>,
    /// The public port serves this self-signed certificate: a request that
    /// does not trust exactly it fails, as a TLS handshake would.
    pub certificate: Option<String>,
}

/// Scripted OpenAI-compatible endpoint.
pub struct FakeInference {
    /// When set, `list_models` answers by port and token instead of by the
    /// scripted queue.
    pub appliance: Mutex<Option<ApplianceSim>>,
    /// Responses for successive `list_models` calls; the last one repeats.
    pub models: Mutex<VecDeque<Result<Vec<String>, InferenceError>>>,
    /// Responses for successive `chat_stream` calls; the last one repeats.
    pub chats: Mutex<VecDeque<Result<Vec<String>, InferenceError>>>,
    pub requests: Mutex<Vec<ChatRequest>>,
    pub tokens_seen: Mutex<Vec<bool>>,
    pub models_calls: AtomicU64,
}

impl FakeInference {
    pub fn healthy(model: &str) -> Self {
        Self {
            appliance: Mutex::new(None),
            models: Mutex::new(VecDeque::from([Ok(vec![model.to_owned()])])),
            chats: Mutex::new(VecDeque::from([Ok(vec![
                "rea".to_owned(),
                "dy".to_owned(),
            ])])),
            requests: Mutex::new(Vec::new()),
            tokens_seen: Mutex::new(Vec::new()),
            models_calls: AtomicU64::new(0),
        }
    }
    pub fn set_appliance(&self, sim: Option<ApplianceSim>) {
        *lock(&self.appliance) = sim;
    }
    pub fn set_models(&self, responses: Vec<Result<Vec<String>, InferenceError>>) {
        *lock(&self.models) = responses.into();
    }
    pub fn set_chats(&self, responses: Vec<Result<Vec<String>, InferenceError>>) {
        *lock(&self.chats) = responses.into();
    }
    fn next<T: Clone>(q: &Mutex<VecDeque<T>>) -> Option<T> {
        let mut q = lock(q);
        if q.len() > 1 {
            q.pop_front()
        } else {
            q.front().cloned()
        }
    }
}

#[async_trait]
impl InferenceClient for FakeInference {
    async fn list_models(
        &self,
        endpoint: &InferenceEndpoint,
    ) -> Result<Vec<String>, InferenceError> {
        self.models_calls.fetch_add(1, Ordering::SeqCst);
        lock(&self.tokens_seen).push(endpoint.token.is_some());
        if let Some(sim) = lock(&self.appliance).clone() {
            let port = endpoint
                .base_url
                .rsplit(':')
                .next()
                .and_then(|rest| rest.split('/').next())
                .and_then(|p| p.parse::<u16>().ok());
            return match port {
                Some(p)
                    if p == sim.public_port
                        && sim.certificate.is_some()
                        && endpoint.trusted_certificate_pem != sim.certificate =>
                {
                    Err(inference_error(
                        InferenceErrorKind::Protocol,
                        "certificate verify failed: self-signed certificate",
                    ))
                }
                Some(p) if p == sim.public_port => {
                    if endpoint.token.is_some() || sim.accept_anonymous {
                        Ok(vec![sim.model.clone()])
                    } else {
                        Err(inference_error(
                            InferenceErrorKind::Unauthorized,
                            "401 Unauthorized",
                        ))
                    }
                }
                Some(p) if sim.open_ports.contains(&p) => Ok(vec![sim.model.clone()]),
                _ => Err(inference_error(
                    InferenceErrorKind::NotReady,
                    "connection refused",
                )),
            };
        }
        Self::next(&self.models)
            .unwrap_or_else(|| Err(inference_error(InferenceErrorKind::NotReady, "no script")))
    }

    async fn chat_stream(
        &self,
        _endpoint: &InferenceEndpoint,
        request: &ChatRequest,
        sink: &mut dyn ChunkSink,
        cancel: &CancellationToken,
    ) -> Result<ChatCompletion, InferenceError> {
        lock(&self.requests).push(request.clone());
        let script = Self::next(&self.chats)
            .unwrap_or_else(|| Err(inference_error(InferenceErrorKind::NotReady, "no script")));
        match script {
            Ok(chunks) => {
                let mut content = String::new();
                for chunk in chunks {
                    if cancel.is_cancelled() {
                        return Err(InferenceError {
                            kind: InferenceErrorKind::Cancelled,
                            message: "cancelled".to_owned(),
                            partial: content,
                            retry_after_secs: None,
                        });
                    }
                    sink.on_text(&chunk);
                    content.push_str(&chunk);
                    tokio::task::yield_now().await;
                }
                Ok(ChatCompletion {
                    content,
                    finish_reason: Some("stop".to_owned()),
                    usage: Some(ChatUsage {
                        prompt_tokens: Some(3),
                        completion_tokens: Some(2),
                        total_tokens: Some(5),
                    }),
                })
            }
            Err(e) => {
                if !e.partial.is_empty() {
                    sink.on_text(&e.partial);
                }
                Err(e)
            }
        }
    }
}

// --- guest ------------------------------------------------------------------------

/// An argv prefix and its queued responses.
type GuestScript = (Vec<String>, VecDeque<Result<GuestOutput, GuestError>>);

/// Mock guest (QA-03). Responses are matched by the longest argv prefix.
#[derive(Default)]
pub struct FakeGuest {
    responses: Mutex<Vec<GuestScript>>,
    pub commands: Mutex<Vec<GuestCommand>>,
    /// Everything uploaded, in order.
    pub uploads: Mutex<Vec<FakeUpload>>,
    /// Remote files a download can fetch, by remote path.
    downloads: Mutex<BTreeMap<String, Vec<u8>>>,
    /// `(remote path, max_bytes, sudo)` of every download attempt.
    pub download_requests: Mutex<Vec<(String, u64, bool)>>,
    /// Every tunnel opened, in order.
    pub tunnels: Mutex<Vec<FakeTunnelRecord>>,
    upload_error: Mutex<Option<GuestError>>,
    tunnel_error: Mutex<Option<GuestError>>,
    /// Commands and uploads in the order they reached the guest:
    /// `run <argv[0]> ...` or `upload <path>`.
    pub events: Mutex<Vec<String>>,
}

/// One file that reached the fake guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeUpload {
    pub path: String,
    pub mode: u32,
    pub bytes: Vec<u8>,
    pub sudo: bool,
}

impl FakeUpload {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

/// One tunnel opened on the fake guest.
#[derive(Debug, Clone)]
pub struct FakeTunnelRecord {
    pub spec: TunnelSpec,
    pub local_port: u16,
    pub closed: Arc<AtomicBool>,
}

struct FakeTunnel {
    local_port: u16,
    closed: Arc<AtomicBool>,
}

#[async_trait]
impl Tunnel for FakeTunnel {
    fn local_port(&self) -> u16 {
        self.local_port
    }
    async fn wait(&mut self) -> Result<(), GuestError> {
        // A fake tunnel ends only when it is closed.
        Ok(())
    }
    async fn close(&mut self) -> Result<(), GuestError> {
        self.closed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

impl Drop for FakeTunnel {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

pub fn guest_ok(stdout: &str) -> Result<GuestOutput, GuestError> {
    Ok(GuestOutput {
        exit_code: 0,
        stdout: stdout.to_owned(),
        stderr: String::new(),
    })
}

pub fn guest_exit(code: i32, stderr: &str) -> Result<GuestOutput, GuestError> {
    Ok(GuestOutput {
        exit_code: code,
        stdout: String::new(),
        stderr: stderr.to_owned(),
    })
}

impl FakeGuest {
    /// Queue responses for commands starting with `prefix`. The last
    /// response repeats.
    pub fn on(&self, prefix: &[&str], responses: Vec<Result<GuestOutput, GuestError>>) {
        let prefix: Vec<String> = prefix.iter().map(|s| (*s).to_owned()).collect();
        let mut all = lock(&self.responses);
        all.retain(|(p, _)| *p != prefix);
        all.push((prefix, responses.into()));
    }

    pub fn argvs(&self) -> Vec<Vec<String>> {
        lock(&self.commands)
            .iter()
            .map(|c| c.argv.clone())
            .collect()
    }

    pub fn ran(&self, prefix: &[&str]) -> usize {
        self.argvs()
            .iter()
            .filter(|a| a.len() >= prefix.len() && a.iter().zip(prefix).all(|(x, y)| x == y))
            .count()
    }

    /// Uploads whose remote path ends with `suffix`, oldest first.
    pub fn uploaded(&self, suffix: &str) -> Vec<FakeUpload> {
        lock(&self.uploads)
            .iter()
            .filter(|u| u.path.ends_with(suffix))
            .cloned()
            .collect()
    }

    /// Make `remote_path` downloadable with this content.
    pub fn serve_download(&self, remote_path: &str, bytes: &[u8]) {
        lock(&self.downloads).insert(remote_path.to_owned(), bytes.to_vec());
    }

    /// Fail every later upload with this error (`None`: uploads work again).
    pub fn fail_uploads(&self, error: Option<GuestError>) {
        *lock(&self.upload_error) = error;
    }

    /// Fail every later tunnel with this error (`None`: tunnels work again).
    pub fn fail_tunnels(&self, error: Option<GuestError>) {
        *lock(&self.tunnel_error) = error;
    }

    /// Tunnels that are open right now.
    pub fn open_tunnels(&self) -> usize {
        lock(&self.tunnels)
            .iter()
            .filter(|t| !t.closed.load(Ordering::SeqCst))
            .count()
    }

    /// Every string that reached the guest on a command line.
    pub fn all_arguments(&self) -> Vec<String> {
        self.argvs().into_iter().flatten().collect()
    }
}

fn fake_guest_error(message: &str) -> GuestError {
    GuestError {
        class: FailureClass::Configuration,
        message: message.to_owned(),
    }
}

#[async_trait]
impl GuestExecutor for FakeGuest {
    async fn run(
        &self,
        _target: &GuestTarget,
        command: &GuestCommand,
    ) -> Result<GuestOutput, GuestError> {
        lock(&self.commands).push(command.clone());
        lock(&self.events).push(format!("run {}", command.argv.join(" ")));
        let mut all = lock(&self.responses);
        let best = all
            .iter_mut()
            .filter(|(p, _)| {
                command.argv.len() >= p.len()
                    && command.argv.iter().zip(p.iter()).all(|(a, b)| a == b)
            })
            .max_by_key(|(p, _)| p.len());
        match best {
            Some((_, q)) => {
                if q.len() > 1 {
                    q.pop_front().unwrap_or_else(|| guest_ok(""))
                } else {
                    q.front().cloned().unwrap_or_else(|| guest_ok(""))
                }
            }
            // Unknown commands fail: a recipe must not rely on luck.
            None => Ok(GuestOutput {
                exit_code: 127,
                stdout: String::new(),
                stderr: format!("fake guest: no response scripted for {:?}", command.argv),
            }),
        }
    }

    async fn upload(
        &self,
        _target: &GuestTarget,
        content: GuestContent,
        remote_path: &str,
        mode: u32,
        sudo: bool,
    ) -> Result<(), GuestError> {
        if let Some(e) = lock(&self.upload_error).clone() {
            return Err(e);
        }
        let bytes = match content {
            GuestContent::Bytes(bytes) => bytes,
            GuestContent::LocalFile(path) => tokio::fs::read(&path)
                .await
                .map_err(|e| fake_guest_error(&format!("local file cannot be read: {e}")))?,
        };
        lock(&self.events).push(format!("upload {remote_path}"));
        lock(&self.uploads).push(FakeUpload {
            path: remote_path.to_owned(),
            mode,
            bytes,
            sudo,
        });
        Ok(())
    }

    async fn download(
        &self,
        _target: &GuestTarget,
        remote_path: &str,
        local_path: &std::path::Path,
        max_bytes: u64,
        sudo: bool,
    ) -> Result<u64, GuestError> {
        lock(&self.download_requests).push((remote_path.to_owned(), max_bytes, sudo));
        let bytes = lock(&self.downloads)
            .get(remote_path)
            .cloned()
            .ok_or_else(|| fake_guest_error("download failed on the guest: no such file"))?;
        if bytes.len() as u64 > max_bytes {
            return Err(fake_guest_error(&format!(
                "the remote file is larger than the limit of {max_bytes} bytes"
            )));
        }
        // Like the real adapter: never replace an existing local file.
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(local_path)
            .await
            .map_err(|e| fake_guest_error(&format!("cannot create the local file: {e}")))?;
        tokio::io::AsyncWriteExt::write_all(&mut file, &bytes)
            .await
            .map_err(|e| fake_guest_error(&format!("cannot write the local file: {e}")))?;
        tokio::io::AsyncWriteExt::flush(&mut file)
            .await
            .map_err(|e| fake_guest_error(&format!("cannot write the local file: {e}")))?;
        Ok(bytes.len() as u64)
    }

    async fn open_tunnel(
        &self,
        _target: &GuestTarget,
        spec: &TunnelSpec,
    ) -> Result<Box<dyn Tunnel>, GuestError> {
        if let Some(e) = lock(&self.tunnel_error).clone() {
            return Err(e);
        }
        let mut tunnels = lock(&self.tunnels);
        // Port 0 asks for any free port: the fake hands out 40000, 40001, ...
        let local_port = if spec.local_port == 0 {
            40_000 + u16::try_from(tunnels.len()).unwrap_or(0)
        } else {
            spec.local_port
        };
        let closed = Arc::new(AtomicBool::new(false));
        tunnels.push(FakeTunnelRecord {
            spec: spec.clone(),
            local_port,
            closed: closed.clone(),
        });
        Ok(Box::new(FakeTunnel { local_port, closed }))
    }
}

// --- installers -------------------------------------------------------------------

#[derive(Default)]
pub struct StaticInstallers {
    recipes: Vec<Arc<dyn Installer>>,
}

impl StaticInstallers {
    pub fn with(mut self, recipe: Arc<dyn Installer>) -> Self {
        self.recipes.push(recipe);
        self
    }
}

impl InstallerRegistry for StaticInstallers {
    fn get(&self, recipe: &str, version: &str) -> Option<Arc<dyn Installer>> {
        self.recipes
            .iter()
            .find(|r| {
                let d = r.descriptor();
                d.name == recipe && d.version == version
            })
            .cloned()
    }
    fn list(&self) -> Vec<RecipeDescriptor> {
        self.recipes.iter().map(|r| r.descriptor()).collect()
    }
}

// --- fault-injecting store -----------------------------------------------------------

/// Wraps the SQLite store and fails chosen writes, to test state-write
/// failure after a remote success (LIFE-07).
pub struct FaultyStore {
    pub inner: SqliteStore,
    faults: Mutex<BTreeMap<&'static str, u32>>,
    pub calls: Mutex<Vec<&'static str>>,
}

impl FaultyStore {
    pub fn new(inner: SqliteStore) -> Self {
        Self {
            inner,
            faults: Mutex::new(BTreeMap::new()),
            calls: Mutex::new(Vec::new()),
        }
    }

    /// Fail the next `times` calls of the named method (`u32::MAX`: always).
    pub fn fail(&self, method: &'static str, times: u32) {
        lock(&self.faults).insert(method, times);
    }

    pub fn heal(&self) {
        lock(&self.faults).clear();
    }

    fn gate(&self, method: &'static str) -> Result<(), StoreError> {
        lock(&self.calls).push(method);
        let mut faults = lock(&self.faults);
        if let Some(n) = faults.get_mut(method)
            && *n > 0
        {
            if *n != u32::MAX {
                *n -= 1;
            }
            return Err(StoreError::Failure(format!("injected fault in {method}")));
        }
        Ok(())
    }
}

#[async_trait]
impl CatalogRepository for FaultyStore {
    async fn put_environment(&self, env: &EnvironmentRevision) -> Result<(), StoreError> {
        self.gate("put_environment")?;
        self.inner.put_environment(env).await
    }
    async fn get_environment(
        &self,
        id: &EnvironmentId,
    ) -> Result<Option<EnvironmentRevision>, StoreError> {
        self.gate("get_environment")?;
        self.inner.get_environment(id).await
    }
    async fn get_environment_revision(
        &self,
        id: &EnvironmentId,
        revision: u32,
    ) -> Result<Option<EnvironmentRevision>, StoreError> {
        self.gate("get_environment_revision")?;
        self.inner.get_environment_revision(id, revision).await
    }
    async fn list_environments(&self) -> Result<Vec<EnvironmentRevision>, StoreError> {
        self.gate("list_environments")?;
        self.inner.list_environments().await
    }
    async fn delete_environment(&self, id: &EnvironmentId) -> Result<u32, StoreError> {
        self.gate("delete_environment")?;
        self.inner.delete_environment(id).await
    }
    async fn put_artifact(&self, artifact: &Artifact) -> Result<(), StoreError> {
        self.gate("put_artifact")?;
        self.inner.put_artifact(artifact).await
    }
    async fn get_artifact(&self, provider_id: &str) -> Result<Option<Artifact>, StoreError> {
        self.gate("get_artifact")?;
        self.inner.get_artifact(provider_id).await
    }
    async fn list_artifacts(&self) -> Result<Vec<Artifact>, StoreError> {
        self.gate("list_artifacts")?;
        self.inner.list_artifacts().await
    }
    async fn insert_deployment(&self, d: &DeploymentRecord) -> Result<(), StoreError> {
        self.gate("insert_deployment")?;
        self.inner.insert_deployment(d).await
    }
    async fn update_deployment(&self, d: &DeploymentRecord) -> Result<(), StoreError> {
        self.gate("update_deployment")?;
        self.inner.update_deployment(d).await
    }
    async fn get_deployment(
        &self,
        id: &DeploymentId,
    ) -> Result<Option<DeploymentRecord>, StoreError> {
        self.gate("get_deployment")?;
        self.inner.get_deployment(id).await
    }
    async fn list_deployments(&self) -> Result<Vec<DeploymentRecord>, StoreError> {
        self.gate("list_deployments")?;
        self.inner.list_deployments().await
    }
    async fn insert_attempt(&self, a: &AttemptRecord) -> Result<(), StoreError> {
        self.gate("insert_attempt")?;
        self.inner.insert_attempt(a).await
    }
    async fn update_attempt(&self, a: &AttemptRecord) -> Result<(), StoreError> {
        self.gate("update_attempt")?;
        self.inner.update_attempt(a).await
    }
    async fn list_attempts(
        &self,
        deployment: &DeploymentId,
    ) -> Result<Vec<AttemptRecord>, StoreError> {
        self.gate("list_attempts")?;
        self.inner.list_attempts(deployment).await
    }
    async fn upsert_resource(&self, r: &ResourceRecord) -> Result<(), StoreError> {
        self.gate("upsert_resource")?;
        self.inner.upsert_resource(r).await
    }
    async fn list_resources(&self, attempt: &AttemptId) -> Result<Vec<ResourceRecord>, StoreError> {
        self.gate("list_resources")?;
        self.inner.list_resources(attempt).await
    }
    async fn insert_operation(&self, o: &OperationRecord) -> Result<(), StoreError> {
        self.gate("insert_operation")?;
        self.inner.insert_operation(o).await
    }
    async fn update_operation(&self, o: &OperationRecord) -> Result<(), StoreError> {
        self.gate("update_operation")?;
        self.inner.update_operation(o).await
    }
    async fn get_operation(&self, id: &OperationId) -> Result<Option<OperationRecord>, StoreError> {
        self.gate("get_operation")?;
        self.inner.get_operation(id).await
    }
    async fn find_operation_by_request(
        &self,
        rid: &str,
    ) -> Result<Option<OperationRecord>, StoreError> {
        self.gate("find_operation_by_request")?;
        self.inner.find_operation_by_request(rid).await
    }
    async fn list_operations(&self, limit: u32) -> Result<Vec<OperationRecord>, StoreError> {
        self.gate("list_operations")?;
        self.inner.list_operations(limit).await
    }
    async fn request_cancel(&self, id: &OperationId) -> Result<bool, StoreError> {
        self.gate("request_cancel")?;
        self.inner.request_cancel(id).await
    }
    async fn put_document(
        &self,
        kind: &str,
        key: &str,
        json: &str,
        at: Timestamp,
    ) -> Result<(), StoreError> {
        self.gate("put_document")?;
        self.inner.put_document(kind, key, json, at).await
    }
    async fn get_document(&self, kind: &str, key: &str) -> Result<Option<String>, StoreError> {
        self.gate("get_document")?;
        self.inner.get_document(kind, key).await
    }
    async fn list_documents(&self, kind: &str) -> Result<Vec<(String, String)>, StoreError> {
        self.gate("list_documents")?;
        self.inner.list_documents(kind).await
    }
    async fn delete_document(&self, kind: &str, key: &str) -> Result<bool, StoreError> {
        self.gate("delete_document")?;
        self.inner.delete_document(kind, key).await
    }
    async fn append_audit(&self, entry: &AuditEntry) -> Result<(), StoreError> {
        self.gate("append_audit")?;
        self.inner.append_audit(entry).await
    }
    async fn list_audit(
        &self,
        limit: u32,
        action_prefix: Option<&str>,
    ) -> Result<Vec<AuditEntry>, StoreError> {
        self.gate("list_audit")?;
        self.inner.list_audit(limit, action_prefix).await
    }
}

#[async_trait]
impl OperationJournal for FaultyStore {
    async fn record_intent(&self, intent: &JournalIntent) -> Result<JournalEntryId, StoreError> {
        self.gate("record_intent")?;
        self.inner.record_intent(intent).await
    }
    async fn record_outcome(
        &self,
        entry: JournalEntryId,
        outcome: &JournalOutcome,
    ) -> Result<(), StoreError> {
        self.gate("record_outcome")?;
        self.inner.record_outcome(entry, outcome).await
    }
    async fn entries_for_attempt(
        &self,
        attempt: &AttemptId,
    ) -> Result<Vec<JournalEntry>, StoreError> {
        self.gate("entries_for_attempt")?;
        self.inner.entries_for_attempt(attempt).await
    }
}

// --- scripted installer ----------------------------------------------------------------

/// An installer recipe whose steps succeed, fail or are gated on demand.
pub struct ScriptedInstaller {
    pub capture_supported: bool,
    /// `(step, gated)`: the step that fails.
    pub fail: Mutex<Option<(String, bool)>>,
    pub unhealthy: Mutex<bool>,
    pub calls: Mutex<Vec<String>>,
    pub secrets_seen: Mutex<Vec<String>>,
}

impl ScriptedInstaller {
    pub fn new(capture_supported: bool) -> Self {
        Self {
            capture_supported,
            fail: Mutex::new(None),
            unhealthy: Mutex::new(false),
            calls: Mutex::new(Vec::new()),
            secrets_seen: Mutex::new(Vec::new()),
        }
    }

    pub fn fail_step(&self, step: &str, gated: bool) {
        *lock(&self.fail) = Some((step.to_owned(), gated));
    }

    pub fn steps(&self) -> Vec<String> {
        lock(&self.calls).clone()
    }

    fn step(&self, name: &str, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        lock(&self.calls).push(name.to_owned());
        *lock(&self.secrets_seen) = ctx.secrets.keys().cloned().collect();
        if let Some((step, gated)) = lock(&self.fail).clone()
            && step == name
        {
            return Err(InstallError {
                step: name.to_owned(),
                class: if gated {
                    FailureClass::Contract
                } else {
                    FailureClass::Configuration
                },
                message: format!("scripted failure in {name}"),
                gated,
            });
        }
        Ok(StepReport {
            step: name.to_owned(),
            changed: true,
            log: vec![format!("{name} ok")],
        })
    }
}

#[async_trait]
impl Installer for ScriptedInstaller {
    fn descriptor(&self) -> RecipeDescriptor {
        RecipeDescriptor {
            name: "fake-recipe".to_owned(),
            version: "1".to_owned(),
            supported_os: vec!["ubuntu-24.04".to_owned()],
            supported_architectures: vec!["x86_64".to_owned()],
            requires_root: true,
            secret_refs: vec!["license".to_owned()],
            network_needs: Vec::new(),
            min_disk_gb: 10,
            validation: "scripted".to_owned(),
            recovery: "scripted".to_owned(),
            capture_supported: self.capture_supported,
            gated_steps: Vec::new(),
        }
    }
    async fn preflight(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        self.step("preflight", ctx)
    }
    async fn install(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        self.step("install", ctx)
    }
    async fn configure(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        self.step("configure", ctx)
    }
    async fn validate(&self, ctx: &InstallContext) -> Result<HealthReport, InstallError> {
        self.step("validate", ctx)?;
        Ok(HealthReport {
            checks: vec![HealthCheck {
                name: "service".to_owned(),
                ok: !*lock(&self.unhealthy),
                detail: "scripted".to_owned(),
            }],
            checked_at: Timestamp(0),
        })
    }
    async fn prepare_capture(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        self.step("prepare_capture", ctx)
    }
    async fn restore_finalize(&self, ctx: &InstallContext) -> Result<StepReport, InstallError> {
        self.step("restore_finalize", ctx)
    }
    async fn discover_endpoints(
        &self,
        ctx: &InstallContext,
    ) -> Result<Vec<EndpointDef>, InstallError> {
        self.step("discover_endpoints", ctx)?;
        Ok(Vec::new())
    }
}

// --- estimates --------------------------------------------------------------------

/// The estimates file, kept in memory. It starts from the shipped defaults.
pub struct MemoryEstimates {
    pub book: Mutex<scwc_application::estimates::EstimateBook>,
    pub saves: AtomicU64,
}

impl Default for MemoryEstimates {
    fn default() -> Self {
        Self {
            book: Mutex::new(
                scwc_adapters_local::estimates::TomlEstimateStore::defaults().unwrap_or_default(),
            ),
            saves: AtomicU64::new(0),
        }
    }
}

#[async_trait]
impl scwc_application::estimates::EstimateStore for MemoryEstimates {
    async fn load(&self) -> Result<scwc_application::estimates::EstimateBook, String> {
        Ok(lock(&self.book).clone())
    }
    async fn save(&self, book: &scwc_application::estimates::EstimateBook) -> Result<(), String> {
        *lock(&self.book) = book.clone();
        self.saves.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn location(&self) -> String {
        "memory".to_owned()
    }
}
