//! CLI/MCP parity and local MCP contract tests (spec 10.1 "Parity" and
//! "Security" rows, AC-6). The CLI calls `App` methods directly; the MCP
//! server calls the same methods through `tools::call`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use rust_decimal::Decimal;
use scwc_adapters_scaleway::session::{RmcpSession, UpstreamSession};
use scwc_application::app::App;
use scwc_application::app_services::ManifestSource;
use scwc_application::catalog::ManifestFormat;
use scwc_application::error::ErrorKind;
use scwc_application::guest::{JOB_HELPER_PATH, JobRequest, RunRequest};
use scwc_application::service::{DeployServiceOptions, DestroyOptions};
use scwc_domain::EntityKind;
use scwc_mcp_server::{ServeOptions, serve_io, serve_io_with, tool_result, tools};
use scwc_test_support::*;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

fn app(h: &Harness) -> App {
    App::new(
        h.ports.clone(),
        test_config(),
        "test:1:0".into(),
        CancellationToken::new(),
    )
}

const READ_TOOLS: [&str; 11] = [
    "discover_capabilities",
    "validate_connection",
    "list_environments",
    "get_environment",
    "list_resources",
    "get_deployment",
    "get_operation_status",
    "get_consumption",
    "estimate_deployment_cost",
    "find_idle_resources",
    "find_orphaned_resources",
];
/// Design v2, section 9: the read tools the second build adds.
const V2_READ_TOOLS: [&str; 8] = [
    "resource_discover",
    "catalog_search",
    "catalog_get",
    "service_estimate",
    "service_status",
    "service_logs",
    "budget_status",
    "cost_forecast",
];
/// Design v2, section 9: the tools that write, bill or destroy.
const V2_WORKFLOW_TOOLS: [&str; 14] = [
    "resource_manage",
    "catalog_register",
    "catalog_remove",
    "artifact_build",
    "artifact_capture",
    "service_deploy",
    "service_execute",
    "service_transfer",
    "service_suspend",
    "service_resume",
    "service_destroy",
    "budget_configure",
    "usage_optimize",
    "instance_create",
];
/// The inference appliance builder: one read tool, five that act.
const INFERENCE_TOOLS: [&str; 6] = [
    "inference_snap_status",
    "inference_snap_build",
    "inference_snap_validate",
    "inference_snap_capture",
    "inference_snap_deploy",
    "inference_snap_destroy",
];
/// The on-demand Android test environment: one read tool, four that act.
const ANBOX_TOOLS: [&str; 5] = [
    "anbox_status",
    "anbox_prepare",
    "anbox_run",
    "anbox_session",
    "anbox_destroy",
];
const WORKFLOW_TOOLS: [&str; 11] = [
    "register_environment",
    "build_environment",
    "capture_environment",
    "restore_volume",
    "deploy_environment",
    "install_application",
    "destroy_environment_runtime",
    "cleanup_failed_deployments",
    "plan_optimization",
    "apply_optimization",
    "cancel_operation",
];

#[test]
fn mcp_02_03_exactly_the_specified_tools_exist_with_strict_schemas() {
    let names: BTreeSet<&str> = tools::TOOLS.iter().map(|t| t.name).collect();
    // The 22 tools of the first build, unchanged, the 22 of design v2,
    // the 6 of the inference appliance builder and the 5 of the Android
    // test environment.
    let expected: BTreeSet<&str> = READ_TOOLS
        .iter()
        .chain(WORKFLOW_TOOLS.iter())
        .chain(V2_READ_TOOLS.iter())
        .chain(V2_WORKFLOW_TOOLS.iter())
        .chain(INFERENCE_TOOLS.iter())
        .chain(ANBOX_TOOLS.iter())
        .copied()
        .collect();
    assert_eq!(expected.len(), 55);
    assert_eq!(tools::TOOLS.len(), 55, "no tool is defined twice");
    assert_eq!(names, expected);
    for tool in tools::TOOLS {
        let def = tools::definition(tool);
        // Namespaced, strict, described.
        assert!(
            def["name"]
                .as_str()
                .unwrap()
                .starts_with("scaleway_client_")
        );
        assert_eq!(def["inputSchema"]["type"], "object");
        assert_eq!(def["inputSchema"]["additionalProperties"], false);
        assert!(def["description"].as_str().unwrap().len() > 20);
        strict_schema(tool.name, &def["inputSchema"]);
        let read_only = READ_TOOLS.contains(&tool.name)
            || V2_READ_TOOLS.contains(&tool.name)
            || tool.name == "inference_snap_status"
            || tool.name == "anbox_status";
        assert_eq!(
            def["annotations"]["readOnlyHint"], read_only,
            "{}",
            tool.name
        );
        // MCP-04: descriptions flag destructive and billable actions.
        match tool.effect {
            tools::Effect::Destructive => {
                assert!(tool.summary.contains("DESTRUCTIVE"), "{}", tool.name)
            }
            tools::Effect::Billable => {
                assert!(tool.summary.contains("BILLABLE"), "{}", tool.name)
            }
            tools::Effect::GuestWrite => {
                assert!(tool.summary.starts_with("Guest write."), "{}", tool.name)
            }
            tools::Effect::RuntimeChange => {
                assert!(
                    tool.summary.starts_with("Changes the runtime."),
                    "{}",
                    tool.name
                )
            }
            _ => {}
        }
        // Design v2, section 9: every description states its effect class,
        // and every budget-gated tool says that a budget can refuse it.
        let description = def["description"].as_str().unwrap();
        assert!(
            description.contains(&format!("Effect: {}.", tool.effect.label())),
            "{}",
            tool.name
        );
        assert_eq!(
            description.contains("Budgets are enforced"),
            tool.effect == tools::Effect::Billable || tool.name == "resource_manage",
            "{}",
            tool.name
        );
        // MCP-04: cloud mutations need a client request ID and a scope.
        if matches!(
            tool.effect,
            tools::Effect::Billable | tools::Effect::Destructive | tools::Effect::RuntimeChange
        ) {
            let required: Vec<&str> = tool.params.iter().filter(|p| p.2).map(|p| p.0).collect();
            assert!(required.contains(&"client_request_id"), "{}", tool.name);
            assert!(
                required.iter().any(|r| [
                    "profile",
                    "environment",
                    "deployment",
                    // Design v2: a catalog service, a service instance, or
                    // the name of the environment `instance_create` makes.
                    "service",
                    "instance",
                    "name",
                    // Inference appliances: an appliance, its snapshot, or
                    // the manifest that names the appliance, its zone and
                    // its hardware list.
                    "appliance",
                    "artifact",
                    "manifest_toml",
                    // The name of the inference snap names the appliance.
                    "snap",
                    // The APK files to run on the Android test environment.
                    "apk"
                ]
                .contains(r)),
                "{} needs an explicit scope",
                tool.name
            );
        }
    }
    // No pass-through of local shell commands, and no tunnel (a tunnel is
    // a foreground process; the CLI provides it).
    for forbidden in ["shell", "run_command", "call_upstream", "ssh", "tunnel"] {
        assert!(!names.iter().any(|n| n.contains(forbidden)));
    }
    // Design v2 (section 2) allows guest execution on owned deployments
    // through exactly one tool, and upstream delegation through exactly
    // one policy-gated tool.
    let executing: Vec<&&str> = names.iter().filter(|n| n.contains("exec")).collect();
    assert_eq!(executing, [&"service_execute"]);
    // Long-running tools take `wait`.
    let waiting: BTreeSet<&str> = tools::TOOLS
        .iter()
        .filter(|t| tools::long_running(t))
        .map(|t| t.name)
        .collect();
    assert_eq!(
        waiting,
        BTreeSet::from([
            "build_environment",
            "deploy_environment",
            "resource_manage",
            "artifact_build",
            "artifact_capture",
            "service_deploy",
            "service_suspend",
            "service_resume",
            "service_destroy",
            "instance_create",
            "inference_snap_build",
            "inference_snap_validate",
            "inference_snap_capture",
            "inference_snap_deploy",
            "inference_snap_destroy",
            "anbox_prepare",
            "anbox_run",
            "anbox_destroy",
        ])
    );
}

