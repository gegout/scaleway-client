//! Central cleanup (LIFE-05). One implementation serves compensation after
//! a failed attempt, explicit destroy, and resumed cleanup.
//!
//! Guarantees:
//! * never returns an error: every problem is reported, and independent
//!   safe steps continue when one fails;
//! * deletes only resources proven owned (marker and journal, CAT-05);
//! * retained volumes are detached, never deleted; snapshots are out of
//!   reach by construction (the provisioner port cannot delete them);
//! * a resource is marked absent only after an authoritative read says so.

use super::{AttemptMemory, Lifecycle};
use crate::ports::*;
use crate::records::*;
use crate::redact::sanitize;
use scwc_domain::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemainingResource {
    pub resource: ResourceRef,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupReport {
    pub deployment: DeploymentId,
    pub attempt: AttemptId,
    /// `Closed` or `CleanupIncomplete`.
    pub final_state: DeploymentState,
    pub verified_absent: Vec<ResourceRef>,
    /// Retained volumes verified detached and still present.
    pub retained: Vec<ResourceRef>,
    pub remaining: Vec<RemainingResource>,
    pub ambiguous_ownership: bool,
    /// `Some(true)`: every protected artifact was seen after cleanup.
    /// `None`: the environment has no protected artifact to verify.
    pub protected_artifacts_verified: Option<bool>,
    pub warnings: Vec<String>,
    pub cost_exposure: Option<String>,
    pub recovery_command: Option<String>,
}

impl CleanupReport {
    pub fn is_clean(&self) -> bool {
        self.final_state == DeploymentState::Closed && self.remaining.is_empty()
    }
}

struct Run<'a> {
    lc: &'a Lifecycle,
    scope: &'a Scope,
    attempt: AttemptRecord,
    marker: OwnershipMarker,
    deadline: Timestamp,
    report: CleanupReport,
    /// Refs backed by a journal record, a catalog record, or in-memory
    /// knowledge of this very process.
    recorded: BTreeSet<ResourceRef>,
    state_write_failed: bool,
}

impl Run<'_> {
    fn remaining(&mut self, resource: ResourceRef, reason: impl Into<String>) {
        let reason = sanitize(&reason.into());
        if let Some(r) = self
            .report
            .remaining
            .iter_mut()
            .find(|r| r.resource == resource)
        {
            r.reason = format!("{}; {reason}", r.reason);
        } else {
            self.report
                .remaining
                .push(RemainingResource { resource, reason });
        }
    }

    fn timed_out(&self) -> bool {
        self.lc.ports.clock.now() >= self.deadline
    }

    async fn pause(&self) {
        self.lc
            .ports
            .clock
            .sleep(self.lc.timeouts.poll_interval_secs.max(1))
            .await;
    }

    async fn set_status(
        &mut self,
        resource: &ResourceRef,
        class: ResourceClass,
        status: ResourceStatus,
    ) {
        let rec = ResourceRecord {
            attempt: self.attempt.id,
            resource: resource.clone(),
            class,
            status,
            updated_at: self.lc.ports.clock.now(),
        };
        if let Err(e) = self.lc.ports.catalog.upsert_resource(&rec).await {
            self.state_write_failed = true;
            self.report
                .warnings
                .push(format!("could not persist status of {resource}: {e}"));
        }
    }

    /// Journal a cleanup mutation. Journaling is best effort here: deleting
    /// a resource already proven owned is covered by the durable creation
    /// intent, and refusing to clean up because the journal is broken would
    /// leave a billing resource behind (LIFE-07).
    async fn intent(&mut self, kind: MutationKind, target: &ResourceRef) -> Option<JournalEntryId> {
        match self
            .lc
            .journal_intent(self.scope, &self.attempt, kind, Some(target.clone()))
            .await
        {
            Ok(id) => Some(id),
            Err(e) => {
                self.state_write_failed = true;
                self.report.warnings.push(format!(
                    "journal unavailable for {} on {target}: {e}",
                    kind.as_str()
                ));
                None
            }
        }
    }

    async fn outcome(
        &mut self,
        entry: Option<JournalEntryId>,
        target: &ResourceRef,
        result: &Result<(), CloudError>,
    ) {
        let Some(entry) = entry else { return };
        let (status, detail) = match result {
            Ok(()) => (
                JournalStatus::Succeeded,
                "accepted; absence verified separately".to_owned(),
            ),
            Err(e) => (Lifecycle::failed_status(e), e.to_string()),
        };
        if let Err(e) = self
            .lc
            .journal_outcome(entry, status, Some(target.clone()), &detail)
            .await
        {
            self.state_write_failed = true;
            self.report
                .warnings
                .push(format!("journal outcome not persisted for {target}: {e}"));
        }
    }

    /// Poll until `exists` reports absence or the cleanup deadline passes.
    /// `Ok(())` means authoritative absence.
    async fn wait_absent<F, Fut>(&self, mut exists: F) -> Result<(), String>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<bool, CloudError>>,
    {
        loop {
            let last_error: Option<String> = match exists().await {
                Ok(false) => return Ok(()),
                Ok(true) => None,
                Err(e) => Some(e.to_string()),
            };
            if self.timed_out() {
                return Err(match last_error {
                    Some(e) => format!("absence not verified before the cleanup deadline: {e}"),
                    None => "still present at the cleanup deadline".to_owned(),
                });
            }
            self.pause().await;
        }
    }
}

