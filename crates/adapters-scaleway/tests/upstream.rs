//! Upstream MCP adapter tests (spec 10.1, "Upstream MCP" row). They run
//! against the in-process fake server with its SYNTHETIC tool set. No live
//! Scaleway call is made.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use scwc_adapters_scaleway::session::{RmcpSession, UpstreamSession};
use scwc_adapters_scaleway::{ScalewayAdapter, SessionKind, UpstreamSettings};
use scwc_application::ports::*;
use scwc_domain::*;
use scwc_test_support::upstream::{FakeFactory, FakeUpstream, Reply};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

struct Rig {
    upstream: FakeUpstream,
    factory: Arc<FakeFactory>,
    adapter: ScalewayAdapter,
    scope: Scope,
}

fn rig_with(settings: UpstreamSettings) -> Rig {
    let upstream = FakeUpstream::new();
    let factory = Arc::new(FakeFactory::new(upstream.clone()));
    let profile = scwc_test_support::profile();
    let scope = profile.scope();
    let adapter = ScalewayAdapter::new(
        factory.clone(),
        BTreeMap::from([(profile.name.clone(), profile)]),
        settings,
    );
    Rig {
        upstream,
        factory,
        adapter,
        scope,
    }
}

fn rig() -> Rig {
    rig_with(UpstreamSettings::default())
}

/// SYNTHETIC server object, shaped after the Instance API.
fn server_json(id: &str, name: &str, state: &str) -> Value {
    json!({
        "id": id, "name": name, "state": state, "commercial_type": "L40S-1-48G",
        "tags": [],
        "volumes": {"0": {"id": "vol-boot", "boot": true, "volume_type": "sbs_volume"}},
        "public_ips": []
    })
}

async fn session(upstream: &FakeUpstream, filters: &[&str]) -> RmcpSession {
    let (client, server) = tokio::io::duplex(1 << 20);
    let (sr, sw) = tokio::io::split(server);
    let (cr, cw) = tokio::io::split(client);
    let filters: Vec<String> = filters.iter().map(|s| (*s).to_owned()).collect();
    upstream.serve_on(sr, sw, &filters);
    RmcpSession::connect_io(cr, cw).await.unwrap()
}

// --- negotiation and enumeration (DISC-02) ------------------------------------

#[tokio::test]
async fn disc_02_negotiates_the_stateless_revision_without_initialize() {
    let upstream = FakeUpstream::new();
    let s = session(&upstream, &[]).await;
    assert_eq!(s.info().protocol_revision.as_deref(), Some("2026-07-28"));
    assert_eq!(s.info().server_name.as_deref(), Some("scaleway-mcp"));
    assert!(!s.list_tools().await.unwrap().is_empty());
}

#[tokio::test]
async fn disc_02_falls_back_to_the_legacy_handshake_when_the_server_is_legacy() {
    let upstream = FakeUpstream::new();
    upstream.set_legacy_only(true);
    let s = session(&upstream, &[]).await;
    assert_eq!(s.info().protocol_revision.as_deref(), Some("2025-11-25"));
    assert!(!s.list_tools().await.unwrap().is_empty());
}

/// A minimal handshake-only server written against the wire format: it
/// knows `initialize` and `tools/list`, and answers "method not found" to
/// anything else, including `server/discover`.
async fn raw_legacy_server(
    stream: tokio::io::DuplexStream,
    seen: Arc<std::sync::Mutex<Vec<String>>>,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let (read, mut write) = tokio::io::split(stream);
    let mut lines = tokio::io::BufReader::new(read).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let method = msg["method"].as_str().unwrap_or_default().to_owned();
        seen.lock().unwrap().push(method.clone());
        let Some(id) = msg.get("id").cloned() else {
            continue;
        };
        let reply = match method.as_str() {
            "initialize" => json!({"jsonrpc": "2.0", "id": id, "result": {
                "protocolVersion": "2025-11-25",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "legacy-server", "version": "1.0.0"}
            }}),
            "tools/list" => json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [{
                "name": "instance_server_get",
                "inputSchema": {"type": "object", "properties": {"server-id": {"type": "string"}, "zone": {"type": "string"}}}
            }]}}),
            _ => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}})
            }
        };
        if write
            .write_all(format!("{reply}\n").as_bytes())
            .await
            .is_err()
        {
            break;
        }
    }
}

#[tokio::test]
async fn disc_02_a_server_without_server_discover_gets_the_legacy_handshake() {
    let (client, server) = tokio::io::duplex(1 << 16);
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    tokio::spawn(raw_legacy_server(server, seen.clone()));
    let (cr, cw) = tokio::io::split(client);
    let s = RmcpSession::connect_io(cr, cw).await.unwrap();
    assert_eq!(s.info().protocol_revision.as_deref(), Some("2025-11-25"));
    assert_eq!(s.info().server_name.as_deref(), Some("legacy-server"));
    let tools = s.list_tools().await.unwrap();
    assert_eq!(tools[0].name, "instance_server_get");
    let methods = seen.lock().unwrap().clone();
    // The stateless probe came first; `initialize` only after it failed.
    let discover = methods.iter().position(|m| m == "server/discover").unwrap();
    let initialize = methods.iter().position(|m| m == "initialize").unwrap();
    assert!(discover < initialize, "{methods:?}");
    assert!(methods.contains(&"notifications/initialized".to_owned()));
}