/// Every property is typed and described, enums are closed lists, nested
/// objects and arrays hold strings only, and nothing is left open.
fn strict_schema(tool: &str, schema: &Value) {
    assert_eq!(schema["type"], "object", "{tool}");
    assert_eq!(schema["additionalProperties"], false, "{tool}");
    for combinator in ["anyOf", "oneOf", "allOf"] {
        assert!(schema.get(combinator).is_none(), "{tool}: {combinator}");
    }
    let properties = schema["properties"].as_object().unwrap();
    for required in schema["required"].as_array().unwrap() {
        assert!(
            properties.contains_key(required.as_str().unwrap()),
            "{tool}"
        );
    }
    for (name, property) in properties {
        let at = format!("{tool}.{name}");
        assert!(property["description"].as_str().unwrap().len() > 5, "{at}");
        match property["type"].as_str().unwrap() {
            "string" => {
                if let Some(values) = property.get("enum") {
                    assert!(values.as_array().unwrap().len() >= 2, "{at}");
                }
            }
            "boolean" => {}
            "integer" => assert_eq!(property["minimum"], 0, "{at}"),
            "array" => assert_eq!(property["items"], json!({"type": "string"}), "{at}"),
            "object" => assert_eq!(
                property["additionalProperties"],
                json!({"type": "string"}),
                "{at}"
            ),
            other => panic!("{at}: unexpected type {other}"),
        }
    }
}

#[tokio::test]
async fn mcp_01_untrusted_arguments_are_validated_strictly() {
    let h = Harness::new();
    let a = app(&h);
    for (tool, args) in [
        ("deploy_environment", json!({"environment": "nemotron"})),
        (
            "deploy_environment",
            json!({"environment": "nemotron", "client_request_id": "r", "force": true}),
        ),
        (
            "deploy_environment",
            json!({"environment": 7, "client_request_id": "r"}),
        ),
        ("deploy_environment", json!("not an object")),
        (
            "destroy_environment_runtime",
            json!({"client_request_id": "r"}),
        ),
        (
            "apply_optimization",
            json!({"profile": "default", "plan": "p", "client_request_id": "r"}),
        ),
        ("no_such_tool", json!({})),
        // Design v2: integers, enums, arrays and objects are checked too.
        (
            "service_deploy",
            json!({"service": "web-demo", "lease_secs": -1, "client_request_id": "r"}),
        ),
        (
            "service_deploy",
            json!({"service": "web-demo", "lease_secs": "3600", "client_request_id": "r"}),
        ),
        ("catalog_get", json!({"kind": "volume", "reference": "x"})),
        (
            "service_execute",
            json!({"instance": "i", "argv": ["ls", 7]}),
        ),
        (
            "service_execute",
            json!({"instance": "i", "argv": ["ls"], "env": {"A": 1}}),
        ),
        ("service_execute", json!({"instance": "i", "mode": "shell"})),
        // The retained data of an instance is never deleted by omission.
        (
            "service_destroy",
            json!({"instance": "i", "client_request_id": "r"}),
        ),
        (
            "service_transfer",
            json!({"instance": "i", "direction": "sideways", "local_path": "/a", "remote_path": "/b", "client_request_id": "r"}),
        ),
        ("get_operation_status", json!({})),
        (
            "get_operation_status",
            json!({"operation": "o", "client_request_id": "r"}),
        ),
        ("cancel_operation", json!({})),
        (
            "deploy_environment",
            json!({"environment": "nemotron; rm -rf /", "client_request_id": "r"}),
        ),
    ] {
        let (ok, value) = tool_result(&a, tool, &args).await;
        assert!(!ok, "{tool} {args}");
        assert_eq!(value["error"]["kind"], "usage", "{tool} {args}");
    }
    assert!(h.cloud.calls().is_empty(), "nothing reached the cloud");
}