impl Lifecycle {
    /// Clean up one attempt. `memory` carries IDs known to the running
    /// process. `env` supplies retained volumes and the protected snapshot.
    pub async fn cleanup_attempt(
        &self,
        scope: &Scope,
        env: Option<&EnvironmentRevision>,
        deployment: &mut DeploymentRecord,
        attempt: &mut AttemptRecord,
        memory: &AttemptMemory,
    ) -> CleanupReport {
        let ports = &self.ports;
        let mut run = Run {
            lc: self,
            scope,
            attempt: attempt.clone(),
            marker: attempt.marker(),
            deadline: ports.clock.now().plus_secs(self.timeouts.cleanup_secs),
            report: CleanupReport {
                deployment: deployment.id,
                attempt: attempt.id,
                final_state: DeploymentState::CleanupIncomplete,
                verified_absent: Vec::new(),
                retained: Vec::new(),
                remaining: Vec::new(),
                ambiguous_ownership: false,
                protected_artifacts_verified: None,
                warnings: Vec::new(),
                cost_exposure: None,
                recovery_command: None,
            },
            recorded: BTreeSet::new(),
            state_write_failed: false,
        };

        // --- 0. Enter the cleanup state -----------------------------------
        if attempt.state.is_pre_ready()
            && let Ok(next) = attempt.state.apply(StateEvent::Fail)
        {
            attempt.state = next;
        } else if attempt.state == DeploymentState::Ready
            && let Ok(next) = attempt.state.apply(StateEvent::DestroyRequested)
        {
            attempt.state = next;
        }
        deployment.state = attempt.state;
        deployment.updated_at = ports.clock.now();
        if let Err(e) = ports.catalog.update_attempt(attempt).await {
            run.state_write_failed = true;
            run.report
                .warnings
                .push(format!("could not persist cleanup start: {e}"));
        }
        if let Err(e) = ports.catalog.update_deployment(deployment).await {
            run.state_write_failed = true;
            run.report
                .warnings
                .push(format!("could not persist deployment state: {e}"));
        }
        self.progress("cleanup", format!("cleaning up attempt {}", attempt.id));

        // --- 1. Reconcile IDs ---------------------------------------------
        let retained_ids: BTreeSet<String> = env
            .map(|e| {
                e.retained_volumes
                    .iter()
                    .map(|v| v.as_str().to_owned())
                    .collect()
            })
            .unwrap_or_default();
        let mut set: BTreeMap<ResourceRef, ResourceClass> = BTreeMap::new();
        let mut create_intended = memory.create_attempted;
        let mut ip_intended = memory.ip_allocation_attempted;
        let mut ip_outcome_unknown = false;
        let mut journal_readable = true;

        for (r, class) in &memory.resources {
            set.insert(r.clone(), *class);
            run.recorded.insert(r.clone());
        }
        match ports.catalog.list_resources(&attempt.id).await {
            Ok(records) => {
                for rec in records {
                    run.recorded.insert(rec.resource.clone());
                    match rec.status {
                        ResourceStatus::Present => {
                            set.entry(rec.resource).or_insert(rec.class);
                        }
                        ResourceStatus::VerifiedAbsent => {
                            if !set.contains_key(&rec.resource) {
                                run.report.verified_absent.push(rec.resource);
                            }
                        }
                        ResourceStatus::RetainedDetached => {
                            // Re-verify: cheap, and it must still exist.
                            set.entry(rec.resource).or_insert(ResourceClass::Retained);
                        }
                    }
                }
            }
            Err(e) => {
                run.state_write_failed = true;
                run.report
                    .warnings
                    .push(format!("catalog unreadable, using in-memory IDs: {e}"));
            }
        }
        match ports.journal.entries_for_attempt(&attempt.id).await {
            Ok(entries) => {
                for entry in entries {
                    let kind = entry.intent.kind;
                    if kind == MutationKind::CreateServer {
                        create_intended = true;
                    }
                    if kind == MutationKind::AllocateIp {
                        ip_intended = true;
                        if matches!(
                            entry.status,
                            JournalStatus::Intended | JournalStatus::Unknown
                        ) && entry.resource.is_none()
                        {
                            ip_outcome_unknown = true;
                        }
                    }
                    for r in entry.resource.iter().chain(entry.intent.target.iter()) {
                        run.recorded.insert(r.clone());
                        let created = matches!(
                            kind,
                            MutationKind::CreateServer
                                | MutationKind::AllocateIp
                                | MutationKind::CreateVolume
                        );
                        if created && entry.resource.as_ref() == Some(r) {
                            set.entry(r.clone()).or_insert(ResourceClass::Disposable);
                        }
                        if kind == MutationKind::AttachVolume && r.kind == ResourceKind::Volume {
                            set.entry(r.clone()).or_insert(ResourceClass::Retained);
                        }
                    }
                }
            }
            Err(e) => {
                journal_readable = false;
                run.state_write_failed = true;
                run.report
                    .warnings
                    .push(format!("journal unreadable, using in-memory IDs: {e}"));
            }
        }
        // A volume listed as retained by the environment is never disposable.
        for (r, class) in set.iter_mut() {
            if r.kind == ResourceKind::Volume && retained_ids.contains(&r.id) {
                *class = ResourceClass::Retained;
            }
        }

        // --- 2. Lost responses: search inventory by marker ----------------
        let has_server = set.keys().any(|r| r.kind == ResourceKind::Server);
        if (create_intended || !journal_readable) && !has_server {
            let inv = ports.inventory.clone();
            let sc = scope.clone();
            match self
                .read_retry(|| {
                    let inv = inv.clone();
                    let sc = sc.clone();
                    async move { inv.list_servers(&sc).await }
                })
                .await
            {
                Ok(servers) => {
                    for s in servers {
                        if run.marker.evidence(Some(&s.name), &s.tags) == MarkerEvidence::Match {
                            let r = ResourceRef::server(&s.id);
                            run.report.warnings.push(format!(
                                "found {r} by ownership marker (response to its creation was lost or failed)"
                            ));
                            if create_intended {
                                run.recorded.insert(r.clone());
                            }
                            set.insert(r, ResourceClass::Disposable);
                        }
                    }
                }
                Err(e) => {
                    run.remaining(
                        ResourceRef {
                            kind: ResourceKind::Server,
                            id: "unknown".into(),
                        },
                        format!(
                            "server creation was attempted and the server list could not be read to rule out a leftover: {e}"
                        ),
                    );
                }
            }
        }
        if create_intended || !journal_readable {
            // Boot volumes are labelled with the marker right after creation.
            let inv = ports.inventory.clone();
            let sc = scope.clone();
            match self
                .read_retry(|| {
                    let inv = inv.clone();
                    let sc = sc.clone();
                    async move { inv.list_volumes(&sc).await }
                })
                .await
            {
                Ok(volumes) => {
                    for v in volumes {
                        let r = ResourceRef::volume(&v.id);
                        if run.marker.evidence(Some(&v.name), &v.tags) == MarkerEvidence::Match
                            && !set.contains_key(&r)
                        {
                            run.report
                                .warnings
                                .push(format!("found {r} by ownership marker"));
                            if create_intended {
                                run.recorded.insert(r.clone());
                            }
                            let class = if retained_ids.contains(v.id.as_str()) {
                                ResourceClass::Retained
                            } else {
                                ResourceClass::Disposable
                            };
                            set.insert(r, class);
                        }
                    }
                }
                Err(e) => run.report.warnings.push(format!(
                    "volume list could not be read; only recorded volumes are checked: {e}"
                )),
            }
        }
        let mut ip_unresolved = false;
        let mut lost_ip_found = false;
        let has_ip = set.keys().any(|r| r.kind == ResourceKind::PublicIp);
        if ip_intended && !has_ip {
            let inv = ports.inventory.clone();
            let sc = scope.clone();
            let listed = self
                .read_retry(|| {
                    let inv = inv.clone();
                    let sc = sc.clone();
                    async move { inv.list_ips(&sc).await }
                })
                .await;
            let mut found = false;
            let mut ip_list_failed = false;
            match listed {
                Ok(ips) => {
                    for ip in ips {
                        if run.marker.evidence(None, &ip.tags) == MarkerEvidence::Match {
                            let r = ResourceRef::public_ip(&ip.id);
                            run.recorded.insert(r.clone());
                            set.insert(r, ResourceClass::Disposable);
                            found = true;
                        }
                    }
                }
                Err(e) => {
                    ip_outcome_unknown = true;
                    ip_list_failed = true;
                    run.report
                        .warnings
                        .push(format!("IP list could not be read: {e}"));
                }
            }
            // With tag support, a readable list without our marker proves
            // that no IP was allocated. Without it, nothing can prove that.
            let ip_tags_supported = match ports.capabilities.capabilities(scope).await {
                Ok(c) => c.marker_support.ip_tags,
                Err(_) => false,
            };
            ip_unresolved = ip_outcome_unknown && !found && (ip_list_failed || !ip_tags_supported);
        }

        // --- 3. Servers -----------------------------------------------------
        let servers: Vec<ResourceRef> = set
            .keys()
            .filter(|r| r.kind == ResourceKind::Server)
            .cloned()
            .collect();
        // Servers of ours that still exist at the end of this section.
        let mut servers_left: BTreeSet<String> = BTreeSet::new();
        // Everything our servers were seen attached to (derived ownership).
        let mut seen_on_owned_server: BTreeSet<ResourceRef> = BTreeSet::new();

        for sref in servers {
            let Ok(sid) = InstanceId::new(sref.id.clone()) else {
                run.remaining(sref, "invalid server id in state");
                continue;
            };
            let inv = ports.inventory.clone();
            let sc = scope.clone();
            let id = sid.clone();
            let obs = self
                .read_retry(|| {
                    let (inv, sc, id) = (inv.clone(), sc.clone(), id.clone());
                    async move { inv.get_server(&sc, &id).await }
                })
                .await;
            let server = match obs {
                Ok(None) => {
                    run.set_status(
                        &sref,
                        ResourceClass::Disposable,
                        ResourceStatus::VerifiedAbsent,
                    )
                    .await;
                    run.report.verified_absent.push(sref);
                    continue;
                }
                Ok(Some(s)) => s,
                Err(e) => {
                    servers_left.insert(sid.as_str().to_owned());
                    run.remaining(sref, format!("could not be read: {e}"));
                    continue;
                }
            };
            let evidence = run.marker.evidence(Some(&server.name), &server.tags);
            let verdict = OwnershipMarker::verdict(evidence, run.recorded.contains(&sref), false);
            if verdict != OwnershipVerdict::Owned {
                run.report.ambiguous_ownership = true;
                servers_left.insert(sid.as_str().to_owned());
                run.remaining(
                    sref,
                    format!("ownership is {verdict:?} (marker {evidence:?}); not touched"),
                );
                continue;
            }

            // Discover attached volumes and IPs.
            for v in &server.volumes {
                let vref = ResourceRef::volume(&v.id);
                seen_on_owned_server.insert(vref.clone());
                let class = if retained_ids.contains(v.id.as_str()) {
                    ResourceClass::Retained
                } else {
                    ResourceClass::Disposable
                };
                set.entry(vref).or_insert(class);
            }
            for ip in &server.public_ips {
                let iref = ResourceRef::public_ip(&ip.id);
                // The three branches differ in more than the insert.
                #[allow(clippy::map_entry)]
                if set.contains_key(&iref) {
                    seen_on_owned_server.insert(iref);
                } else if ip_intended {
                    // Servers are created without any IP, and this attempt
                    // journaled an allocation: the IP on our own server is
                    // the one whose response was lost (derived ownership).
                    run.report.warnings.push(format!(
                        "found {iref} attached to our server (allocation response was lost)"
                    ));
                    run.recorded.insert(iref.clone());
                    seen_on_owned_server.insert(iref.clone());
                    set.insert(iref, ResourceClass::Disposable);
                    lost_ip_found = true;
                } else {
                    run.report.warnings.push(format!(
                        "{iref} is attached to our server but has no journal record; it is left untouched"
                    ));
                }
            }

            // Detach retained volumes first. If that fails, the server is
            // left alone: nothing may put a retained volume at risk.
            let mut retained_blocked = false;
            for v in &server.volumes {
                let vref = ResourceRef::volume(&v.id);
                if set.get(&vref) != Some(&ResourceClass::Retained) {
                    continue;
                }
                let entry = run.intent(MutationKind::DetachVolume, &vref).await;
                let result = ports.provisioner.detach_volume(scope, &sid, &v.id).await;
                run.outcome(entry, &vref, &result).await;
                if let Err(e) = result {
                    retained_blocked = true;
                    run.remaining(vref, format!("retained volume could not be detached: {e}"));
                }
            }
            if retained_blocked {
                servers_left.insert(sid.as_str().to_owned());
                run.remaining(
                    sref,
                    "not deleted because a retained volume is still attached",
                );
                continue;
            }

            // Stop, as upstream requires before deletion.
            if !server.state.is_stopped() {
                let entry = run.intent(MutationKind::StopServer, &sref).await;
                let result = ports.provisioner.stop_server(scope, &sid).await;
                run.outcome(entry, &sref, &result).await;
                if let Err(e) = &result {
                    run.report
                        .warnings
                        .push(format!("stop of {sref} returned an error: {e}"));
                }
                let (inv, sc, id) = (ports.inventory.clone(), scope.clone(), sid.clone());
                // "Absent" here means "no longer running": stopped or gone.
                let stopped = run
                    .wait_absent(|| {
                        let (inv, sc, id) = (inv.clone(), sc.clone(), id.clone());
                        async move {
                            Ok(inv
                                .get_server(&sc, &id)
                                .await?
                                .is_some_and(|s| !s.state.is_stopped()))
                        }
                    })
                    .await;
                if let Err(e) = stopped {
                    servers_left.insert(sid.as_str().to_owned());
                    run.remaining(sref, format!("did not stop: {e}"));
                    continue;
                }
            }

            let entry = run.intent(MutationKind::DeleteServer, &sref).await;
            let result = ports.provisioner.delete_server(scope, &sid).await;
            run.outcome(entry, &sref, &result).await;
            let delete_error = result.err().map(|e| e.to_string());
            let (inv, sc, id) = (ports.inventory.clone(), scope.clone(), sid.clone());
            let gone = run
                .wait_absent(|| {
                    let (inv, sc, id) = (inv.clone(), sc.clone(), id.clone());
                    async move { Ok(inv.get_server(&sc, &id).await?.is_some()) }
                })
                .await;
            match gone {
                Ok(()) => {
                    run.set_status(
                        &sref,
                        ResourceClass::Disposable,
                        ResourceStatus::VerifiedAbsent,
                    )
                    .await;
                    run.report.verified_absent.push(sref);
                }
                Err(e) => {
                    servers_left.insert(sid.as_str().to_owned());
                    let reason = match delete_error {
                        Some(d) => format!("delete failed ({d}); {e}"),
                        None => e,
                    };
                    run.remaining(sref, reason);
                }
            }
        }

        if ip_unresolved && !lost_ip_found {
            // The allocation may have succeeded and nothing proves which IP
            // it produced. Flag it; never guess.
            run.report.ambiguous_ownership = true;
            run.remaining(
                ResourceRef {
                    kind: ResourceKind::PublicIp,
                    id: "unknown".into(),
                },
                "an IP allocation has an unknown outcome and no IP carries the ownership marker; check for unattached IPs",
            );
        }

        // --- 4. Volumes -----------------------------------------------------
        let volumes: Vec<(ResourceRef, ResourceClass)> = set
            .iter()
            .filter(|(r, _)| r.kind == ResourceKind::Volume)
            .map(|(r, c)| (r.clone(), *c))
            .collect();
        for (vref, mut class) in volumes {
            let Ok(vid) = VolumeId::new(vref.id.clone()) else {
                run.remaining(vref, "invalid volume id in state");
                continue;
            };
            // A volume registered as an artifact is never disposable (INV-3).
            match ports.catalog.get_artifact(vid.as_str()).await {
                Ok(Some(_)) => class = ResourceClass::Retained,
                Ok(None) => {}
                // A volume this very process created, or one seen as the
                // disk of a server proven ours, cannot be a registered
                // artifact. Anything else is not deleted on a blind registry.
                Err(_)
                    if memory
                        .resources
                        .iter()
                        .any(|(r, c)| *r == vref && *c == ResourceClass::Disposable)
                        || seen_on_owned_server.contains(&vref) => {}
                Err(e) => {
                    run.remaining(
                        vref,
                        format!("artifact registry unreadable, not deleting: {e}"),
                    );
                    continue;
                }
            }
            let (inv, sc, id) = (ports.inventory.clone(), scope.clone(), vid.clone());
            let obs = self
                .read_retry(|| {
                    let (inv, sc, id) = (inv.clone(), sc.clone(), id.clone());
                    async move { inv.get_volume(&sc, &id).await }
                })
                .await;
            let volume = match obs {
                Ok(v) => v,
                Err(e) => {
                    run.remaining(vref, format!("could not be read: {e}"));
                    continue;
                }
            };
            if class != ResourceClass::Disposable {
                match volume {
                    Some(v) => match &v.attached_server {
                        Some(s) if servers_left.contains(s.as_str()) => {
                            run.remaining(vref, "retained volume is still attached to our server");
                        }
                        _ => {
                            run.set_status(&vref, class, ResourceStatus::RetainedDetached)
                                .await;
                            run.report.retained.push(vref);
                        }
                    },
                    None => {
                        run.report.warnings.push(format!(
                            "retained {vref} was not found after cleanup; scaleway-client did not delete it"
                        ));
                        run.remaining(vref, "retained volume is missing");
                    }
                }
                continue;
            }
            let Some(v) = volume else {
                run.set_status(&vref, class, ResourceStatus::VerifiedAbsent)
                    .await;
                run.report.verified_absent.push(vref);
                continue;
            };
            if let Some(s) = &v.attached_server {
                if servers_left.contains(s.as_str()) {
                    run.remaining(vref, "still attached to a server that could not be deleted");
                } else {
                    run.report.ambiguous_ownership = true;
                    run.remaining(
                        vref,
                        format!(
                            "attached to server {s}, which this attempt does not own; not touched"
                        ),
                    );
                }
                continue;
            }
            let recorded = run.recorded.contains(&vref) || seen_on_owned_server.contains(&vref);
            let evidence = run.marker.evidence(Some(&v.name), &v.tags);
            // Derived link: recorded for this attempt and attached to nothing.
            let verdict = OwnershipMarker::verdict(evidence, recorded, true);
            if verdict != OwnershipVerdict::Owned {
                run.report.ambiguous_ownership = true;
                run.remaining(vref, format!("ownership is {verdict:?}; not touched"));
                continue;
            }
            let entry = run.intent(MutationKind::DeleteVolume, &vref).await;
            let result = ports.provisioner.delete_volume(scope, &vid).await;
            run.outcome(entry, &vref, &result).await;
            let delete_error = result.err().map(|e| e.to_string());
            let (inv, sc, id) = (ports.inventory.clone(), scope.clone(), vid.clone());
            let gone = run
                .wait_absent(|| {
                    let (inv, sc, id) = (inv.clone(), sc.clone(), id.clone());
                    async move { Ok(inv.get_volume(&sc, &id).await?.is_some()) }
                })
                .await;
            match gone {
                Ok(()) => {
                    run.set_status(&vref, class, ResourceStatus::VerifiedAbsent)
                        .await;
                    run.report.verified_absent.push(vref);
                }
                Err(e) => {
                    let reason = match delete_error {
                        Some(d) => format!("delete failed ({d}); {e}"),
                        None => e,
                    };
                    run.remaining(vref, reason);
                }
            }
        }

        // --- 5. Public IPs --------------------------------------------------
        let ips: Vec<ResourceRef> = set
            .keys()
            .filter(|r| r.kind == ResourceKind::PublicIp)
            .cloned()
            .collect();
        for iref in ips {
            let Ok(iid) = PublicIpId::new(iref.id.clone()) else {
                run.remaining(iref, "invalid ip id in state");
                continue;
            };
            let (inv, sc, id) = (ports.inventory.clone(), scope.clone(), iid.clone());
            let obs = self
                .read_retry(|| {
                    let (inv, sc, id) = (inv.clone(), sc.clone(), id.clone());
                    async move { inv.get_ip(&sc, &id).await }
                })
                .await;
            let ip = match obs {
                Ok(None) => {
                    run.set_status(
                        &iref,
                        ResourceClass::Disposable,
                        ResourceStatus::VerifiedAbsent,
                    )
                    .await;
                    run.report.verified_absent.push(iref);
                    continue;
                }
                Ok(Some(ip)) => ip,
                Err(e) => {
                    run.remaining(iref, format!("could not be read: {e}"));
                    continue;
                }
            };
            let attached_to_ours = ip
                .attached_server
                .as_ref()
                .is_some_and(|s| servers_left.contains(s.as_str()));
            let attached_elsewhere = ip.attached_server.is_some() && !attached_to_ours;
            if attached_elsewhere {
                run.report.ambiguous_ownership = true;
                run.remaining(
                    iref,
                    "attached to a server this attempt does not own; not touched",
                );
                continue;
            }
            let evidence = run.marker.evidence(None, &ip.tags);
            let verdict = OwnershipMarker::verdict(evidence, run.recorded.contains(&iref), true);
            if verdict != OwnershipVerdict::Owned {
                run.report.ambiguous_ownership = true;
                run.remaining(iref, format!("ownership is {verdict:?}; not touched"));
                continue;
            }
            let entry = run.intent(MutationKind::DeleteIp, &iref).await;
            let result = ports.provisioner.delete_ip(scope, &iid).await;
            run.outcome(entry, &iref, &result).await;
            let delete_error = result.err().map(|e| e.to_string());
            let (inv, sc, id) = (ports.inventory.clone(), scope.clone(), iid.clone());
            let gone = run
                .wait_absent(|| {
                    let (inv, sc, id) = (inv.clone(), sc.clone(), id.clone());
                    async move { Ok(inv.get_ip(&sc, &id).await?.is_some()) }
                })
                .await;
            match gone {
                Ok(()) => {
                    run.set_status(
                        &iref,
                        ResourceClass::Disposable,
                        ResourceStatus::VerifiedAbsent,
                    )
                    .await;
                    run.report.verified_absent.push(iref);
                }
                Err(e) => {
                    let reason = match delete_error {
                        Some(d) => format!("delete failed ({d}); {e}"),
                        None => e,
                    };
                    run.remaining(iref, reason);
                }
            }
        }

        // --- 6. Protected artifacts must still exist ------------------------
        if let Some(snapshot) = env.and_then(|e| e.fixed_snapshot()) {
            let (inv, sc, id) = (ports.inventory.clone(), scope.clone(), snapshot.clone());
            let seen = self
                .read_retry(|| {
                    let (inv, sc, id) = (inv.clone(), sc.clone(), id.clone());
                    async move { inv.get_snapshot(&sc, &id).await }
                })
                .await;
            match seen {
                Ok(Some(_)) => run.report.protected_artifacts_verified = Some(true),
                Ok(None) => {
                    run.report.protected_artifacts_verified = Some(false);
                    run.report.warnings.push(format!(
                        "PROTECTED ARTIFACT MISSING: snapshot {snapshot} was not found after cleanup"
                    ));
                }
                Err(e) => {
                    run.report.protected_artifacts_verified = Some(false);
                    run.report.warnings.push(format!(
                        "protected snapshot {snapshot} could not be verified after cleanup: {e}"
                    ));
                }
            }
        }

        // --- 7. Final state --------------------------------------------------
        let clean = run.report.remaining.is_empty();
        let event = if clean {
            StateEvent::CleanupVerified
        } else {
            StateEvent::CleanupUnverified
        };
        if let Ok(next) = attempt.state.apply(event) {
            attempt.state = next;
        }
        attempt.cleanup_status = if clean {
            CleanupStatus::Verified
        } else {
            CleanupStatus::Incomplete
        };
        let now = ports.clock.now();
        attempt.ended_at = Some(now);
        deployment.state = attempt.state;
        deployment.updated_at = now;
        if attempt.state == DeploymentState::Closed {
            deployment.closed_at = Some(now);
            deployment.public_ipv4 = None;
            deployment.endpoint_base_url = None;
        }
        if let Err(e) = ports.catalog.update_attempt(attempt).await {
            run.report.warnings.push(format!(
                "cleanup result could not be persisted; the next run will reconcile again: {e}"
            ));
        }
        if let Err(e) = ports.catalog.update_deployment(deployment).await {
            run.report
                .warnings
                .push(format!("deployment state could not be persisted: {e}"));
        }
        run.report.final_state = attempt.state;

        if !clean {
            let rate = deployment
                .hourly_rate
                .as_ref()
                .map(|m| format!("about {m} per hour while the server exists (estimate)"))
                .unwrap_or_else(|| "hourly rate unknown".to_owned());
            let server_left = run
                .report
                .remaining
                .iter()
                .any(|r| r.resource.kind == ResourceKind::Server);
            run.report.cost_exposure = Some(if server_left {
                format!("a server may still be billing: {rate}; volumes and IPs bill separately")
            } else {
                "remaining volumes or IPs may still bill at their storage and address rates"
                    .to_owned()
            });
            run.report.recovery_command = Some(format!(
                "scaleway-client cleanup --deployment {}",
                deployment.id
            ));
        }
        if run.state_write_failed && clean {
            run.report
                .warnings
                .push("remote cleanup was verified, but local state had write failures".to_owned());
        }
        self.progress(
            "cleanup",
            format!(
                "attempt {}: {} ({} verified absent, {} remaining)",
                attempt.id,
                attempt.state,
                run.report.verified_absent.len(),
                run.report.remaining.len()
            ),
        );
        run.report
    }
}