#[tokio::test]
async fn disc_02_pagination_is_followed_to_the_end() {
    let upstream = FakeUpstream::new();
    let everything = session(&upstream, &[])
        .await
        .list_tools()
        .await
        .unwrap()
        .len();
    upstream.set_page_size(4);
    let before = upstream.list_requests();
    let s = session(&upstream, &[]).await;
    let tools = s.list_tools().await.unwrap();
    assert_eq!(tools.len(), everything);
    assert!(upstream.list_requests() - before >= everything / 4);
    // Resources and templates are enumerated too.
    assert!(s.count_resources().await.unwrap() > 0);
    assert_eq!(s.count_resource_templates().await.unwrap(), 0);
}

// --- capability report (DISC-03, DISC-05, AC-1) ----------------------------------

#[tokio::test]
async fn disc_05_discover_reports_capabilities_without_any_tool_call() {
    let r = rig();
    let report = r.adapter.capabilities(&r.scope).await.unwrap();
    assert!(
        r.upstream.calls().is_empty(),
        "AC-1: discovery performs no call"
    );
    assert_eq!(report.scw_version.as_deref(), Some("2.68.0-fake"));
    assert_eq!(report.protocol_revision.as_deref(), Some("2026-07-28"));
    assert_eq!(report.operations.len(), LogicalOp::ALL.len());
    for op in LogicalOp::ALL {
        assert!(report.supports(op), "{op:?}: {:?}", report.status(op));
    }
    // Every group of the DISC-03 table is present.
    let groups: std::collections::BTreeSet<&str> =
        report.operations.iter().map(|o| o.group.as_str()).collect();
    for g in [
        "scope",
        "products",
        "inventory",
        "server",
        "ip",
        "snapshot",
        "volume",
        "billing",
    ] {
        assert!(groups.contains(g), "{g}");
    }
    // The discovered schemas expose only indexed tags, so the marker goes in
    // the name. This is reported, not assumed away.
    assert_eq!(report.marker_support, MarkerSupport::default());
    assert!(report.notes.iter().any(|n| n.contains("resource name")));
    assert!(report.resources_discovered > 0);
    assert_eq!(report.schema_hash.len(), 64);
}

#[tokio::test]
async fn disc_03_schema_drift_and_missing_tools_are_reported_per_operation() {
    let r = rig();
    r.upstream.remove_tool("billing_consumption_list");
    r.upstream.mutate_tool("instance_server_create", |t| {
        // Upstream renamed a property this adapter sends.
        let props = t["inputSchema"]["properties"].as_object_mut().unwrap();
        let v = props.remove("stopped").unwrap();
        props.insert("start-stopped".into(), v);
    });
    r.upstream.mutate_tool("instance_ip_delete", |t| {
        t["inputSchema"]["required"] = json!(["ip", "confirm-token"]);
        t["inputSchema"]["properties"]["confirm-token"] = json!({"type": "string"});
    });
    let report = r.adapter.capabilities(&r.scope).await.unwrap();
    assert!(!report.supports(LogicalOp::BillingConsumption));
    let Some(OpStatus::Missing { reason }) = report.status(LogicalOp::ServerCreate) else {
        panic!("server create should be missing");
    };
    assert!(reason.contains("schema drift"), "{reason}");
    let Some(OpStatus::Missing { reason }) = report.status(LogicalOp::IpDelete) else {
        panic!("ip delete should be missing");
    };
    assert!(reason.contains("new required property"), "{reason}");
    assert_eq!(
        report.missing(&[
            LogicalOp::ServerCreate,
            LogicalOp::ServerGet,
            LogicalOp::IpDelete
        ]),
        vec![LogicalOp::ServerCreate, LogicalOp::IpDelete]
    );
    // Billing is reported unavailable; nothing is invented (FIN-01).
    let e = r
        .adapter
        .consumption(&r.scope, "2026-12")
        .await
        .unwrap_err();
    assert!(matches!(e, BillingError::Unavailable(_)));
    // A drifted mutation is refused before anything is sent.
    let err = r
        .adapter
        .delete_ip(&r.scope, &PublicIpId::new("ip-1").unwrap())
        .await
        .unwrap_err();
    assert_eq!(err.class, FailureClass::Contract);
    assert!(r.upstream.calls().is_empty());
}

#[tokio::test]
async fn disc_03_registry_cache_reports_schema_changes_between_runs() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("registry-cache.json");
    let settings = UpstreamSettings {
        registry_cache: Some(cache.clone()),
        ..Default::default()
    };
    let first = rig_with(settings.clone());
    let a = first.adapter.capabilities(&first.scope).await.unwrap();
    assert!(!a.notes.iter().any(|n| n.contains("changed since")));
    // Same server, new process: no change.
    let second = rig_with(settings.clone());
    let b = second.adapter.capabilities(&second.scope).await.unwrap();
    assert_eq!(a.schema_hash, b.schema_hash);
    assert!(!b.notes.iter().any(|n| n.contains("changed since")));
    // The upstream schema changes: the cached registry is invalidated.
    let third = rig_with(settings);
    third.upstream.mutate_tool("instance_server_get", |t| {
        t["inputSchema"]["properties"]["extra"] = json!({"type": "string"});
    });
    let c = third.adapter.capabilities(&third.scope).await.unwrap();
    assert_ne!(a.schema_hash, c.schema_hash);
    assert!(c.notes.iter().any(|n| n.contains("changed since")));
}

// --- least privilege (DISC-04) ---------------------------------------------------------