#[tokio::test]
async fn ac_6_cli_path_and_mcp_path_apply_the_same_policy_and_errors() {
    // Scenario 1: every candidate out of stock.
    let via_app = {
        let h = Harness::new();
        h.register_nemotron().await;
        for t in ["L40S-1-48G", "L40S-2-48G", "H100-1-80G"] {
            h.cloud.out_of_stock(t);
        }
        (
            app(&h).deploy("nemotron", None, "r1").await.unwrap_err(),
            h.cloud.mutations().len(),
        )
    };
    let via_mcp = {
        let h = Harness::new();
        h.register_nemotron().await;
        for t in ["L40S-1-48G", "L40S-2-48G", "H100-1-80G"] {
            h.cloud.out_of_stock(t);
        }
        let (ok, v) = tool_result(
            &app(&h),
            "scaleway_client_deploy_environment",
            &json!({"environment": "nemotron", "client_request_id": "r1"}),
        )
        .await;
        assert!(!ok);
        (v, h.cloud.mutations().len())
    };
    assert_eq!(via_app.0.kind, ErrorKind::CapacityExhausted);
    assert_eq!(
        via_mcp.0["error"],
        serde_json::to_value(&via_app.0).unwrap()
    );
    assert_eq!(via_app.1, via_mcp.1, "same upstream behaviour");

    // Scenario 2: missing capability fails preflight on both paths.
    for use_mcp in [false, true] {
        let h = Harness::new();
        h.register_nemotron().await;
        h.cloud
            .set_missing_ops(&[scwc_application::ports::LogicalOp::ServerCreate]);
        let a = app(&h);
        let kind = if use_mcp {
            let (_, v) = tool_result(
                &a,
                "deploy_environment",
                &json!({"environment": "nemotron", "client_request_id": "r"}),
            )
            .await;
            v["error"]["kind"].as_str().unwrap().to_owned()
        } else {
            a.deploy("nemotron", None, "r")
                .await
                .unwrap_err()
                .kind
                .code()
                .to_owned()
        };
        assert_eq!(kind, "capability_unsupported");
        assert!(h.cloud.mutations().is_empty());
    }

    // Scenario 3: success, then the other interface sees the same state
    // and the same idempotent replay.
    let h = Harness::new();
    h.register_nemotron().await;
    let a = app(&h);
    let (ok, first) = tool_result(
        &a,
        "deploy_environment",
        &json!({"environment": "nemotron", "client_request_id": "same"}),
    )
    .await;
    assert!(ok, "{first}");
    h.cloud.clear_calls();
    let replay = a.deploy("nemotron", None, "same").await.unwrap();
    assert!(replay.replayed);
    assert_eq!(
        first["result"]["result"],
        serde_json::to_value(&replay.result).unwrap()
    );
    let id = first["result"]["result"]["deployment"]["deployment"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    // Destroy over MCP needs the explicit deployment scope.
    let (ok, destroyed) = tool_result(
        &a,
        "destroy_environment_runtime",
        &json!({"deployment": id, "client_request_id": "d1"}),
    )
    .await;
    assert!(ok, "{destroyed}");
    assert_eq!(destroyed["result"]["result"]["final_state"], "closed");
    assert_eq!(h.billable_left(), 0);
}

#[tokio::test]
async fn mcp_04_results_carry_phase_resources_warnings_and_never_secrets() {
    let h = Harness::new();
    h.register_nemotron().await;
    let a = app(&h);
    let mut everything = String::new();
    let (ok, plan) = tool_result(
        &a,
        "deploy_environment",
        &json!({"environment": "nemotron", "plan_only": true, "client_request_id": "p"}),
    )
    .await;
    assert!(ok);
    assert_eq!(plan["result"]["result"], "plan");
    assert!(h.cloud.mutations().is_empty());
    everything.push_str(&plan.to_string());
    let (_, deployed) = tool_result(
        &a,
        "deploy_environment",
        &json!({"environment": "nemotron", "client_request_id": "d"}),
    )
    .await;
    let d = &deployed["result"]["result"]["deployment"];
    assert_eq!(d["deployment"]["state"], "ready");
    assert!(d["warnings"].is_array());
    assert!(deployed["result"]["operation"].is_string());
    let id = d["deployment"]["id"].as_str().unwrap().to_owned();
    everything.push_str(&deployed.to_string());
    for (tool, args) in [
        ("get_environment", json!({"environment": "nemotron"})),
        ("get_deployment", json!({"deployment": id})),
        ("list_resources", json!({})),
        ("get_consumption", json!({})),
        ("discover_capabilities", json!({})),
        ("validate_connection", json!({})),
        ("find_idle_resources", json!({})),
        ("find_orphaned_resources", json!({})),
        (
            "estimate_deployment_cost",
            json!({"environment": "nemotron", "hours": "2"}),
        ),
        ("plan_optimization", json!({"profile": "default"})),
        (
            "cleanup_failed_deployments",
            json!({"profile": "default", "dry_run": true, "client_request_id": "c"}),
        ),
    ] {
        let (ok, v) = tool_result(&a, tool, &args).await;
        assert!(ok, "{tool}: {v}");
        everything.push_str(&v.to_string());
    }
    for uri in tools::RESOURCES.iter().map(|r| r.0) {
        everything.push_str(&tools::read_resource(&a, uri).await.unwrap().to_string());
    }
    // References may appear. Secret values never do (INV-5).
    assert!(everything.contains(API_KEY_REF));
    assert!(!everything.contains(API_KEY_VALUE));
    assert!(!everything.contains(LICENSE_VALUE));
}

#[tokio::test]
async fn mcp_01_the_server_speaks_mcp_over_a_real_transport() {
    let h = Harness::new();
    h.register_nemotron().await;
    let (client, server) = tokio::io::duplex(1 << 20);
    let (sr, sw) = tokio::io::split(server);
    let (cr, cw) = tokio::io::split(client);
    tokio::spawn(serve_io(app(&h), sr, sw));
    let session = RmcpSession::connect_io(cr, cw).await.unwrap();
    assert_eq!(
        session.info().server_name.as_deref(),
        Some("scaleway-client")
    );
    let listed = session.list_tools().await.unwrap();
    assert_eq!(listed.len(), 55);
    assert_eq!(
        session.count_resources().await.unwrap(),
        tools::RESOURCES.len()
    );

    let reply = session
        .call_tool(
            "scaleway_client_list_environments",
            serde_json::Map::new(),
            Duration::from_secs(10),
        )
        .await
        .unwrap();
    assert!(!reply.is_error);
    let body: Value = serde_json::from_str(&reply.text).unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["result"][0]["id"], "nemotron");
    assert_eq!(reply.structured.unwrap(), body);

    // A typed error comes back as a tool-level error with the same shape.
    let mut args = serde_json::Map::new();
    args.insert("environment".into(), json!("missing-env"));
    let reply = session
        .call_tool(
            "scaleway_client_get_environment",
            args,
            Duration::from_secs(10),
        )
        .await
        .unwrap();
    assert!(reply.is_error);
    let body: Value = serde_json::from_str(&reply.text).unwrap();
    assert_eq!(body["error"]["kind"], "usage");
}

// --- design v2 -------------------------------------------------------------------------

const HARDWARE: &str = r#"
schema = "scaleway-client/v1"
kind = "hardware"
name = "cpu-pair"
version = "1.0.0"
description = "Small first, then a GPU type"
tags = ["demo"]
[[candidates]]
type = "GP1-XS"
[[candidates]]
type = "L40S-1-48G"
"#;

const APPLICATION: &str = r#"
schema = "scaleway-client/v1"
kind = "application"
name = "web"
version = "1.0.0"
description = "A web server"
tags = ["web", "demo"]
[install]
packages = ["nginx"]
[start]
run = "systemctl start nginx"
[stop]
run = "systemctl stop nginx"
[[health]]
name = "http"
kind = "http"
port = 8080
path = "/healthz"
retries = 2
interval_secs = 1
[[endpoints]]
name = "web"
scheme = "http"
port = 8080
base_path = "/"
"#;

const SERVICE: &str = r#"
schema = "scaleway-client/v1"
kind = "service"
name = "web-demo"
version = "1.0.0"
description = "Web demo"
tags = ["web", "demo"]
hardware = "cpu-pair"
application = "web"
[base]
image = "ubuntu_noble"
[ssh]
user = "root"
key_ref = "/home/me/.ssh/id_ed25519"
[policy]
lease_secs = 3600
idle_timeout_secs = 1800
suspend_mode = "stop"
"#;

fn eur(cents: i64) -> scwc_domain::Money {
    scwc_domain::Money::new(
        Decimal::new(cents, 2),
        scwc_domain::Currency::new("EUR").unwrap(),
        scwc_domain::TaxTreatment::Excluded,
    )
    .unwrap()
}

/// A harness whose guest accepts every command and whose cloud knows the
/// price of both candidates, with the application facade over it.
fn service_rig() -> (Harness, App) {
    let recipe = Arc::new(ScriptedInstaller::new(true));
    let h = Harness::with_installers(Arc::new(StaticInstallers::default().with(recipe)));
    h.guest.on(&["true"], vec![guest_ok("")]);
    h.guest.on(&["timeout"], vec![guest_ok("")]);
    h.guest.on(&["rm"], vec![guest_ok("")]);
    h.guest.on(&["curl"], vec![guest_ok("200")]);
    for (name, cents, gpus) in [("GP1-XS", 10, 0), ("L40S-1-48G", 140, 1)] {
        h.cloud.set_product(
            name,
            Some(scwc_application::ports::ProductInfo {
                availability: scwc_domain::Availability::Available,
                hourly_rate: Some(eur(cents)),
                architecture: Some("x86_64".into()),
                gpu_count: Some(gpus),
            }),
        );
    }
    let a = app(&h);
    (h, a)
}

async fn mcp(a: &App, tool: &str, args: Value) -> Value {
    let (ok, v) = tool_result(a, tool, &args).await;
    assert!(ok, "{tool}: {v}");
    v["result"].clone()
}

fn value<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap()
}

fn text(source: &str) -> ManifestSource {
    ManifestSource::Text {
        text: source.to_owned(),
        format: ManifestFormat::Toml,
        base_dir: None,
    }
}

#[tokio::test]
async fn v2_catalog_register_search_get_are_the_same_through_mcp_and_the_facade() {
    let (_h, a) = service_rig();
    for (i, manifest) in [HARDWARE, APPLICATION, SERVICE].iter().enumerate() {
        let request = format!("reg-{i}");
        let registered = mcp(
            &a,
            "scaleway_client_catalog_register",
            json!({"manifest": manifest, "client_request_id": request}),
        )
        .await;
        assert_eq!(registered["result"]["outcome"], "created");
        // The facade replays the same request with the same result.
        let replay = a
            .catalog_register(&text(manifest), None, &request)
            .await
            .unwrap();
        assert!(replay.replayed);
        assert_eq!(registered["result"], value(&replay.result));
    }
    // JSON is accepted too, and identical content is a no-op.
    let as_json = value(&toml::from_str::<toml::Value>(HARDWARE).unwrap()).to_string();
    let again = mcp(
        &a,
        "catalog_register",
        json!({"manifest": as_json, "format": "json", "client_request_id": "reg-json"}),
    )
    .await;
    assert_eq!(again["result"]["outcome"], "unchanged");

    let found = mcp(
        &a,
        "catalog_search",
        json!({"query": "web", "kind": "service", "tags": ["demo"]}),
    )
    .await;
    let tags = ["demo".to_owned()];
    assert_eq!(
        found,
        value(
            &a.catalog_search("web", Some(EntityKind::Service), &tags)
                .await
                .unwrap()
        )
    );
    assert_eq!(found[0]["name"], "web-demo");
    assert_eq!(
        mcp(&a, "catalog_search", json!({})).await,
        value(&a.catalog_search("", None, &[]).await.unwrap())
    );
    assert_eq!(
        mcp(
            &a,
            "catalog_get",
            json!({"kind": "service", "reference": "web-demo"})
        )
        .await,
        value(
            &a.catalog_get(EntityKind::Service, "web-demo")
                .await
                .unwrap()
        )
    );

    // Same refusal on both paths: a service still refers to the hardware.
    let (ok, refused) = tool_result(
        &a,
        "catalog_remove",
        &json!({"kind": "hardware", "reference": "cpu-pair", "client_request_id": "rm-1"}),
    )
    .await;
    assert!(!ok);
    let direct = a
        .catalog_remove(EntityKind::Hardware, "cpu-pair", None, "rm-2")
        .await
        .unwrap_err();
    assert_eq!(refused["error"], value(&direct));
    assert_eq!(refused["exit_code"], direct.kind.exit_code());
    let removed = mcp(
        &a,
        "catalog_remove",
        json!({"kind": "service", "reference": "web-demo", "client_request_id": "rm-3"}),
    )
    .await;
    assert_eq!(removed["result"]["key"], "web-demo@1.0.0");

    // A manifest that needs a local file cannot be registered over MCP.
    let with_file =
        format!("{APPLICATION}\n[[install.steps]]\nname = \"s\"\nscript = \"./x.sh\"\n");
    let (ok, v) = tool_result(
        &a,
        "catalog_register",
        &json!({"manifest": with_file.replace("name = \"web\"", "name = \"web2\""), "client_request_id": "reg-file"}),
    )
    .await;
    assert!(!ok, "{v}");
    assert_eq!(v["error"]["kind"], "usage");
}