#[tokio::test]
async fn disc_04_inventory_uses_only_the_read_only_session() {
    let r = rig();
    r.upstream
        .on("instance_server_list", vec![Reply::Json(json!([]))]);
    assert!(r.adapter.list_servers(&r.scope).await.unwrap().is_empty());
    assert_eq!(r.factory.opened(), vec![SessionKind::ReadOnly]);
    // The read-only session does not even contain a mutating tool.
    let s = session(
        &r.upstream,
        &[
            "read-only=true",
            "namespaces=instance,block,billing,account",
        ],
    )
    .await;
    let tools = s.list_tools().await.unwrap();
    assert!(tools.iter().all(|t| t.read_only_hint == Some(true)));
    assert!(
        !tools
            .iter()
            .any(|t| t.name.ends_with("_delete") || t.name.ends_with("_create"))
    );
    assert!(!tools.iter().any(|t| t.name.starts_with("iam_")));
}

#[tokio::test]
async fn art_03_the_runtime_session_cannot_delete_a_snapshot() {
    let r = rig();
    let filters = SessionKind::Runtime.serve_filters();
    let refs: Vec<&str> = filters.iter().map(String::as_str).collect();
    let s = session(&r.upstream, &refs).await;
    let tools = s.list_tools().await.unwrap();
    assert!(tools.iter().any(|t| t.name == "instance_server_delete"));
    assert!(!tools.iter().any(|t| t.name.contains("snapshot")), "INV-3");
    // And the port used by cleanup has no such method; deletion goes
    // through the dedicated port and its dedicated session.
    r.upstream
        .on("block_snapshot_delete", vec![Reply::Json(Value::Null)]);
    r.adapter
        .delete_snapshot(&r.scope, &SnapshotId::new("snap-1").unwrap())
        .await
        .unwrap();
    assert_eq!(r.factory.opened(), vec![SessionKind::SnapshotDelete]);
}

// --- exact arguments, no unintended calls ---------------------------------------------

#[tokio::test]
async fn life_03_create_from_snapshot_sends_exact_verified_arguments() {
    let r = rig();
    let marker = OwnershipMarker::new(DeploymentId::generate(), AttemptId::generate());
    r.upstream.on(
        "instance_server_create",
        vec![Reply::Json(server_json(
            "srv-1",
            &marker.resource_name(),
            "stopped",
        ))],
    );
    let server = r
        .adapter
        .create_server(
            &r.scope,
            &CreateServerRequest {
                root_volume_gb: None,
                name: marker.resource_name(),
                tags: marker.tags(),
                commercial_type: CommercialType::new("L40S-1-48G").unwrap(),
                boot: BaseSource::Snapshot(
                    SnapshotId::new("1b552e81-401d-4c15-b0b2-3c89e2d46c28").unwrap(),
                ),
            },
        )
        .await
        .unwrap();
    assert_eq!(server.id.as_str(), "srv-1");
    assert_eq!(server.volumes[0].id.as_str(), "vol-boot");
    let calls = r.upstream.calls();
    assert_eq!(calls.len(), 1, "exactly one upstream call");
    assert_eq!(calls[0].0, "instance_server_create");
    assert_eq!(
        calls[0].1,
        json!({
            "image": "none",
            "root-volume": "block:1b552e81-401d-4c15-b0b2-3c89e2d46c28",
            "type": "L40S-1-48G",
            "name": marker.resource_name(),
            "ip": "none",
            "dynamic-ip-required": "false",
            "stopped": "true",
            "zone": "fr-par-2",
            "project-id": "22222222-2222-2222-2222-222222222222"
        })
    );
}

#[tokio::test]
async fn life_05_delete_server_never_cascades() {
    let r = rig();
    r.upstream
        .on("instance_server_delete", vec![Reply::Json(Value::Null)]);
    r.adapter
        .delete_server(&r.scope, &InstanceId::new("srv-1").unwrap())
        .await
        .unwrap();
    assert_eq!(
        r.upstream.calls_of("instance_server_delete"),
        vec![
            json!({"server-id": "srv-1", "with-volumes": "none", "with-ip": "false", "zone": "fr-par-2"})
        ]
    );
    // The cascading tools exist upstream and are never used.
    assert!(r.upstream.calls_of("instance_server_terminate").is_empty());
}

#[tokio::test]
async fn life_03_ip_is_allocated_attached_to_the_server_when_upstream_allows() {
    let r = rig();
    r.upstream.on(
        "instance_ip_create",
        vec![Reply::Json(json!({"ip": {
            "id": "ip-1", "address": "51.15.0.9", "tags": [], "server": {"id": "srv-1", "name": "x"}
        }}))],
    );
    let ip = r
        .adapter
        .allocate_ip(
            &r.scope,
            &["t".into()],
            Some(&InstanceId::new("srv-1").unwrap()),
        )
        .await
        .unwrap();
    assert_eq!(ip.address.unwrap().to_string(), "51.15.0.9");
    assert_eq!(ip.attached_server.unwrap().as_str(), "srv-1");
    // Tags are not sent: the schema has only the indexed form.
    assert_eq!(
        r.upstream.calls_of("instance_ip_create"),
        vec![json!({
            "zone": "fr-par-2",
            "project-id": "22222222-2222-2222-2222-222222222222",
            "type": "routed_ipv4",
            "server": "srv-1"
        })]
    );
}