#[tokio::test]
async fn v2_service_lifecycle_is_the_same_through_mcp_and_the_facade() {
    let (h, a) = service_rig();
    for (i, manifest) in [HARDWARE, APPLICATION, SERVICE].iter().enumerate() {
        mcp(
            &a,
            "catalog_register",
            json!({"manifest": manifest, "client_request_id": format!("reg-{i}")}),
        )
        .await;
    }

    // Estimate: read only, identical.
    let estimate = mcp(
        &a,
        "service_estimate",
        json!({"service": "web-demo", "hours": "10"}),
    )
    .await;
    assert_eq!(
        estimate,
        value(
            &a.service_estimate("web-demo", Decimal::from(10), None)
                .await
                .unwrap()
        )
    );
    assert_eq!(estimate["candidates"][0]["commercial_type"], "GP1-XS");
    assert!(h.cloud.mutations().is_empty());

    // Deploy over MCP; the facade replays the same request.
    let deployed = mcp(
        &a,
        "service_deploy",
        json!({"service": "web-demo", "client_request_id": "deploy-1"}),
    )
    .await;
    let replay = a
        .service_deploy("web-demo", DeployServiceOptions::default(), "deploy-1")
        .await
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(deployed["result"], value(&replay.result));
    assert_eq!(deployed["result"]["instance"]["state"], "ready");
    let id = deployed["result"]["instance"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Status and list.
    assert_eq!(
        mcp(&a, "service_status", json!({"instance": id})).await,
        value(&a.service_status(&id, false).await.unwrap())
    );
    let listed = mcp(&a, "service_status", json!({"state": "ready"})).await;
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["id"], id.as_str());

    // Execute: the same command gives the same result on both paths.
    let ran = mcp(
        &a,
        "service_execute",
        json!({"instance": id, "argv": ["uname", "-a"], "timeout_secs": 30, "env": {"MODE": "x"}}),
    )
    .await;
    let direct = a
        .service_execute(
            &id,
            &RunRequest::argv(["uname", "-a"])
                .timeout(30)
                .env("MODE", "x"),
        )
        .await
        .unwrap();
    assert_eq!(ran, value(&direct));
    assert_eq!(ran["exit_code"], 0);
    // A secret travels by reference, is resolved locally and never returned.
    let with_secret = mcp(
        &a,
        "service_execute",
        json!({"instance": id, "script": "echo \"$TOKEN\" | wc -c", "secret_env": {"TOKEN": API_KEY_REF}}),
    )
    .await;
    assert!(!with_secret.to_string().contains(API_KEY_VALUE));
    assert!(
        !h.guest
            .all_arguments()
            .iter()
            .any(|x| x.contains(API_KEY_VALUE))
    );

    // Jobs.
    h.guest.on(
        &["bash", JOB_HELPER_PATH, "start"],
        vec![guest_ok("started=1\n")],
    );
    h.guest.on(
        &["bash", JOB_HELPER_PATH, "status"],
        vec![guest_ok(
            "exists=1\npersistent=0\ncancelled=0\nalive=0\nstarted=100\nfinished=130\nexit=0\ntimeout=0\n",
        )],
    );
    h.guest.on(
        &["bash", JOB_HELPER_PATH, "logs"],
        vec![guest_ok("size=5 offset=0 count=5\ndone\n")],
    );
    let job = mcp(
        &a,
        "service_execute",
        json!({"instance": id, "mode": "job_start", "job_name": "train", "script": "sleep 1", "client_request_id": "job-1"}),
    )
    .await;
    let replay = a
        .service_job_start(&id, &JobRequest::script("train", "sleep 1"), "job-1")
        .await
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(job["result"], value(&replay.result));
    assert_eq!(h.guest.ran(&["bash", JOB_HELPER_PATH, "start"]), 1);
    let job_id = job["result"]["id"].as_str().unwrap().to_owned();
    let status = mcp(
        &a,
        "service_execute",
        json!({"instance": id, "mode": "job_status", "job": job_id}),
    )
    .await;
    assert_eq!(
        status,
        value(&a.service_job_status(&id, &job_id).await.unwrap())
    );
    assert_eq!(status["state"], "succeeded");
    assert_eq!(
        mcp(
            &a,
            "service_execute",
            json!({"instance": id, "mode": "job_list"})
        )
        .await,
        value(&a.service_job_list(&id).await.unwrap())
    );
    let logs = mcp(
        &a,
        "service_logs",
        json!({"instance": id, "job": job_id, "offset": 0, "max_bytes": 1000}),
    )
    .await;
    assert_eq!(
        logs,
        value(
            &a.service_job_logs(&id, &job_id, Some(0), 1000)
                .await
                .unwrap()
        )
    );
    assert_eq!(logs["text"], "done");
    // Job modes that change something need a request ID.
    for mode in ["job_start", "job_cancel", "job_remove"] {
        let (ok, v) = tool_result(
            &a,
            "service_execute",
            &json!({"instance": id, "mode": mode, "job": job_id, "job_name": "x", "script": "true"}),
        )
        .await;
        assert!(!ok);
        assert_eq!(v["error"]["kind"], "usage", "{mode}: {v}");
    }

    // Transfer: the local path is on the machine that runs the server.
    let dir = tempdir();
    let local = dir.join("model.bin");
    std::fs::write(&local, b"weights").unwrap();
    let up = mcp(
        &a,
        "service_transfer",
        json!({"instance": id, "direction": "upload", "local_path": local, "remote_path": "/srv/model.bin", "mode": "0640", "sudo": true, "client_request_id": "up-1"}),
    )
    .await;
    assert_eq!(up["result"]["bytes"], 7);
    assert_eq!(h.guest.uploaded("/srv/model.bin")[0].mode, 0o640);
    h.guest.serve_download("/srv/out.txt", b"done");
    let target = dir.join("out.txt");
    let down = mcp(
        &a,
        "service_transfer",
        json!({"instance": id, "direction": "download", "local_path": target, "remote_path": "/srv/out.txt", "client_request_id": "down-1"}),
    )
    .await;
    assert_eq!(down["bytes"], 4);
    assert_eq!(std::fs::read(&target).unwrap(), b"done");
    std::fs::remove_dir_all(&dir).unwrap();

    // Suspend, resume, destroy: MCP acts, the facade replays.
    let suspended = mcp(
        &a,
        "service_suspend",
        json!({"instance": id, "reason": "idle", "client_request_id": "suspend-1"}),
    )
    .await;
    let replay = a
        .service_suspend(&id, "idle", None, "suspend-1")
        .await
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(suspended["result"], value(&replay.result));
    assert_eq!(suspended["result"]["instance"]["state"], "suspended");

    let resumed = mcp(
        &a,
        "service_resume",
        json!({"instance": id, "client_request_id": "resume-1"}),
    )
    .await;
    let replay = a.service_resume(&id, None, "resume-1").await.unwrap();
    assert!(replay.replayed);
    assert_eq!(resumed["result"], value(&replay.result));
    assert_eq!(resumed["result"]["instance"]["state"], "ready");

    let destroyed = mcp(
        &a,
        "service_destroy",
        json!({"instance": id, "delete_retained": false, "client_request_id": "destroy-1"}),
    )
    .await;
    let replay = a
        .service_destroy(&id, DestroyOptions::default(), None, "destroy-1")
        .await
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(destroyed["result"], value(&replay.result));
    assert_eq!(destroyed["result"]["instance"]["state"], "destroyed");
    assert_eq!(h.billable_left(), 0);
    assert!(
        mcp(&a, "service_status", json!({}))
            .await
            .as_array()
            .unwrap()
            .is_empty(),
        "destroyed instances are left out unless asked for"
    );
    assert_eq!(
        mcp(&a, "service_status", json!({"all": true})).await[0]["state"],
        "destroyed"
    );
}

fn tempdir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "scwc-parity-{}-{}",
        std::process::id(),
        scwc_domain::OperationId::generate()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn v2_inv_5_secret_env_takes_references_only() {
    let (h, a) = service_rig();
    for manifest in [HARDWARE, APPLICATION, SERVICE] {
        a.catalog_register(&text(manifest), None, &format!("r-{}", manifest.len()))
            .await
            .unwrap();
    }
    let id = a
        .service_deploy("web-demo", DeployServiceOptions::default(), "d")
        .await
        .unwrap()
        .result
        .instance
        .id
        .to_string();
    let commands = h.guest.argvs().len();
    for args in [
        json!({"instance": id, "argv": ["env"], "secret_env": {"TOKEN": "tok-literal-SECRET-1"}}),
        json!({"instance": id, "mode": "job_start", "job_name": "j", "script": "env", "secret_env": {"TOKEN": "tok-literal-SECRET-1"}, "client_request_id": "j1"}),
    ] {
        let (ok, v) = tool_result(&a, "service_execute", &args).await;
        assert!(!ok, "{v}");
        assert_eq!(v["error"]["kind"], "usage");
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap()
                .contains("secret reference")
        );
        assert!(
            !v.to_string().contains("tok-literal-SECRET-1"),
            "the value is not echoed"
        );
    }
    // An unknown reference is refused too, before the guest is asked.
    let (ok, v) = tool_result(
        &a,
        "service_execute",
        &json!({"instance": id, "argv": ["env"], "secret_env": {"TOKEN": "file:no_such_key"}}),
    )
    .await;
    assert!(!ok, "{v}");
    assert_eq!(v["error"]["kind"], "usage");
    assert_eq!(h.guest.argvs().len(), commands, "nothing reached the guest");
    // Neither a command nor a script, or both, is a usage error.
    for args in [
        json!({"instance": id}),
        json!({"instance": id, "argv": ["ls"], "script": "ls"}),
    ] {
        let (ok, v) = tool_result(&a, "service_execute", &args).await;
        assert!(!ok);
        assert_eq!(v["error"]["kind"], "usage", "{v}");
    }
}

const TIGHT_BUDGET: &str = r#"
schema = "scaleway-client/v1"
kind = "budget"
name = "tight"
scope = "project"
[[limits]]
window = "day"
amount = "0.01"
currency = "EUR"
"#;

#[tokio::test]
async fn v2_a_budget_refusal_is_a_structured_policy_error_on_both_paths() {
    let (h, a) = service_rig();
    for manifest in [HARDWARE, APPLICATION, SERVICE] {
        a.catalog_register(&text(manifest), None, &format!("r-{}", manifest.len()))
            .await
            .unwrap();
    }
    let set = mcp(
        &a,
        "budget_configure",
        json!({"action": "set", "manifest": TIGHT_BUDGET, "client_request_id": "budget-1"}),
    )
    .await;
    assert_eq!(set["result"]["scope"], "project");
    let replay = a.budget_set(&text(TIGHT_BUDGET), "budget-1").await.unwrap();
    assert!(replay.replayed);
    assert_eq!(set["result"], value(&replay.result));

    let (ok, refused) = tool_result(
        &a,
        "service_deploy",
        &json!({"service": "web-demo", "client_request_id": "deploy-mcp"}),
    )
    .await;
    assert!(!ok, "{refused}");
    assert_eq!(refused["ok"], false);
    assert_eq!(refused["error"]["kind"], "policy_refused");
    assert_eq!(refused["error"]["class"], "policy");
    assert!(refused["error"]["message"].as_str().unwrap().len() > 10);
    assert_eq!(refused["exit_code"], 6);
    let direct = a
        .service_deploy("web-demo", DeployServiceOptions::default(), "deploy-app")
        .await
        .unwrap_err();
    assert_eq!(direct.kind, ErrorKind::PolicyRefused);
    assert_eq!(refused["error"]["kind"], value(&direct)["kind"]);
    assert_eq!(refused["error"]["class"], value(&direct)["class"]);
    assert_eq!(h.billable_left(), 0, "nothing was provisioned");

    // The status shows the policy, the supervisor state and notifications;
    // the forecast is the facade's.
    let status = mcp(&a, "budget_status", json!({})).await;
    assert_eq!(status["policies"].as_array().unwrap().len(), 1);
    assert!(status["supervisor"].is_object(), "{status}");
    assert!(status["notifications"].is_array(), "{status}");
    assert_eq!(
        mcp(&a, "cost_forecast", json!({"scope": "project"})).await,
        value(&a.cost_forecast(Some("project")).await.unwrap())
    );
    // Removing the policy lets the same service deploy.
    let removed = mcp(
        &a,
        "budget_configure",
        json!({"action": "remove", "scope": "project", "client_request_id": "budget-2"}),
    )
    .await;
    assert_eq!(removed["result"]["removed"], true);
    let deployed = mcp(
        &a,
        "service_deploy",
        json!({"service": "web-demo", "client_request_id": "deploy-ok"}),
    )
    .await;
    assert_eq!(deployed["result"]["instance"]["state"], "ready");
}

#[tokio::test]
async fn v2_wait_false_returns_accepted_and_the_operation_is_pollable() {
    let (h, a) = service_rig();
    for manifest in [HARDWARE, APPLICATION, SERVICE] {
        a.catalog_register(&text(manifest), None, &format!("r-{}", manifest.len()))
            .await
            .unwrap();
    }
    let (client, server) = tokio::io::duplex(1 << 20);
    let (sr, sw) = tokio::io::split(server);
    let (cr, cw) = tokio::io::split(client);
    let served = tokio::spawn(serve_io_with(a.clone(), ServeOptions::default(), sr, sw));
    let session = RmcpSession::connect_io(cr, cw).await.unwrap();
    let call = |tool: &'static str, args: Value| {
        let session = &session;
        async move {
            let reply = session
                .call_tool(
                    tool,
                    args.as_object().unwrap().clone(),
                    Duration::from_secs(20),
                )
                .await
                .unwrap();
            let body: Value = serde_json::from_str(&reply.text).unwrap();
            assert_eq!(reply.structured.unwrap(), body);
            (reply.is_error, body)
        }
    };

    let (is_error, accepted) = call(
        "scaleway_client_service_deploy",
        json!({"service": "web-demo", "wait": false, "client_request_id": "bg-1"}),
    )
    .await;
    assert!(!is_error, "{accepted}");
    assert_eq!(
        accepted["result"],
        json!({"status": "accepted", "client_request_id": "bg-1", "poll": "get_operation_status"})
    );

    // Poll by the client request ID until the operation is terminal.
    let mut record = Value::Null;
    for _ in 0..500 {
        let (is_error, v) = call(
            "scaleway_client_get_operation_status",
            json!({"client_request_id": "bg-1"}),
        )
        .await;
        assert!(!is_error, "{v}");
        record = v["result"].clone();
        if record["outcome"] != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(record["outcome"], "succeeded", "{record}");
    assert_eq!(record["client_request_id"], "bg-1");
    // The old way, by operation ID, still gives the same record.
    let (_, by_id) = call(
        "scaleway_client_get_operation_status",
        json!({"operation": record["id"]}),
    )
    .await;
    assert_eq!(by_id["result"], record);
    // The stored result is the facade's result: a replay returns it.
    let replay = a
        .service_deploy("web-demo", DeployServiceOptions::default(), "bg-1")
        .await
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.result.instance.state.as_str(), "ready");
    assert_eq!(h.cloud.server_ids().len(), 1);
    // The server attributed the work to the MCP client, not to the CLI.
    assert!(replay.result.instance.agent.is_some());

    // Repeating the request starts nothing new.
    let (_, again) = call(
        "scaleway_client_service_deploy",
        json!({"service": "web-demo", "wait": false, "client_request_id": "bg-1"}),
    )
    .await;
    assert_eq!(again["result"]["status"], "accepted");
    assert_eq!(h.cloud.server_ids().len(), 1);

    // A call the facade refuses before any operation exists comes back as
    // the error itself, not as "accepted".
    let (is_error, v) = call(
        "scaleway_client_service_destroy",
        json!({"instance": "not-an-instance", "delete_retained": false, "wait": false, "client_request_id": "bg-2"}),
    )
    .await;
    if is_error {
        assert_eq!(v["error"]["kind"], "usage", "{v}");
    } else {
        // Recorded as an operation: then it is pollable and failed.
        let (_, polled) = call(
            "scaleway_client_get_operation_status",
            json!({"client_request_id": "bg-2"}),
        )
        .await;
        assert_ne!(polled["result"]["outcome"], "running", "{polled}");
    }
    // An unknown request ID is an error, not an invented status.
    let (is_error, v) = call(
        "scaleway_client_get_operation_status",
        json!({"client_request_id": "never-used"}),
    )
    .await;
    assert!(is_error);
    assert_eq!(v["error"]["kind"], "usage");

    drop(session);
    let _ = tokio::time::timeout(Duration::from_secs(10), served).await;
}