#[tokio::test]
async fn sec_05_a_created_server_without_our_name_is_not_trusted() {
    let r = rig();
    r.upstream.on(
        "instance_server_create",
        vec![Reply::Json(server_json(
            "srv-1",
            "somebody-elses-name",
            "stopped",
        ))],
    );
    let err = r
        .adapter
        .create_server(
            &r.scope,
            &CreateServerRequest {
                root_volume_gb: None,
                name: "scwc-expected".into(),
                tags: vec![],
                commercial_type: CommercialType::new("L40S-1-48G").unwrap(),
                boot: BaseSource::Image("ubuntu_noble".into()),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.class, FailureClass::Ambiguous);
}

/// Found live on 12 December 2026: the GPU image's default root volume is
/// too small for an inference snap, so an image boot can ask for a size.
#[tokio::test]
async fn build_01_an_image_boot_can_size_its_root_volume() {
    let r = rig();
    r.upstream.on(
        "instance_server_create",
        vec![Reply::Json(server_json("srv-1", "scwc-sized", "stopped"))],
    );
    let request = |boot: BaseSource, gb: Option<u32>| CreateServerRequest {
        root_volume_gb: gb,
        name: "scwc-sized".into(),
        tags: vec![],
        commercial_type: CommercialType::new("L4-1-24G").unwrap(),
        boot,
    };
    r.adapter
        .create_server(
            &r.scope,
            &request(BaseSource::Image("ubuntu_noble".into()), Some(60)),
        )
        .await
        .unwrap();
    r.adapter
        .create_server(
            &r.scope,
            &request(BaseSource::Image("ubuntu_noble".into()), None),
        )
        .await
        .unwrap();
    let calls = r.upstream.calls_of("instance_server_create");
    assert_eq!(calls[0]["root-volume"], "sbs:60GB");
    assert_eq!(calls[0]["image"], "ubuntu_noble");
    // No size requested: the image default is kept.
    assert!(calls[1].get("root-volume").is_none());
}

// --- tool errors, malformed results (DISC-03, LIFE-04) -----------------------------------

#[tokio::test]
async fn life_04_tool_errors_are_classified_structurally() {
    let r = rig();
    let req = CreateServerRequest {
        root_volume_gb: None,
        name: "n".into(),
        tags: vec![],
        commercial_type: CommercialType::new("L40S-1-48G").unwrap(),
        boot: BaseSource::Image("ubuntu_noble".into()),
    };
    for (text, class) in [
        (
            "Error: scaleway-sdk-go: resource L40S-1-48G is out of stock",
            FailureClass::Capacity,
        ),
        (
            "Error: scaleway-sdk-go: insufficient permissions: write",
            FailureClass::Permission,
        ),
        (
            "Error: scaleway-sdk-go: http error 412 Precondition Failed",
            FailureClass::Ambiguous,
        ),
        (
            "Error: scaleway-sdk-go: quota exceeded(s): servers",
            FailureClass::Policy,
        ),
    ] {
        r.upstream
            .on("instance_server_create", vec![Reply::Error(text.into())]);
        let err = r.adapter.create_server(&r.scope, &req).await.unwrap_err();
        assert_eq!(err.class, class, "{text}");
    }
}

#[tokio::test]
async fn disc_03_malformed_and_unknown_results_are_rejected() {
    let r = rig();
    let id = InstanceId::new("srv-1").unwrap();
    for reply in [
        Reply::Text("<html>gateway error</html>".into()),
        Reply::Json(json!({"name": "no id here"})),
        Reply::Json(json!(["unexpected", "list"])),
        Reply::Json(json!({"id": "srv-1", "state": 5, "commercial_type": "X"})),
    ] {
        r.upstream.on("instance_server_get", vec![reply.clone()]);
        let err = r.adapter.get_server(&r.scope, &id).await.unwrap_err();
        assert_eq!(err.class, FailureClass::Contract, "{reply:?}");
    }
}

#[tokio::test]
async fn life_05_absence_needs_both_not_found_and_a_list_without_the_id() {
    let r = rig();
    let id = InstanceId::new("srv-1").unwrap();
    let not_found =
        Reply::Error("Error: scaleway-sdk-go: resource server with ID srv-1 is not found".into());

    // Not found, and the list does not contain it: authoritative absence.
    r.upstream
        .on("instance_server_get", vec![not_found.clone()]);
    r.upstream
        .on("instance_server_list", vec![Reply::Json(json!([]))]);
    assert_eq!(r.adapter.get_server(&r.scope, &id).await.unwrap(), None);

    // Not found, but the list still shows it: ambiguous, never "absent".
    r.upstream.on(
        "instance_server_list",
        vec![Reply::Json(json!([server_json("srv-1", "n", "stopped")]))],
    );
    let err = r.adapter.get_server(&r.scope, &id).await.unwrap_err();
    assert_eq!(err.class, FailureClass::Ambiguous);

    // Not found, and the list cannot be read: an error, never "absent".
    r.upstream.on(
        "instance_server_list",
        vec![Reply::Error("Error: timeout".into())],
    );
    assert!(r.adapter.get_server(&r.scope, &id).await.is_err());

    // An unrecognized error on get is never read as absence.
    r.upstream.on(
        "instance_server_get",
        vec![Reply::Error("Error: 500 internal".into())],
    );
    assert!(r.adapter.get_server(&r.scope, &id).await.is_err());
}

// --- lost responses, cancellation, reconnect (LIFE-07, SEC-02) ----------------------------

fn fast() -> UpstreamSettings {
    UpstreamSettings {
        api_timeout: Duration::from_millis(300),
        ..Default::default()
    }
}

#[tokio::test]
async fn life_07_a_mutation_without_a_response_is_ambiguous_never_a_clean_failure() {
    let r = rig_with(fast());
    let id = InstanceId::new("srv-1").unwrap();
    // The call times out and is cancelled: its effect is unknown.
    r.upstream.on("instance_server_start", vec![Reply::Hang]);
    let err = r.adapter.start_server(&r.scope, &id).await.unwrap_err();
    assert_eq!(err.class, FailureClass::Ambiguous);
    // The connection drops mid-call: same.
    r.upstream.on("instance_server_stop", vec![Reply::Drop]);
    let err = r.adapter.stop_server(&r.scope, &id).await.unwrap_err();
    assert_eq!(err.class, FailureClass::Ambiguous);
    // The mutation was sent exactly once each: never blindly repeated.
    assert_eq!(r.upstream.calls_of("instance_server_start").len(), 1);
    assert_eq!(r.upstream.calls_of("instance_server_stop").len(), 1);
}

#[tokio::test]
async fn life_07_a_read_without_a_response_is_a_timeout_and_the_session_restarts() {
    let r = rig_with(fast());
    r.upstream.on(
        "instance_server_list",
        vec![Reply::Hang, Reply::Json(json!([]))],
    );
    let err = r.adapter.list_servers(&r.scope).await.unwrap_err();
    assert_eq!(err.class, FailureClass::Timeout);
    assert!(err.is_transient());
    let before = r.upstream.connections();
    // The next call reconnects with a fresh child and succeeds.
    assert!(r.adapter.list_servers(&r.scope).await.unwrap().is_empty());
    assert_eq!(r.upstream.connections(), before + 1);
    assert_eq!(
        r.factory.opened(),
        vec![SessionKind::ReadOnly, SessionKind::ReadOnly]
    );
}

// --- inventory, billing and product parsing with synthetic payloads -----------------------

#[tokio::test]
async fn inventory_and_billing_parse_synthetic_payloads() {
    let r = rig();
    r.upstream.on(
        "block_volume_list",
        vec![Reply::Json(json!({"volumes": [{
            "id": "vol-1", "name": "data", "tags": ["a"], "size": 100000000000u64,
            "type": "sbs_5k", "status": "in_use", "parent_snapshot_id": "snap-1",
            "references": [{"product_resource_type": "instance_server", "product_resource_id": "srv-1"}]
        }]}))],
    );
    r.upstream.on(
        "instance_volume_list",
        vec![Reply::Json(json!([{"id": "vol-local", "name": "l", "volume_type": "l_ssd", "state": "available", "size": 20000000000u64}]))],
    );
    let volumes = r.adapter.list_volumes(&r.scope).await.unwrap();
    assert_eq!(volumes.len(), 2);
    assert_eq!(
        volumes[0].attached_server.as_ref().unwrap().as_str(),
        "srv-1"
    );
    assert_eq!(
        volumes[0].parent_snapshot.as_ref().unwrap().as_str(),
        "snap-1"
    );
    assert_eq!(volumes[1].volume_type.as_deref(), Some("l_ssd"));

    r.upstream.on(
        "block_snapshot_get",
        vec![Reply::Json(json!({"id": "snap-1", "name": "golden", "status": "available", "size": 1, "class": "sbs", "parent_volume": {"id": "vol-0"}}))],
    );
    let snap = r
        .adapter
        .get_snapshot(&r.scope, &SnapshotId::new("snap-1").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(snap.is_available());

    r.upstream.on(
        "billing_consumption_list",
        vec![Reply::Json(json!({"consumptions": [
            {"value": {"currency_code": "EUR", "units": 3, "nanos": 500000000}, "category_name": "Compute", "product_name": "L40S-1-48G"}
        ], "updated_at": "2026-12-12T08:00:00Z"}))],
    );
    let report = r.adapter.consumption(&r.scope, "2026-12").await.unwrap();
    assert_eq!(
        report.lines[0].money.to_string(),
        "3.500000000 EUR (excl. tax)"
    );
    assert_eq!(
        r.upstream.calls_of("billing_consumption_list"),
        // Organization and project together are rejected by the real API
        // (oneof project_identifier, observed live on scw 2.68.0).
        vec![json!({
            "billing-period": "2026-12",
            "project-id": "22222222-2222-2222-2222-222222222222"
        })]
    );
    r.upstream.on(
        "billing_consumption_list",
        vec![Reply::Error(
            "Error: scaleway-sdk-go: insufficient permissions: BillingReadOnly".into(),
        )],
    );
    assert!(matches!(
        r.adapter.consumption(&r.scope, "2026-12").await,
        Err(BillingError::Permission(_))
    ));

    r.upstream.on(
        "instance_server-type_list",
        vec![Reply::Json(json!([
            {"name": "L40S-1-48G", "hourly_price": 1.4, "arch": "x86_64", "gpu": 1},
            {"name": "GP1-XS", "hourly_price": 0.091, "arch": "x86_64", "gpu": 0}
        ]))],
    );
    r.upstream.on(
        "instance_server-type_get",
        vec![Reply::Json(json!({"servers": {
            "L40S-1-48G": {"availability": "shortage"},
            "H100-1-80G": {"availability": "scarce"}
        }}))],
    );
    let types: Vec<CommercialType> = ["L40S-1-48G", "L40S-2-48G", "H100-1-80G"]
        .iter()
        .map(|t| CommercialType::new(*t).unwrap())
        .collect();
    let products = r.adapter.products(&r.scope, &types).await.unwrap();
    assert_eq!(products[&types[0]].availability, Availability::OutOfStock);
    assert_eq!(
        products[&types[0]]
            .hourly_rate
            .as_ref()
            .unwrap()
            .amount
            .to_string(),
        "1.4"
    );
    assert_eq!(products[&types[2]].availability, Availability::Scarce);
    assert!(products[&types[2]].hourly_rate.is_none());
    // A type absent from both answers is simply not in the map.
    assert!(!products.contains_key(&types[1]));
}

#[tokio::test]
async fn sec_01_scope_validation_checks_project_and_organization() {
    let r = rig();
    r.upstream.on(
        "account_project_get",
        vec![Reply::Json(json!({
            "id": "22222222-2222-2222-2222-222222222222",
            "organization_id": "11111111-1111-1111-1111-111111111111", "name": "p"
        }))],
    );
    let v = r.adapter.validate_scope(&r.scope).await.unwrap();
    assert!(v.project_accessible);
    assert_eq!(v.organization_matches, Some(true));

    r.upstream.on(
        "account_project_get",
        vec![Reply::Json(json!({"id": "22222222-2222-2222-2222-222222222222", "organization_id": "99999999-9999-9999-9999-999999999999"}))],
    );
    assert_eq!(
        r.adapter
            .validate_scope(&r.scope)
            .await
            .unwrap()
            .organization_matches,
        Some(false)
    );
    r.upstream.on(
        "account_project_get",
        vec![Reply::Error(
            "Error: scaleway-sdk-go: insufficient permissions".into(),
        )],
    );
    assert!(
        !r.adapter
            .validate_scope(&r.scope)
            .await
            .unwrap()
            .project_accessible
    );

    // A scope outside the profile's project is refused locally.
    let mut foreign = r.scope.clone();
    foreign.project = ProjectId::new("33333333-3333-3333-3333-333333333333").unwrap();
    r.upstream.clear_calls();
    assert!(r.adapter.list_servers(&foreign).await.is_err());
    assert!(r.upstream.calls().is_empty());
}

#[tokio::test]
async fn no_unintended_upstream_tools_are_ever_called() {
    let r = rig();
    let id = InstanceId::new("srv-1").unwrap();
    let vol = VolumeId::new("vol-1").unwrap();
    let ip = PublicIpId::new("ip-1").unwrap();
    for tool in [
        "instance_server_start",
        "instance_server_stop",
        "instance_server_delete",
        "instance_server_attach-volume",
        "instance_server_detach-volume",
        "block_volume_delete",
        "block_volume_update",
        "instance_ip_attach",
        "instance_ip_delete",
    ] {
        r.upstream.on(tool, vec![Reply::Json(Value::Null)]);
    }
    r.adapter.start_server(&r.scope, &id).await.unwrap();
    r.adapter.stop_server(&r.scope, &id).await.unwrap();
    r.adapter.attach_volume(&r.scope, &id, &vol).await.unwrap();
    r.adapter.detach_volume(&r.scope, &id, &vol).await.unwrap();
    r.adapter
        .label_volume(&r.scope, &vol, "scwc-x-vol0")
        .await
        .unwrap();
    r.adapter.delete_volume(&r.scope, &vol).await.unwrap();
    r.adapter.attach_ip(&r.scope, &ip, &id).await.unwrap();
    r.adapter.delete_ip(&r.scope, &ip).await.unwrap();
    r.adapter.delete_server(&r.scope, &id).await.unwrap();
    let called: Vec<String> = r.upstream.calls().into_iter().map(|(t, _)| t).collect();
    assert_eq!(
        called,
        vec![
            "instance_server_start",
            "instance_server_stop",
            "instance_server_attach-volume",
            "instance_server_detach-volume",
            "block_volume_update",
            "block_volume_delete",
            "instance_ip_attach",
            "instance_ip_delete",
            "instance_server_delete",
        ]
    );
    // Every call carried the scope's zone and nothing else unexpected.
    for (_, args) in r.upstream.calls() {
        assert_eq!(args["zone"], "fr-par-2");
    }
    assert_eq!(r.factory.opened(), vec![SessionKind::Runtime]);
}

// --- delegation: UpstreamGateway (design v2, section 8) -----------------------

/// The rig with the SYNTHETIC delegation tools added.
fn delegation_rig() -> Rig {
    let r = rig_with(fast());
    r.upstream
        .add_tools(scwc_test_support::upstream::delegation_tools());
    r
}

fn args(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn filters(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_owned()).collect()
}

#[tokio::test]
async fn deleg_list_tools_reports_every_discovered_tool_and_what_is_read_only() {
    let r = delegation_rig();
    r.upstream.set_page_size(7);
    let tools = r.adapter.list_tools(&r.scope).await.unwrap();
    let get = |name: &str| tools.iter().find(|t| t.name == name).unwrap();
    // read_only is what the read-only session discovered, not the name.
    assert!(get("vpc_private-network_list").read_only);
    assert!(!get("vpc_private-network_create").read_only);
    assert!(!get("instance_server_ssh").read_only);
    // Namespace, resource and verb come from the server's `_meta`.
    let clear = get("instance_security-group_clear");
    assert_eq!(
        (
            clear.namespace.as_str(),
            clear.resource.as_str(),
            clear.verb.as_str()
        ),
        ("instance", "security-group", "clear")
    );
    assert_eq!(clear.input_schema["required"], json!(["security-group-id"]));
    // Enumeration: one read-only session and one listing session, the
    // second closed again. Nothing was called, and the list is cached.
    assert_eq!(
        r.upstream.served(),
        vec![filters(&["read-only=true"]), filters(&["read-only=false"])]
    );
    assert_eq!(
        r.factory.opened(),
        vec![SessionKind::ReadOnlyAll, SessionKind::Enumerate]
    );
    let again = r.adapter.list_tools(&r.scope).await.unwrap();
    assert_eq!(again, tools);
    assert_eq!(r.upstream.connections(), 2);
    assert!(r.upstream.calls().is_empty());
}

#[tokio::test]
async fn deleg_a_tool_without_meta_is_described_from_its_name_and_confirmed_by_the_session() {
    let r = delegation_rig();
    for tool in ["instance_image_list", "instance_server_reboot"] {
        r.upstream.mutate_tool(tool, |t| {
            t.as_object_mut().unwrap().remove("_meta");
        });
    }
    let tools = r.adapter.list_tools(&r.scope).await.unwrap();
    let image = tools
        .iter()
        .find(|t| t.name == "instance_image_list")
        .unwrap();
    assert_eq!(
        (
            image.namespace.as_str(),
            image.resource.as_str(),
            image.verb.as_str()
        ),
        ("instance", "image", "list")
    );
    assert!(image.read_only);
    // The name split is not trusted for a mutation: the session filtered
    // to that namespace must list the tool. The fake filters on `_meta`,
    // so here it does not, and nothing is called (INV-4).
    let err = r
        .adapter
        .call(
            &r.scope,
            "instance_server_reboot",
            &args(&[("server-id", "srv-1")]),
            DelegationClass::Action,
        )
        .await
        .unwrap_err();
    assert_eq!(err.class, FailureClass::Contract);
    assert!(err.message.contains("delegation:instance"), "{err}");
    assert!(r.upstream.calls().is_empty());
}

#[tokio::test]
async fn deleg_reads_run_in_the_read_only_session_with_scope_defaults() {
    let r = delegation_rig();
    r.upstream.on(
        "vpc_private-network_list",
        vec![Reply::Json(json!([{"id": "pn-1", "name": "lan"}]))],
    );
    let v = r
        .adapter
        .call(
            &r.scope,
            "vpc_private-network_list",
            &args(&[("name", "lan")]),
            DelegationClass::Read,
        )
        .await
        .unwrap();
    assert_eq!(v[0]["id"], "pn-1");
    // Region from the zone, the profile's project; the organization is not
    // sent next to the project.
    assert_eq!(
        r.upstream.calls_of("vpc_private-network_list"),
        vec![json!({
            "name": "lan",
            "region": "fr-par",
            "project-id": "22222222-2222-2222-2222-222222222222"
        })]
    );
    assert_eq!(
        r.upstream.calls_with_filters(),
        vec![(
            "vpc_private-network_list".to_owned(),
            filters(&["read-only=true"])
        )]
    );
    // A read never opens a mutating session, not even to enumerate.
    assert_eq!(r.factory.opened(), vec![SessionKind::ReadOnlyAll]);
}

#[tokio::test]
async fn deleg_a_mutating_tool_cannot_be_called_as_a_read() {
    let r = delegation_rig();
    let err = r
        .adapter
        .call(
            &r.scope,
            "vpc_private-network_delete",
            &args(&[("private-network-id", "pn-1")]),
            DelegationClass::Read,
        )
        .await
        .unwrap_err();
    assert_eq!(err.class, FailureClass::Contract);
    assert!(err.message.contains("read-only-all"), "{err}");
    assert!(r.upstream.calls().is_empty());
}

#[tokio::test]
async fn deleg_mutations_run_in_a_session_of_exactly_the_tools_namespace() {
    let r = delegation_rig();
    r.upstream.on(
        "vpc_private-network_create",
        vec![Reply::Json(json!({"id": "pn-9", "name": "lan"}))],
    );
    r.upstream
        .on("vpc_private-network_delete", vec![Reply::Json(Value::Null)]);
    r.upstream.on(
        "iam_ssh-key_create",
        vec![Reply::Json(json!({"id": "key-1"}))],
    );
    let created = r
        .adapter
        .call(
            &r.scope,
            "vpc_private-network_create",
            &args(&[("name", "lan")]),
            DelegationClass::Create,
        )
        .await
        .unwrap();
    assert_eq!(created["id"], "pn-9");
    r.adapter
        .call(
            &r.scope,
            "vpc_private-network_delete",
            &args(&[("private-network-id", "pn-9")]),
            DelegationClass::Delete,
        )
        .await
        .unwrap();
    r.adapter
        .call(
            &r.scope,
            "iam_ssh-key_create",
            &args(&[("public-key", "ssh-ed25519 AAAA test")]),
            DelegationClass::Create,
        )
        .await
        .unwrap();
    let vpc = filters(&["read-only=false", "namespaces=vpc"]);
    let iam = filters(&["read-only=false", "namespaces=iam"]);
    assert_eq!(
        r.upstream.calls_with_filters(),
        vec![
            ("vpc_private-network_create".to_owned(), vpc.clone()),
            ("vpc_private-network_delete".to_owned(), vpc.clone()),
            ("iam_ssh-key_create".to_owned(), iam.clone()),
        ]
    );
    // One session per namespace, created on demand and reused.
    assert_eq!(
        r.factory.opened(),
        vec![
            SessionKind::ReadOnlyAll,
            SessionKind::Enumerate,
            SessionKind::Delegation("vpc".to_owned()),
            SessionKind::Delegation("iam".to_owned()),
        ]
    );
    // No mutating session was ever started read-only or unfiltered,
    // except the listing-only one.
    let served = r.upstream.served();
    assert_eq!(served.iter().filter(|f| **f == vpc).count(), 1);
    assert_eq!(served.iter().filter(|f| **f == iam).count(), 1);
    // The typed contract sessions are untouched by delegation.
    assert!(!r.factory.opened().contains(&SessionKind::Runtime));
}

#[tokio::test]
async fn deleg_arguments_are_checked_against_the_discovered_schema_before_any_call() {
    let r = delegation_rig();
    let call = |tool: &'static str, a: Vec<(&'static str, &'static str)>, class| {
        let adapter = &r.adapter;
        let scope = &r.scope;
        async move { adapter.call(scope, tool, &args(&a), class).await }
    };
    // Unknown argument.
    let e = call(
        "instance_security-group_update",
        vec![("security-group-id", "sg-1"), ("colour", "red")],
        DelegationClass::Update,
    )
    .await
    .unwrap_err();
    assert_eq!(e.class, FailureClass::Configuration);
    assert!(e.message.contains("\"colour\""), "{e}");
    // Missing required argument.
    let e = call(
        "instance_security-group_delete",
        vec![],
        DelegationClass::Delete,
    )
    .await
    .unwrap_err();
    assert_eq!(e.class, FailureClass::Configuration);
    assert!(e.message.contains("\"security-group-id\""), "{e}");
    // Enumeration mismatch (the fixture gives `with-volumes` an enum).
    let e = call(
        "instance_server_delete",
        vec![("server-id", "srv-1"), ("with-volumes", "everything")],
        DelegationClass::Delete,
    )
    .await
    .unwrap_err();
    assert_eq!(e.class, FailureClass::Configuration);
    assert!(e.message.contains("\"with-volumes\""), "{e}");
    // Indexed list arguments are not in the closed schema: explicit refusal.
    let e = call(
        "block_volume_update",
        vec![("volume-id", "vol-1"), ("tags.0", "x")],
        DelegationClass::Update,
    )
    .await
    .unwrap_err();
    assert!(e.message.contains("\"tags.0\""), "{e}");
    // Another project than the profile's own is never addressed (SEC-05).
    let e = call(
        "instance_security-group_list",
        vec![("project-id", "33333333-3333-3333-3333-333333333333")],
        DelegationClass::Read,
    )
    .await
    .unwrap_err();
    assert!(e.message.contains("\"project-id\""), "{e}");
    // A tool that was never discovered.
    let e = call("instance_unicorn_create", vec![], DelegationClass::Create)
        .await
        .unwrap_err();
    assert_eq!(e.class, FailureClass::Contract);
    assert!(r.upstream.calls().is_empty(), "nothing was sent");
}

#[tokio::test]
async fn deleg_schema_types_are_honoured_and_unknown_types_fail_explicitly() {
    let r = delegation_rig();
    r.upstream
        .mutate_tool("instance_security-group_create", |t| {
            t["inputSchema"]["properties"]["stateful"]["type"] = json!("boolean");
            t["inputSchema"]["properties"]["description"]["type"] = json!("object");
        });
    r.upstream.on(
        "instance_security-group_create",
        vec![Reply::Json(json!({"security_group": {"id": "sg-1"}}))],
    );
    r.adapter
        .call(
            &r.scope,
            "instance_security-group_create",
            &args(&[("name", "web"), ("stateful", "true")]),
            DelegationClass::Create,
        )
        .await
        .unwrap();
    let sent = &r.upstream.calls_of("instance_security-group_create")[0];
    assert_eq!(sent["stateful"], json!(true));
    assert_eq!(sent["zone"], "fr-par-2");
    let e = r
        .adapter
        .call(
            &r.scope,
            "instance_security-group_create",
            &args(&[("stateful", "maybe")]),
            DelegationClass::Create,
        )
        .await
        .unwrap_err();
    assert!(e.message.contains("\"stateful\""), "{e}");
    let e = r
        .adapter
        .call(
            &r.scope,
            "instance_security-group_create",
            &args(&[("description", "{}")]),
            DelegationClass::Create,
        )
        .await
        .unwrap_err();
    assert_eq!(e.class, FailureClass::Contract);
    assert_eq!(r.upstream.calls().len(), 1);
}

#[tokio::test]
async fn deleg_errors_are_classified_and_a_lost_mutation_is_ambiguous() {
    let r = delegation_rig();
    let sg = args(&[("security-group-id", "sg-1")]);
    r.upstream.on(
        "instance_security-group_delete",
        vec![
            Reply::Error("Error: insufficient permissions: write".into()),
            Reply::Error("Error: resource security_group is not found".into()),
            Reply::Drop,
        ],
    );
    let call = || {
        r.adapter.call(
            &r.scope,
            "instance_security-group_delete",
            &sg,
            DelegationClass::Delete,
        )
    };
    assert_eq!(call().await.unwrap_err().class, FailureClass::Permission);
    assert_eq!(call().await.unwrap_err().class, FailureClass::Configuration);
    // The connection drops mid-call: the effect is unknown.
    assert_eq!(call().await.unwrap_err().class, FailureClass::Ambiguous);
    assert_eq!(
        r.upstream.calls_of("instance_security-group_delete").len(),
        3
    );
    // A read that hangs is a timeout, not an unknown mutation.
    r.upstream
        .on("instance_security-group_list", vec![Reply::Hang]);
    let e = r
        .adapter
        .call(
            &r.scope,
            "instance_security-group_list",
            &args(&[]),
            DelegationClass::Read,
        )
        .await
        .unwrap_err();
    assert_eq!(e.class, FailureClass::Timeout);
}

#[tokio::test]
async fn deleg_results_without_json_are_returned_not_reported_as_failures() {
    let r = delegation_rig();
    r.upstream.on(
        "instance_server_reboot",
        vec![
            Reply::Text("Command executed successfully (no output)".into()),
            Reply::Text("rebooting \u{1b}[31mnow".into()),
        ],
    );
    let a = args(&[("server-id", "srv-1")]);
    let call = || {
        r.adapter.call(
            &r.scope,
            "instance_server_reboot",
            &a,
            DelegationClass::Action,
        )
    };
    assert_eq!(call().await.unwrap(), Value::Null);
    // The mutation ran: its odd output is data, sanitized, not an error.
    let text = call().await.unwrap();
    assert!(text.as_str().unwrap().starts_with("rebooting"));
    assert!(!text.as_str().unwrap().contains('\u{1b}'));
}