#[tokio::test]
async fn v2_resources_optimization_and_instance_create_reach_the_facade() {
    let (h, a) = service_rig();
    // Discovery is the facade's, with an optional namespace filter.
    let all = mcp(&a, "resource_discover", json!({})).await;
    assert_eq!(all, value(&a.resource_discover(None).await.unwrap()));
    let namespace = all["namespaces"][0]["name"].as_str().unwrap().to_owned();
    let one = mcp(&a, "resource_discover", json!({"namespace": namespace})).await;
    assert_eq!(one["namespaces"].as_array().unwrap().len(), 1);
    let tool = all["namespaces"][0]["resources"][0]["verbs"][0]["tool"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        mcp(&a, "resource_discover", json!({"tool": tool})).await,
        value(&a.resource_describe(None, &tool).await.unwrap())
    );
    // A tool that was not discovered is refused on both paths alike.
    let (ok, refused) = tool_result(
        &a,
        "resource_manage",
        &json!({"profile": "default", "tool": "no_such_upstream_tool", "dry_run": true, "client_request_id": "m-1"}),
    )
    .await;
    assert!(!ok);
    let direct = a
        .resource_manage(
            None,
            scwc_application::delegate::ManageRequest {
                tool: "no_such_upstream_tool".into(),
                arguments: Default::default(),
                confirm_foreign: false,
                dry_run: true,
                actor: String::new(),
            },
            "m-2",
        )
        .await
        .unwrap_err();
    assert_eq!(refused["error"], value(&direct));

    // usage_optimize maps to the existing plan and apply.
    let plan = mcp(
        &a,
        "usage_optimize",
        json!({"profile": "default", "action": "plan", "client_request_id": "o-1"}),
    )
    .await;
    let (ok, v) = tool_result(
        &a,
        "usage_optimize",
        &json!({"profile": "default", "action": "apply", "plan": plan["id"], "client_request_id": "o-2"}),
    )
    .await;
    assert!(!ok);
    assert_eq!(
        v["error"]["kind"], "policy_refused",
        "apply needs confirm=true: {v}"
    );

    // instance_create builds the same manifest as the CLI and deploys it.
    let created = mcp(
        &a,
        "instance_create",
        json!({"name": "box", "types": ["GP1-XS"], "image": "ubuntu_noble", "client_request_id": "c-1"}),
    )
    .await;
    assert_eq!(
        created["result"]["deployment"]["deployment"]["state"],
        "ready"
    );
    let replay = a.deploy("box", None, "c-1").await.unwrap();
    assert!(replay.replayed);
    assert_eq!(created["result"], value(&replay.result));
    assert_eq!(a.get_environment("box").await.unwrap().candidates.len(), 1);
    assert_eq!(h.cloud.server_ids().len(), 1);
    // Script text needs the directory the composition root gives.
    let (ok, v) = tool_result(
        &a,
        "instance_create",
        &json!({"name": "box2", "types": ["GP1-XS"], "image": "ubuntu_noble", "ssh_key_path": "/keys/id", "script": "true", "client_request_id": "c-2"}),
    )
    .await;
    assert!(!ok);
    assert_eq!(v["error"]["kind"], "capability_unsupported", "{v}");
    // Image and snapshot together are refused, as on the CLI.
    let (ok, v) = tool_result(
        &a,
        "instance_create",
        &json!({"name": "box3", "types": ["GP1-XS"], "image": "ubuntu_noble", "snapshot": NEMOTRON_SNAPSHOT, "client_request_id": "c-3"}),
    )
    .await;
    assert!(!ok);
    assert_eq!(v["error"]["kind"], "usage", "{v}");
    assert_eq!(h.cloud.server_ids().len(), 1);
}

// --- inference appliance builder ----------------------------------------------------

const APPLIANCE_MANIFEST: &str = include_str!("../../../appliances/nemotron-3-nano.toml");

fn appliance_rig() -> (Harness, App, Arc<FakeApplianceRecipe>, String) {
    let recipe = Arc::new(FakeApplianceRecipe::new());
    let h = Harness::with_installers(Arc::new(
        StaticInstallers::default()
            .with(recipe.clone())
            // The HTTPS variant, so that a default (HTTPS) plan compiles.
            .with(Arc::new(FakeApplianceRecipe::self_signed())),
    ));
    recipe.guest.set(h.guest.clone()).ok();
    h.guest.on(&["true"], vec![guest_ok("")]);
    h.guest.on(&["systemctl", "reboot"], vec![guest_ok("")]);
    h.inference.set_appliance(Some(ApplianceSim {
        public_port: 80,
        model: NEMOTRON_MODEL.to_owned(),
        accept_anonymous: false,
        open_ports: Vec::new(),
        certificate: None,
    }));
    // The fake recipe stands in for version 1 of the recipe: plain HTTP.
    let manifest = APPLIANCE_MANIFEST
        .replace("# allow_plain_http = true ", "allow_plain_http = true #")
        .replace("~/.ssh/id_ed25519", "/keys/id_ed25519");
    assert!(manifest.contains("\nallow_plain_http = true #"));
    let a = app(&h);
    (h, a, recipe, manifest)
}

#[tokio::test]
async fn inference_builder_is_the_same_through_mcp_and_the_facade() {
    let (h, a, _recipe, manifest) = appliance_rig();
    let parsed = scwc_adapters_local::config::parse_inference_manifest(&manifest, "m").unwrap();

    // Plan: read only, identical, nothing created.
    let plan = mcp(
        &a,
        "inference_snap_status",
        json!({"manifest_toml": manifest}),
    )
    .await;
    assert_eq!(plan, value(&a.inference_plan(&parsed).await.unwrap()));
    assert_eq!(plan["snapshot_name"], "nemotron-root-v1");
    assert!(h.cloud.mutations().is_empty());
    assert_eq!(mcp(&a, "inference_snap_status", json!({})).await, json!([]));

    // Build over MCP.
    let built = mcp(
        &a,
        "inference_snap_build",
        json!({"snap": "nemotron-3-nano", "manifest_toml": manifest, "client_request_id": "ib-1"}),
    )
    .await;
    assert_eq!(built["result"]["state"], "validated");
    assert_eq!(
        built["result"]["artifact"]["snapshot_name"],
        "nemotron-root-v1"
    );
    assert_eq!(
        built["result"]["artifact"]["validated_hardware"],
        json!(["L40S-1-48G"])
    );
    assert_eq!(h.billable_left(), 0);

    // The record is the same from both sides, by name or by snapshot name.
    let shown = mcp(
        &a,
        "inference_snap_status",
        json!({"appliance": "nemotron-root-v1"}),
    )
    .await;
    assert_eq!(shown, value(&a.inference_show("nemotron").await.unwrap()));
    assert_eq!(
        mcp(&a, "inference_snap_status", json!({})).await,
        value(&a.inference_list().await.unwrap())
    );

    // Deploy over MCP; the facade replays the same request.
    let deployed = mcp(
        &a,
        "inference_snap_deploy",
        json!({"artifact": "nemotron-root-v1", "client_request_id": "id-1"}),
    )
    .await;
    let replay = a
        .inference_deploy("nemotron-root-v1", false, "id-1")
        .await
        .unwrap();
    assert!(replay.replayed);
    // The replay is the stored result. Two fields describe a call, not the
    // deployment, and so differ: what this call measured (a replay
    // measured nothing) and the estimate at the time of the call.
    assert!(deployed["result"]["actual"]["duration_seconds"].is_number());
    assert!(replay.result.actual.is_none());
    let without_call_fields = |mut v: Value| {
        for field in ["actual", "estimate"] {
            v.as_object_mut().unwrap().remove(field);
        }
        v
    };
    assert_eq!(
        without_call_fields(deployed["result"].clone()),
        without_call_fields(value(&replay.result))
    );
    // The generated key goes to whoever asked for the appliance: in the
    // deploy answer, and again on request.
    let key = deployed["result"]["access"]["api_key"].as_str().unwrap();
    assert!(key.len() >= 16);
    assert!(
        deployed["result"]["access"]["endpoint"]
            .as_str()
            .unwrap()
            .ends_with(":80/v1")
    );
    let access = mcp(
        &a,
        "inference_snap_status",
        json!({"appliance": "nemotron", "show_api_key": true}),
    )
    .await;
    assert_eq!(
        access,
        value(&a.inference_access("nemotron").await.unwrap())
    );
    assert_eq!(access[0]["api_key"], key);
    // An estimate before the next call: the same from both sides.
    let estimate = mcp(
        &a,
        "inference_snap_status",
        json!({"appliance": "nemotron", "estimate": "deploy", "hardware": "L40S-1-48G"}),
    )
    .await;
    assert_eq!(
        estimate,
        value(
            &a.inference_estimate("deploy", "nemotron", Some("L40S-1-48G"))
                .await
                .unwrap()
        )
    );
    assert_eq!(estimate["operation"], "inference-snap.deploy");
    assert!(estimate["note"].as_str().unwrap().contains("ESTIMATE"));
    assert!(plan["estimate"]["duration_seconds"].is_number());
    assert!(deployed["result"]["estimate"].is_object());
    // The record and the list never carry it.
    for v in [
        mcp(
            &a,
            "inference_snap_status",
            json!({"appliance": "nemotron"}),
        )
        .await,
        mcp(&a, "inference_snap_status", json!({})).await,
    ] {
        assert!(!v.to_string().contains(key));
    }

    // Validate, then destroy. The snapshot stays.
    let validated = mcp(
        &a,
        "inference_snap_validate",
        json!({"appliance": "nemotron", "client_request_id": "iv-1"}),
    )
    .await;
    assert_eq!(validated["result"]["passed"], true);
    let destroyed = mcp(
        &a,
        "inference_snap_destroy",
        json!({"appliance": "nemotron", "client_request_id": "ix-1"}),
    )
    .await;
    assert_eq!(destroyed["result"]["remaining"], json!([]));
    assert_eq!(h.billable_left(), 0);
    let snapshot = built["result"]["artifact"]["snapshot_id"].as_str().unwrap();
    assert!(h.cloud.snapshot_exists(snapshot));

    // The build cleaned up after itself: it had no key to hand out. No
    // other answer carries a key, and no configured secret appears.
    assert_eq!(built["result"]["access"], json!([]));
    for v in [&built, &shown, &validated, &destroyed] {
        assert!(!v.to_string().contains(key));
    }
    for v in [&built, &shown, &deployed, &validated, &destroyed] {
        assert!(!v.to_string().contains(API_KEY_VALUE));
    }
}

#[tokio::test]
async fn inference_snap_name_alone_plans_a_build_and_lists_the_documented_snaps() {
    let (h, a, _recipe, _manifest) = appliance_rig();
    let known = mcp(&a, "inference_snap_status", json!({"known_snaps": true})).await;
    let nano = known
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["snap"] == "nemotron-3-nano")
        .unwrap();
    assert_eq!(
        (nano["api_port"].as_u64(), nano["reserved_port"].as_u64()),
        (Some(8330), Some(8331))
    );

    // A plan from the name alone: documented port, HTTPS on 443, a
    // generated key. The SSH key is named because the test machine has no
    // default one.
    let plan = mcp(
        &a,
        "inference_snap_status",
        json!({"snap": "qwen3-6", "ssh_key": "/keys/id_ed25519"}),
    )
    .await;
    assert_eq!(plan["appliance"], "qwen3-6");
    assert_eq!(plan["snap"], "qwen3-6");
    assert_eq!(plan["recipe"], "inference-snap-appliance");
    assert_eq!(plan["recipe_version"], "1-tls-selfsigned");
    assert!(
        plan["public_endpoint"]
            .as_str()
            .unwrap()
            .ends_with(":443/v1")
    );
    assert_eq!(
        plan["secret_references"],
        json!(["generated:inference-snap.qwen3-6-build"])
    );
    let plain = mcp(
        &a,
        "inference_snap_status",
        json!({"snap": "smollm2", "cpu": true, "allow_plain_http": true, "ssh_key": "/keys/id_ed25519"}),
    )
    .await;
    assert!(
        plain["public_endpoint"]
            .as_str()
            .unwrap()
            .ends_with(":80/v1")
    );

    // A snap the documentation does not list is planned too: its port is
    // read from the installed snap.
    let unlisted = mcp(
        &a,
        "inference_snap_status",
        json!({"snap": "not-a-listed-snap", "channel": "beta", "ssh_key": "/keys/id_ed25519"}),
    )
    .await;
    assert!(
        unlisted["notes"]
            .to_string()
            .contains("read from the installed snap"),
        "{unlisted}"
    );
    // A mismatching manifest is refused.
    let (ok, v) = tool_result(
        &a,
        "inference_snap_build",
        &json!({"snap": "qwen3-6", "manifest_toml": APPLIANCE_MANIFEST, "client_request_id": "m-1"}),
    )
    .await;
    assert!(!ok, "{v}");
    assert!(v.to_string().contains("nemotron-3-nano"), "{v}");
    assert!(h.cloud.mutations().is_empty());
}

#[tokio::test]
async fn inference_tools_refuse_bad_input_without_touching_the_cloud() {
    let (h, a, _recipe, manifest) = appliance_rig();
    let (ok, v) = tool_result(
        &a,
        "inference_snap_build",
        &json!({"snap": "nemotron-3-nano", "manifest_toml": "not toml [", "client_request_id": "x"}),
    )
    .await;
    assert!(!ok, "{v}");
    assert_eq!(v["error"]["kind"], "usage");
    let (ok, v) = tool_result(
        &a,
        "inference_snap_status",
        &json!({"appliance": "x", "manifest_toml": manifest}),
    )
    .await;
    assert!(!ok, "{v}");
    let (ok, v) = tool_result(
        &a,
        "inference_snap_capture",
        &json!({"appliance": "nemotron", "client_request_id": "c"}),
    )
    .await;
    assert!(!ok, "{v}");
    assert_eq!(v["error"]["kind"], "usage");
    let (ok, _) = tool_result(
        &a,
        "inference_snap_destroy",
        &json!({"appliance": "nemotron"}),
    )
    .await;
    assert!(!ok, "client_request_id is required");
    assert!(h.cloud.mutations().is_empty());
}
