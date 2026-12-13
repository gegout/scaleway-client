//! Local MCP tool contracts and dispatch (MCP-01..04).
//!
//! These are *local* workflow tools. They are not upstream tool names.
//! Design v2 (sections 2 and 9) adds guest execution on deployments this
//! client owns and upstream delegation behind the application's policy
//! gate; neither decision is made here. Every handler parses, calls the
//! same [`App`] methods as the CLI, and renders.

use crate::background::Background;
use crate::shared::{self, GuestSpec, InstanceSpec};
use rust_decimal::Decimal;
use scwc_application::app::App;
use scwc_application::app_inference::InferenceBuildOptions;
use scwc_application::app_services::ManifestSource;
use scwc_application::catalog::ManifestFormat;
use scwc_application::config::EnvironmentManifest;
use scwc_application::delegate::ManageRequest;
use scwc_application::error::{AppError, AppResult};
use scwc_application::factory::CaptureOptions;
use scwc_application::guest::MAX_LOG_CHUNK_BYTES;
use scwc_application::inference_build::InferenceManifest;
use scwc_application::redact::sanitize;
use scwc_application::service::{
    ArtifactBuildOptions, ArtifactCaptureOptions, DeployServiceOptions, DestroyOptions,
    InstanceFilter,
};
use scwc_domain::{ServiceState, Timestamp};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;

pub const NAMESPACE: &str = "scaleway_client";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    ReadOnly,
    /// Changes local state only.
    LocalWrite,
    /// Runs commands or writes files on a guest this client owns.
    GuestWrite,
    /// Stops or snapshots a runtime this client owns.
    RuntimeChange,
    /// May create billable cloud resources.
    Billable,
    /// May delete cloud resources.
    Destructive,
}

pub struct ToolDef {
    pub name: &'static str,
    pub effect: Effect,
    pub summary: &'static str,
    /// `(name, type, required, description)`. Types: `string`, `boolean`,
    /// `integer` (not negative), `string_array`, `string_map` (object of
    /// strings) and `enum:a|b|c`.
    pub params: &'static [(&'static str, &'static str, bool, &'static str)],
}

const PROFILE_OPT: (&str, &str, bool, &str) = (
    "profile",
    "string",
    false,
    "Profile alias. Defaults to the configured default profile.",
);
const PROFILE_REQ: (&str, &str, bool, &str) = (
    "profile",
    "string",
    true,
    "Profile alias. Explicit scope is required for this tool.",
);
const REQUEST_ID: (&str, &str, bool, &str) = (
    "client_request_id",
    "string",
    true,
    "Caller-chosen ID, 1-128 chars of [A-Za-z0-9._:-]. Repeating it replays the first result instead of acting twice.",
);
const ENVIRONMENT: (&str, &str, bool, &str) = (
    "environment",
    "string",
    true,
    "Registered environment name.",
);
const DEPLOYMENT: (&str, &str, bool, &str) =
    ("deployment", "string", true, "Deployment ID (UUID).");
const REQUEST_ID_OPT: (&str, &str, bool, &str) = (
    "client_request_id",
    "string",
    false,
    "Caller-chosen ID, 1-128 chars of [A-Za-z0-9._:-]. Required by the modes that change something; repeating it replays the first result.",
);
const WAIT: (&str, &str, bool, &str) = (
    "wait",
    "boolean",
    false,
    "Default true: return when the work is done. false: start the work in the server and return {status: accepted, client_request_id, poll: get_operation_status} at once; poll get_operation_status with the same client_request_id.",
);
const SERVICE: (&str, &str, bool, &str) = (
    "service",
    "string",
    true,
    "Catalog service reference: name or name@version.",
);
const INSTANCE: (&str, &str, bool, &str) = (
    "instance",
    "string",
    true,
    "Service instance ID (UUID), from service_deploy or service_status.",
);
const KIND_ENUM: &str = "enum:hardware|application|service|artifact|budget";
const STATE_ENUM: &str = "enum:provisioning|initializing|ready|suspending|suspended|resuming|destroying|destroyed|failed";

pub const TOOLS: &[ToolDef] = &[
    // --- read tools (MCP-02) ---
    ToolDef {
        name: "discover_capabilities",
        effect: Effect::ReadOnly,
        summary: "Report which upstream Scaleway operations the installed scw MCP server really supports. Performs no mutation.",
        params: &[PROFILE_OPT],
    },
    ToolDef {
        name: "validate_connection",
        effect: Effect::ReadOnly,
        summary: "Check project access and organization association for a profile. Billing permission is reported separately.",
        params: &[PROFILE_OPT],
    },
    ToolDef {
        name: "list_environments",
        effect: Effect::ReadOnly,
        summary: "List registered environment definitions (latest revision of each).",
        params: &[],
    },
    ToolDef {
        name: "get_environment",
        effect: Effect::ReadOnly,
        summary: "Show one environment definition. Contains secret references, never secret values.",
        params: &[ENVIRONMENT],
    },
    ToolDef {
        name: "list_resources",
        effect: Effect::ReadOnly,
        summary: "Inventory servers, volumes, IPs and snapshots in the profile scope, annotated with ownership. An observation is not proof of ownership.",
        params: &[PROFILE_OPT],
    },
    ToolDef {
        name: "get_deployment",
        effect: Effect::ReadOnly,
        summary: "Show one deployment with its attempts and resources.",
        params: &[DEPLOYMENT],
    },
    ToolDef {
        name: "get_operation_status",
        effect: Effect::ReadOnly,
        summary: "Show the durable status of an operation. An operation whose process is gone is reported as interrupted, never as running.",
        params: &[
            (
                "operation",
                "string",
                false,
                "Operation ID (UUID). Give this or client_request_id.",
            ),
            (
                "client_request_id",
                "string",
                false,
                "The client_request_id the operation was started with. Give this or operation.",
            ),
        ],
    },
    ToolDef {
        name: "get_consumption",
        effect: Effect::ReadOnly,
        summary: "Costs: provider-reported amounts, estimated burn rate and forecast, kept apart. Billing may be unavailable; nothing is invented.",
        params: &[
            PROFILE_OPT,
            (
                "period",
                "string",
                false,
                "Billing period, YYYY-MM. Defaults to the current month.",
            ),
        ],
    },
    ToolDef {
        name: "estimate_deployment_cost",
        effect: Effect::ReadOnly,
        summary: "FORECAST for an environment over a number of hours, per hardware candidate. Unknown rates are reported as unknown.",
        params: &[
            ENVIRONMENT,
            (
                "hours",
                "string",
                true,
                "Decimal number of hours, for example \"8\" or \"1.5\".",
            ),
        ],
    },
    ToolDef {
        name: "find_idle_resources",
        effect: Effect::ReadOnly,
        summary: "Find stopped or over-runtime owned runtimes. Without activity telemetry, idle is reported as unknown, not idle.",
        params: &[PROFILE_OPT],
    },
    ToolDef {
        name: "find_orphaned_resources",
        effect: Effect::ReadOnly,
        summary: "Find possible orphans: marked resources without a record, unattached IPs, detached volumes. Foreign resources are never actionable.",
        params: &[PROFILE_OPT],
    },
    // --- mutation and workflow tools (MCP-03) ---
    ToolDef {
        name: "register_environment",
        effect: Effect::LocalWrite,
        summary: "Register an environment from a TOML manifest. Local write only. Unknown keys are rejected; changed content becomes a new revision.",
        params: &[
            (
                "manifest_toml",
                "string",
                true,
                "Environment manifest as TOML text.",
            ),
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "build_environment",
        effect: Effect::Billable,
        summary: "BILLABLE. Provision a build guest, run the environment's installer recipe, and optionally capture an artifact. Failed provisioning is always compensated.",
        params: &[
            ENVIRONMENT,
            (
                "capture",
                "boolean",
                false,
                "Capture a protected artifact when the build validates.",
            ),
            WAIT,
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "capture_environment",
        effect: Effect::Billable,
        summary: "BILLABLE (snapshot storage). Stop a Ready deployment's guest and capture a new protected artifact. Never overwrites an existing artifact.",
        params: &[
            DEPLOYMENT,
            (
                "application",
                "string",
                false,
                "Application name to record.",
            ),
            (
                "application_version",
                "string",
                false,
                "Application version to record.",
            ),
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "restore_volume",
        effect: Effect::Billable,
        summary: "BILLABLE (volume storage). Create a new writable volume from a registered snapshot artifact. The snapshot itself is never modified.",
        params: &[
            PROFILE_REQ,
            (
                "artifact",
                "string",
                true,
                "Registered artifact (snapshot) ID.",
            ),
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "deploy_environment",
        effect: Effect::Billable,
        summary: "BILLABLE. Deploy an environment with ordered hardware fallback, or return a plan with plan_only. Reuses a healthy Ready deployment. Zone and artifact never change during fallback.",
        params: &[
            ENVIRONMENT,
            (
                "plan_only",
                "boolean",
                false,
                "Return the plan only. Makes no mutation.",
            ),
            WAIT,
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "install_application",
        effect: Effect::Billable,
        summary: "BILLABLE (the runtime keeps running). Run the environment's installer recipe on an existing Ready deployment. Gated (unverified) recipe steps fail explicitly.",
        params: &[DEPLOYMENT, REQUEST_ID],
    },
    ToolDef {
        name: "destroy_environment_runtime",
        effect: Effect::Destructive,
        summary: "DESTRUCTIVE. Delete the runtime of one deployment: server, generated volumes, allocated IP. Retained volumes are detached; snapshots are never touched. Absence is verified.",
        params: &[DEPLOYMENT, REQUEST_ID],
    },
    ToolDef {
        name: "cleanup_failed_deployments",
        effect: Effect::Destructive,
        summary: "DESTRUCTIVE. Reconcile a profile and clean attempts that never reached Ready or whose cleanup is unfinished. Only resources proven owned are deleted. dry_run only observes.",
        params: &[
            PROFILE_REQ,
            (
                "dry_run",
                "boolean",
                false,
                "Observe only. Makes no mutation.",
            ),
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "plan_optimization",
        effect: Effect::LocalWrite,
        summary: "Produce a read-only optimization plan with evidence, ownership, savings, risks and an expiry. Nothing is changed in the cloud.",
        params: &[PROFILE_REQ],
    },
    ToolDef {
        name: "apply_optimization",
        effect: Effect::Destructive,
        summary: "DESTRUCTIVE. Apply a plan. Every condition is rechecked; needs authorize=true. Never deletes a protected artifact, a foreign resource or an active session on a recommendation alone.",
        params: &[
            PROFILE_REQ,
            ("plan", "string", true, "Plan ID from plan_optimization."),
            (
                "authorize",
                "boolean",
                true,
                "Explicit authorization. Must be true.",
            ),
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "cancel_operation",
        effect: Effect::LocalWrite,
        summary: "Request cancellation of a running operation. A deployment cancelled before Ready is compensated.",
        params: &[
            (
                "operation",
                "string",
                false,
                "Operation ID (UUID). Give this or client_request_id.",
            ),
            (
                "client_request_id",
                "string",
                false,
                "The client_request_id the operation was started with. Give this or operation.",
            ),
        ],
    },
    // --- design v2, section 9 ---
    ToolDef {
        name: "resource_discover",
        effect: Effect::ReadOnly,
        summary: "List the resource kinds and verbs the installed upstream server exposes, by discovery, with the policy decision for each. With tool: that tool's class, confirmation need and discovered input schema. With kind: list the resources of that kind through the read-only session.",
        params: &[
            PROFILE_OPT,
            (
                "namespace",
                "string",
                false,
                "Only this namespace, for example instance or block.",
            ),
            (
                "tool",
                "string",
                false,
                "Describe this discovered upstream tool instead of listing everything.",
            ),
            (
                "kind",
                "string",
                false,
                "List resources of this kind instead, for example server, volume, snapshot, ip, security-group, private-network, ssh-key, image.",
            ),
        ],
    },
    ToolDef {
        name: "resource_manage",
        effect: Effect::Destructive,
        summary: "BILLABLE or DESTRUCTIVE, by verb. Run one discovered upstream tool on a resource through the policy gate: reads use the read-only session; create, update and actions are allowed only in the configured namespaces; delete, or any change to a resource this client does not own, needs confirm_foreign=true and is audited. Arguments are checked against the discovered schema. Protected artifacts are never deleted this way. Use dry_run first.",
        params: &[
            PROFILE_REQ,
            (
                "tool",
                "string",
                true,
                "Discovered upstream tool name, from resource_discover. Never guessed.",
            ),
            (
                "arguments",
                "string_map",
                false,
                "Tool arguments as an object of strings. Scope arguments are filled from the profile.",
            ),
            (
                "dry_run",
                "boolean",
                false,
                "Validate everything and return what would be sent, without calling upstream.",
            ),
            (
                "confirm_foreign",
                "boolean",
                false,
                "Explicit confirmation for a delete, or for changing a resource this client does not own.",
            ),
            WAIT,
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "catalog_search",
        effect: Effect::ReadOnly,
        summary: "Search the local catalog of hardware profiles, applications, services, artifacts and budgets by text, kind and tags. An empty query lists everything.",
        params: &[
            (
                "query",
                "string",
                false,
                "Text looked for in names, descriptions and tags.",
            ),
            ("kind", KIND_ENUM, false, "Only this kind of entity."),
            (
                "tags",
                "string_array",
                false,
                "Only entities that carry every one of these tags.",
            ),
        ],
    },
    ToolDef {
        name: "catalog_get",
        effect: Effect::ReadOnly,
        summary: "Show one catalog entity in full. Contains secret references, never secret values.",
        params: &[
            ("kind", KIND_ENUM, true, "Kind of the entity."),
            (
                "reference",
                "string",
                true,
                "name or name@version (an artifact: its ID). A bare name is the highest version.",
            ),
        ],
    },
    ToolDef {
        name: "catalog_register",
        effect: Effect::LocalWrite,
        summary: "Register a hardware profile, application, service or budget from manifest text. Local write only. A stored name@version is immutable: identical content is a no-op, different content is a conflict. Relative file references (install files, script = \"./x.sh\") are not available over MCP: inline the content, or register the file with the CLI.",
        params: &[
            ("manifest", "string", true, "Manifest text, one entity."),
            (
                "format",
                "enum:toml|json",
                false,
                "Format of the manifest text. Default toml.",
            ),
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "catalog_remove",
        effect: Effect::LocalWrite,
        summary: "Remove a catalog entity. Local write only. Refused while something still refers to it.",
        params: &[
            ("kind", KIND_ENUM, true, "Kind of the entity."),
            ("reference", "string", true, "name or name@version."),
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "artifact_build",
        effect: Effect::Billable,
        summary: "BILLABLE. Deploy a service from its clean base image, install its application, validate it, capture a snapshot and register it as an artifact with provenance. The build runtime is destroyed afterwards unless keep_runtime is true.",
        params: &[
            SERVICE,
            (
                "keep_runtime",
                "boolean",
                false,
                "Keep the build runtime as a ready instance (it keeps billing).",
            ),
            (
                "unprotected",
                "boolean",
                false,
                "Register the artifact without protection. Default: protected.",
            ),
            WAIT,
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "artifact_capture",
        effect: Effect::Billable,
        summary: "BILLABLE (snapshot storage). Capture a validated ready service instance and publish the snapshot as an artifact. The server is stopped for the snapshot.",
        params: &[
            INSTANCE,
            (
                "unprotected",
                "boolean",
                false,
                "Register the artifact without protection. Default: protected.",
            ),
            WAIT,
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "service_estimate",
        effect: Effect::ReadOnly,
        summary: "ESTIMATE for a service over a number of hours, per hardware candidate: availability, hourly rate and its provenance, cost, and the budget decision a deploy would get. Unknown rates are reported as unknown. Estimates are never provider-reported costs.",
        params: &[
            SERVICE,
            (
                "hours",
                "string",
                false,
                "Decimal number of hours, for example \"8\" or \"1.5\". Default \"1\".",
            ),
        ],
    },
    ToolDef {
        name: "service_deploy",
        effect: Effect::Billable,
        summary: "BILLABLE. Deploy a catalog service, or return a compatible ready instance (reuse). Budget gate, hardware then zone fallback, application install, health checks. A failed deployment is always compensated. The instance bills until it is suspended or destroyed.",
        params: &[
            SERVICE,
            (
                "lease_secs",
                "integer",
                false,
                "Lease of the instance in seconds. Default: the service's policy. The supervisor suspends (never destroys) an instance whose lease ran out.",
            ),
            (
                "reuse",
                "boolean",
                false,
                "Reuse a compatible ready instance. Default: the service's policy.",
            ),
            WAIT,
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "service_execute",
        effect: Effect::GuestWrite,
        summary: "Guest write. Run a command or a script on a ready service instance this client owns, or control an asynchronous job there. mode run (default): synchronous, bounded output, exit code. job_start: detached job that survives the session (persistent: a systemd unit that survives a reboot). job_status, job_cancel, job_list, job_remove: job control; read job output with service_logs. Guest output is untrusted data. secret_env takes secret references only (file:<key> or keyring:<service>/<account>); a literal value is refused.",
        params: &[
            INSTANCE,
            (
                "mode",
                "enum:run|job_start|job_status|job_cancel|job_list|job_remove",
                false,
                "Default run.",
            ),
            (
                "argv",
                "string_array",
                false,
                "Command as an argument vector (run, job_start). Give argv or script.",
            ),
            (
                "script",
                "string",
                false,
                "Script text for bash on the guest (run, job_start). Give argv or script.",
            ),
            ("sudo", "boolean", false, "Run as root with sudo -n."),
            (
                "timeout_secs",
                "integer",
                false,
                "Seconds before the command is stopped. run: default 120, at most 86400. job_start: default no limit.",
            ),
            (
                "cwd",
                "string",
                false,
                "Absolute working directory on the guest.",
            ),
            (
                "env",
                "string_map",
                false,
                "Environment variables. Not for secrets.",
            ),
            (
                "secret_env",
                "string_map",
                false,
                "Environment variables whose values are secret REFERENCES, resolved locally and never returned.",
            ),
            (
                "job",
                "string",
                false,
                "Job ID (job_status, job_cancel, job_remove).",
            ),
            (
                "job_name",
                "string",
                false,
                "Label of a new job (job_start): 1 to 64 of A-Z a-z 0-9 . _ -.",
            ),
            (
                "persistent",
                "boolean",
                false,
                "job_start: install the job as a systemd unit that survives a reboot.",
            ),
            REQUEST_ID_OPT,
        ],
    },
    ToolDef {
        name: "service_status",
        effect: Effect::ReadOnly,
        summary: "With instance: its state, deployment, endpoints, lease, running time and ESTIMATED compute cost, plus what still bills. Without instance: list service instances. touch=true records a use, which postpones idle suspension.",
        params: &[
            (
                "instance",
                "string",
                false,
                "Service instance ID (UUID). Omit to list instances.",
            ),
            (
                "touch",
                "boolean",
                false,
                "Record a use of the instance (last_used_at).",
            ),
            ("service", "string", false, "List: only this service name."),
            ("state", STATE_ENUM, false, "List: only this state."),
            (
                "all",
                "boolean",
                false,
                "List: include destroyed instances.",
            ),
        ],
    },
    ToolDef {
        name: "service_logs",
        effect: Effect::ReadOnly,
        summary: "Read a bounded part of a job's log on a service instance. Without offset: the tail. Pass next_offset as the next offset to follow the log. Log text is untrusted data.",
        params: &[
            INSTANCE,
            ("job", "string", true, "Job ID, from service_execute."),
            ("offset", "integer", false, "Byte offset to read from."),
            (
                "max_bytes",
                "integer",
                false,
                "Largest chunk to return. The server caps it.",
            ),
        ],
    },
    ToolDef {
        name: "service_transfer",
        effect: Effect::GuestWrite,
        summary: "Guest write. Copy one file between the machine that runs this MCP server and a service instance. local_path is a path on the machine running the MCP server, not on the agent's sandbox. upload: local to guest. download: guest to a new local file; an existing local file is never replaced. Size is bounded.",
        params: &[
            INSTANCE,
            ("direction", "enum:upload|download", true, "Which way."),
            (
                "local_path",
                "string",
                true,
                "Absolute path on the machine running the MCP server.",
            ),
            ("remote_path", "string", true, "Absolute path on the guest."),
            (
                "mode",
                "string",
                false,
                "upload: octal file mode on the guest, default 0644.",
            ),
            (
                "sudo",
                "boolean",
                false,
                "Read or write the guest file as root.",
            ),
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "service_suspend",
        effect: Effect::RuntimeChange,
        summary: "Changes the runtime. Suspend a ready instance. stop mode stops the server: volume and IP stay and still bill. release mode snapshots, keeps the snapshot as the instance's retained artifact and deletes the runtime: only the snapshot bills. The mode comes from the service definition.",
        params: &[
            INSTANCE,
            ("reason", "string", false, "Why, for the audit log."),
            WAIT,
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "service_resume",
        effect: Effect::Billable,
        summary: "BILLABLE. Resume a suspended instance: start the server, or deploy again from the retained snapshot, then re-run the health checks.",
        params: &[INSTANCE, WAIT, REQUEST_ID],
    },
    ToolDef {
        name: "service_destroy",
        effect: Effect::Destructive,
        summary: "DESTRUCTIVE. Destroy the runtime of a service instance. Retained snapshots are kept unless delete_retained is true; with true the instance's retained data is deleted for good. Absence is verified.",
        params: &[
            INSTANCE,
            (
                "delete_retained",
                "boolean",
                true,
                "Must be stated. true also deletes the snapshots this instance retained (DESTRUCTIVE for retained data). false keeps them.",
            ),
            WAIT,
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "inference_snap_status",
        effect: Effect::ReadOnly,
        summary: "Inference appliances (a Canonical inference snap behind an authenticated proxy, captured as a snapshot). Without arguments: every appliance with its state (defined, built, captured, validated, failed). With appliance: the full record: snapshot ID, name, size, zone, OS, kernel, NVIDIA driver, snap revision, engine, model, checksum, validated and potential hardware, endpoints, validation evidence. With appliance and show_api_key=true: the endpoint, the generated API key and the certificate of each running runtime of that appliance, for whoever asked for it. With snap or manifest_toml: validate and return the build plan; nothing is created. With known_snaps=true: the inference snaps this build knows by name, with their documented ports.",
        params: &[
            (
                "appliance",
                "string",
                false,
                "Appliance name, snapshot name or snapshot ID.",
            ),
            (
                "show_api_key",
                "boolean",
                false,
                "With appliance: return how to reach its running runtimes, including the generated API key.",
            ),
            (
                "estimate",
                "string",
                false,
                "With appliance: return the ESTIMATED duration and cost of one operation on it (build, deploy, validate, capture or destroy), from earlier runs. Call it before a billable call. A plan (snap or manifest_toml) already contains the estimate of its build.",
            ),
            (
                "hardware",
                "string",
                false,
                "With estimate: the instance type to estimate for. The appliance's validated type when absent.",
            ),
            (
                "snap",
                "string",
                false,
                "Name of an inference snap, for example nemotron-3-nano. Returns the plan of a build by name.",
            ),
            (
                "manifest_toml",
                "string",
                false,
                "An inference appliance manifest (TOML) to validate. Returns the plan only.",
            ),
            (
                "known_snaps",
                "boolean",
                false,
                "List the documented inference snaps and their ports.",
            ),
            (
                "name",
                "string",
                false,
                "With snap: appliance name of the plan. The snap name when absent.",
            ),
            (
                "zone",
                "string",
                false,
                "With snap: zone of the plan. The zone of the profile when absent.",
            ),
            (
                "instance_types",
                "string_array",
                false,
                "With snap: ordered instance types of the plan.",
            ),
            (
                "channel",
                "string",
                false,
                "With snap: snap channel, for example beta. The store default when absent.",
            ),
            (
                "cpu",
                "boolean",
                false,
                "With snap: plan a CPU-only appliance.",
            ),
            (
                "allow_plain_http",
                "boolean",
                false,
                "With snap: plan plain HTTP on port 80 instead of HTTPS on port 443.",
            ),
            (
                "ssh_key",
                "string",
                false,
                "With snap: path of the SSH private key. A default key when absent.",
            ),
        ],
    },
    ToolDef {
        name: "inference_snap_build",
        effect: Effect::Billable,
        summary: "BILLABLE. Build an inference snap appliance from the name of an inference snap (snap) or from a manifest (manifest_toml): provision a GPU instance with the ordered hardware fallback (one zone, failed attempts cleaned up first), install and configure the inference snap, the authenticated proxy and the firewall, validate (GPU, model, /v1/models, chat, SSE streaming, 401 without token, automatic startup after a reboot), capture the boot volume, restore it on a fresh instance and validate again, then register the snapshot as validated and destroy the temporary instances. Takes 20 to 60 minutes: use wait=false. The public endpoint is HTTPS on port 443, or plain HTTP on port 80 with allow_plain_http. The API key is generated by this client and is never in the snapshot; when a runtime stays up (no_capture) it is returned in access, or later by inference_snap_status with show_api_key.",
        params: &[
            (
                "snap",
                "string",
                true,
                "Name of the inference snap, for example nemotron-3-nano. This is all a build needs: its ports come from the inference snaps documentation; engine and model are read from the installed snap.",
            ),
            (
                "manifest_toml",
                "string",
                false,
                "An inference appliance manifest (TOML) for the same snap, when the defaults do not fit. It then replaces name, zone, instance_types, cpu, allow_plain_http and ssh_key. Secrets are references, never values.",
            ),
            (
                "name",
                "string",
                false,
                "With snap: appliance name. The snap name when absent.",
            ),
            (
                "zone",
                "string",
                false,
                "With snap: zone. The zone of the profile when absent.",
            ),
            (
                "instance_types",
                "string_array",
                false,
                "With snap: ordered instance types. A default GPU list when absent.",
            ),
            (
                "channel",
                "string",
                false,
                "With snap: snap channel, for example beta. The store default when absent.",
            ),
            (
                "cpu",
                "boolean",
                false,
                "With snap: a CPU-only appliance on a plain Ubuntu image.",
            ),
            (
                "allow_plain_http",
                "boolean",
                false,
                "With snap: plain HTTP on port 80 instead of HTTPS on port 443. The API key then travels unencrypted.",
            ),
            (
                "ssh_key",
                "string",
                false,
                "With snap: path of the SSH private key registered in the Scaleway project. A default key when absent.",
            ),
            (
                "no_capture",
                "boolean",
                false,
                "Stop after the build validation and keep the runtime running (it keeps billing).",
            ),
            (
                "skip_restore_validation",
                "boolean",
                false,
                "Capture without proving the snapshot by a restore. The appliance stays captured, not validated.",
            ),
            WAIT,
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "inference_snap_validate",
        effect: Effect::GuestWrite,
        summary: "Guest write. Validate the running runtime of an inference appliance (its build runtime or a runtime deployed from its snapshot): guest checks, checks through the public endpoint and, with reboot=true, a reboot followed by the same checks to prove automatic startup. A failed check is reported in the result (passed=false), not as an error.",
        params: &[
            ("appliance", "string", true, "Appliance name."),
            (
                "deployment",
                "string",
                false,
                "Deployment ID, when the appliance has more than one running runtime.",
            ),
            (
                "reboot",
                "boolean",
                false,
                "Reboot the guest and repeat the checks. Interrupts the service for a few minutes.",
            ),
            WAIT,
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "inference_snap_capture",
        effect: Effect::Billable,
        summary: "BILLABLE. Capture the validated build runtime of an appliance (from inference_snap_build with no_capture=true): seal the image, stop the instance, snapshot the boot volume, restore it on a fresh instance, validate again, register the snapshot and destroy the temporary instances.",
        params: &[
            ("appliance", "string", true, "Appliance name."),
            (
                "skip_restore_validation",
                "boolean",
                false,
                "Capture without proving the snapshot by a restore. The appliance stays captured, not validated.",
            ),
            WAIT,
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "inference_snap_deploy",
        effect: Effect::Billable,
        summary: "BILLABLE. Start an instance from a validated appliance snapshot (ordered hardware fallback, same zone), generate a new API key for it, inject it, check that inference answers and return access: the endpoint, the API key and, for HTTPS, the certificate generated on the instance. Give access to whoever asked for the appliance and do not store the key elsewhere. Refused for a snapshot that was never validated by a restore unless allow_unvalidated is true. The instance bills until inference_snap_destroy.",
        params: &[
            (
                "artifact",
                "string",
                true,
                "Appliance name, snapshot name or snapshot ID.",
            ),
            (
                "allow_unvalidated",
                "boolean",
                false,
                "Deploy a snapshot whose restore was never validated.",
            ),
            (
                "instance",
                "string",
                false,
                "Label of one more, independent instance (1 to 16 lowercase letters and digits), for several instances of one snapshot. Each has its own address and API key.",
            ),
            (
                "instance_types",
                "string_array",
                false,
                "With instance: ordered instance types for this instance, replacing the appliance's own hardware list.",
            ),
            WAIT,
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "inference_snap_destroy",
        effect: Effect::Destructive,
        summary: "DESTRUCTIVE. Destroy every runtime of an appliance: build runtimes and every instance deployed from its snapshot, with verified cleanup. The snapshot is kept unless delete_snapshot is true. Anything that could not be verified absent is listed.",
        params: &[
            ("appliance", "string", true, "Appliance name."),
            (
                "delete_snapshot",
                "boolean",
                false,
                "Also delete the snapshot, PERMANENTLY, and remove the appliance from the catalog, so that nothing of it bills any more. Only on the owner's explicit request.",
            ),
            WAIT,
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "anbox_status",
        effect: Effect::ReadOnly,
        summary: "The on-demand ARM64 Android test environment (an Anbox Cloud Appliance with the device profile of a Samsung Galaxy S22 Ultra). Without arguments: the appliance (artifact and its validation, running runtime, Android instance, package, cost so far as an ESTIMATE, when it will be shut down). With plan=true: the zone and the ARM64 instance types that would be used, discovered from the provider with prices, and the estimated duration and cost of preparing it; nothing is created. With profile=true: the device profile and what it does NOT reproduce (stock Android, software rendering, no Google Play services, no sensors).",
        params: &[
            (
                "plan",
                "boolean",
                false,
                "Return what anbox_prepare would do. Read only.",
            ),
            (
                "profile",
                "boolean",
                false,
                "Return the device profile and its limits.",
            ),
            (
                "zones",
                "string_array",
                false,
                "With plan: zones in order of preference. The profile's zone when absent.",
            ),
            (
                "instance_types",
                "string_array",
                false,
                "With plan: ARM64 instance types in order. Discovered, cheapest first, when absent.",
            ),
        ],
    },
    ToolDef {
        name: "anbox_prepare",
        effect: Effect::Billable,
        summary: "BILLABLE. Build the reusable Anbox appliance once: provision the cheapest ARM64 instance that fits (8 vCPUs, 16 GB by default), install Ubuntu Pro and the Anbox Cloud Appliance on Ubuntu 24.04, download the Android image, validate (ARM64, binder, storage, network, streaming gateway, private management ports), snapshot, restore the snapshot on another instance and validate again. Only then is the artifact reusable. Takes about 20 minutes: use wait=false. Temporary instances are destroyed; the snapshot bills as storage.",
        params: &[
            (
                "appliance",
                "string",
                true,
                "The appliance to build. Always \"anbox-arm64\".",
            ),
            (
                "zones",
                "string_array",
                false,
                "Zones in order of preference. The profile's zone when absent.",
            ),
            (
                "instance_types",
                "string_array",
                false,
                "ARM64 instance types in order. Discovered, cheapest first, when absent.",
            ),
            (
                "keep_runtime",
                "boolean",
                false,
                "Keep the restored instance running as the appliance (it keeps billing).",
            ),
            WAIT,
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "anbox_run",
        effect: Effect::Billable,
        summary: "BILLABLE. Run an Android APK on the Anbox appliance: restore the appliance from its snapshot (or reuse the running one; prepare it first when none exists), check the APK (ARM ABIs, Android version, Google Play services, hardware it needs), install it as an Anbox application, launch an Android instance with the device profile and return link: a browser URL to see and touch the app. The link holds a token that expires; give it to whoever asked and do not store it. The appliance bills until anbox_destroy.",
        params: &[
            (
                "apk",
                "string_array",
                true,
                "Local paths: one .apk, several split .apk files, or one .apks/.xapk container.",
            ),
            (
                "keep_state",
                "boolean",
                false,
                "Keep the Android instance and its data and replace the APK in it. Default: a clean application state.",
            ),
            (
                "zones",
                "string_array",
                false,
                "Only when the appliance must be prepared: zones in order of preference.",
            ),
            (
                "instance_types",
                "string_array",
                false,
                "Only when the appliance must be prepared: ARM64 instance types in order.",
            ),
            WAIT,
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "anbox_session",
        effect: Effect::GuestWrite,
        summary: "Guest write. Use the running Android instance of the Anbox appliance. action=link: a new browser link (it holds a token that expires). action=logs: logcat of the app of the last run. action=screenshot: take a screenshot and save it to the local path in output. action=adb: run one adb command (argv in adb_args, for example [\"shell\",\"pm\",\"list\",\"packages\"]); ADB is bridged on the appliance and is never exposed.",
        params: &[
            ("action", "string", true, "link, logs, screenshot or adb."),
            (
                "package",
                "string",
                false,
                "With logs: another package than the one of the last run.",
            ),
            (
                "output",
                "string",
                false,
                "With screenshot: local file to write. Default: anbox-screenshot.png in the working directory.",
            ),
            (
                "adb_args",
                "string_array",
                false,
                "With adb: the arguments of the adb command.",
            ),
        ],
    },
    ToolDef {
        name: "anbox_destroy",
        effect: Effect::Destructive,
        summary: "DESTRUCTIVE. Destroy the running Anbox appliance (instance, IP, volume) with verified cleanup. The reusable snapshot is kept unless delete_artifact is true, so the next anbox_run starts in a few minutes. With delete_artifact=true the snapshot is deleted PERMANENTLY and nothing of the appliance bills any more.",
        params: &[
            (
                "appliance",
                "string",
                true,
                "The appliance. Always \"anbox-arm64\".",
            ),
            (
                "delete_artifact",
                "boolean",
                false,
                "Also delete the snapshot, permanently. Only on the owner's explicit request.",
            ),
            WAIT,
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "budget_status",
        effect: Effect::ReadOnly,
        summary: "Budgets against usage, per scope and window, with three separate figures (provider-reported, ESTIMATED, projected), the notifications of the supervisor, and whether the supervisor is running. A budget is a control loop, not a guarantee: billing is delayed, storage and IPs bill while compute is stopped, and enforcement works only while the supervisor runs.",
        params: &[(
            "since_hours",
            "integer",
            false,
            "Only notifications of the last N hours. Default: all kept notifications.",
        )],
    },
    ToolDef {
        name: "budget_configure",
        effect: Effect::LocalWrite,
        summary: "Set or remove a budget policy. Local write only; it changes what later billable calls are allowed to do. set: a budget manifest (kind = \"budget\"). remove: the scope (account, project, agent:<name>, service:<name>, deployment:<id>).",
        params: &[
            ("action", "enum:set|remove", true, "What to do."),
            ("manifest", "string", false, "set: budget manifest text."),
            (
                "format",
                "enum:toml|json",
                false,
                "set: format of the manifest text. Default toml.",
            ),
            ("scope", "string", false, "remove: scope of the policy."),
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "cost_forecast",
        effect: Effect::ReadOnly,
        summary: "FORECAST of spending to the end of each budget window from the current burn rate, kept apart from provider-reported and estimated figures. Unknown rates make the forecast incomplete, and it says so.",
        params: &[(
            "scope",
            "string",
            false,
            "Only this budget scope. Default: every scope with a policy.",
        )],
    },
    ToolDef {
        name: "usage_optimize",
        effect: Effect::Destructive,
        summary: "action plan: a read-only optimization plan with evidence, ownership, savings, risks and an expiry. action apply: DESTRUCTIVE, applies a plan by ID; every condition is rechecked and confirm must be true. Never deletes a protected artifact or a foreign resource.",
        params: &[
            PROFILE_REQ,
            ("action", "enum:plan|apply", true, "plan or apply."),
            ("plan", "string", false, "apply: plan ID from action plan."),
            (
                "confirm",
                "boolean",
                false,
                "apply: explicit authorization. Must be true.",
            ),
            REQUEST_ID,
        ],
    },
    ToolDef {
        name: "instance_create",
        effect: Effect::Billable,
        summary: "BILLABLE. Create one tracked instance without writing a manifest: registers an environment called name and deploys it with ordered hardware fallback. With script, the script runs on the instance once it is reachable. Destroy it with destroy_environment_runtime. Prefer service_deploy when a catalog service fits.",
        params: &[
            (
                "name",
                "string",
                true,
                "Name of the environment to register for this instance.",
            ),
            (
                "types",
                "string_array",
                true,
                "Commercial types, in fallback order.",
            ),
            (
                "image",
                "string",
                false,
                "Image label or ID to boot from. Default: ubuntu_resolute (Ubuntu 26.04) when neither image nor snapshot is given.",
            ),
            (
                "snapshot",
                "string",
                false,
                "Block snapshot ID to boot from, instead of an image.",
            ),
            (
                "zone",
                "string",
                false,
                "Zone. Default: the profile's zone.",
            ),
            ("ssh_user", "string", false, "SSH user. Default root."),
            (
                "ssh_key_path",
                "string",
                false,
                "Path, on the machine running the MCP server, of the SSH private key whose public key the image accepts. A path, never key material.",
            ),
            (
                "script",
                "string",
                false,
                "Script text to run on the instance after boot. Needs ssh_key_path.",
            ),
            PROFILE_OPT,
            WAIT,
            REQUEST_ID,
        ],
    },
];

pub fn full_name(tool: &ToolDef) -> String {
    format!("{NAMESPACE}_{}", tool.name)
}

/// Strict JSON Schema for a tool's input.
pub fn input_schema(tool: &ToolDef) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for (name, ty, req, description) in tool.params {
        let mut property = match *ty {
            "integer" => json!({"type": "integer", "minimum": 0}),
            "string_array" => json!({"type": "array", "items": {"type": "string"}}),
            "string_map" => {
                json!({"type": "object", "additionalProperties": {"type": "string"}})
            }
            other => match other.strip_prefix("enum:") {
                Some(values) => {
                    json!({"type": "string", "enum": values.split('|').collect::<Vec<_>>()})
                }
                None => json!({"type": other}),
            },
        };
        property["description"] = json!(description);
        properties.insert((*name).to_owned(), property);
        if *req {
            required.push(*name);
        }
    }
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

impl Effect {
    /// The effect class every description states (design v2, section 9).
    pub fn label(self) -> &'static str {
        match self {
            Self::ReadOnly => "read",
            Self::LocalWrite => "local write",
            Self::GuestWrite => "guest write",
            Self::RuntimeChange => "changes runtime",
            Self::Billable => "billable",
            Self::Destructive => "destructive",
        }
    }
}

/// Tools whose call passes the budget gate in the application layer.
pub fn budget_gated(tool: &ToolDef) -> bool {
    tool.effect == Effect::Billable || tool.name == "resource_manage"
}

/// Tools that take `wait` and can run in the background.
pub fn long_running(tool: &ToolDef) -> bool {
    tool.params.iter().any(|p| p.0 == "wait")
}

pub fn description(tool: &ToolDef) -> String {
    let mut text = format!("{} Effect: {}.", tool.summary, tool.effect.label());
    if budget_gated(tool) {
        text.push_str(
            " Budgets are enforced before anything is created and can refuse the call (error kind policy_refused).",
        );
    }
    text
}

/// MCP tool definition as JSON.
pub fn definition(tool: &ToolDef) -> Value {
    json!({
        "name": full_name(tool),
        "description": description(tool),
        "inputSchema": input_schema(tool),
        "annotations": {
            "readOnlyHint": tool.effect == Effect::ReadOnly,
            "destructiveHint": tool.effect == Effect::Destructive,
            "idempotentHint": tool.params.iter().any(|p| p.0 == "client_request_id") || tool.effect == Effect::ReadOnly,
            "openWorldHint": true
        }
    })
}

pub fn find(name: &str) -> Option<&'static ToolDef> {
    let short = name.strip_prefix(&format!("{NAMESPACE}_")).unwrap_or(name);
    TOOLS.iter().find(|t| t.name == short)
}

/// Largest manifest or script argument.
const MAX_TEXT_BYTES: usize = 1024 * 1024;
/// Largest other string, and largest element of an array or an object.
const MAX_ITEM_BYTES: usize = 65_536;
/// Most elements of an array or an object argument.
const MAX_ITEMS: usize = 256;

/// Validate arguments against the tool's strict schema. Agent arguments
/// are untrusted data (SEC-05).
pub fn validate(tool: &ToolDef, args: &Value) -> AppResult<()> {
    let Some(map) = args.as_object() else {
        return Err(AppError::usage("arguments must be a JSON object"));
    };
    for key in map.keys() {
        if !tool.params.iter().any(|p| p.0 == key) {
            return Err(AppError::usage(format!(
                "unknown argument {:?} for {}",
                sanitize(key),
                tool.name
            )));
        }
    }
    for (name, ty, required, _) in tool.params {
        match map.get(*name) {
            None | Some(Value::Null) if *required => {
                return Err(AppError::usage(format!(
                    "missing required argument {name:?} for {}",
                    tool.name
                )));
            }
            None | Some(Value::Null) => {}
            Some(v) => {
                let text = |v: &Value, max: usize| v.as_str().is_some_and(|s| s.len() <= max);
                let (ok, wanted) = match *ty {
                    "string" if matches!(*name, "script" | "manifest") => (
                        text(v, MAX_TEXT_BYTES),
                        "a string of at most 1 MiB".to_owned(),
                    ),
                    "string" => (text(v, MAX_ITEM_BYTES), "a string".to_owned()),
                    "boolean" => (v.is_boolean(), "a boolean".to_owned()),
                    "integer" => (v.as_u64().is_some(), "a non-negative integer".to_owned()),
                    "string_array" => (
                        v.as_array().is_some_and(|a| {
                            a.len() <= MAX_ITEMS && a.iter().all(|x| text(x, MAX_ITEM_BYTES))
                        }),
                        "an array of strings".to_owned(),
                    ),
                    "string_map" => (
                        v.as_object().is_some_and(|o| {
                            o.len() <= MAX_ITEMS && o.values().all(|x| text(x, MAX_ITEM_BYTES))
                        }),
                        "an object of strings".to_owned(),
                    ),
                    other => match other.strip_prefix("enum:") {
                        Some(values) => (
                            v.as_str()
                                .is_some_and(|s| values.split('|').any(|x| x == s)),
                            format!("one of {}", values.replace('|', ", ")),
                        ),
                        None => (false, other.to_owned()),
                    },
                };
                if !ok {
                    return Err(AppError::usage(format!(
                        "argument {name:?} of {} must be {wanted}",
                        tool.name
                    )));
                }
            }
        }
    }
    Ok(())
}

fn s<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn req<'a>(args: &'a Value, key: &str) -> AppResult<&'a str> {
    s(args, key).ok_or_else(|| AppError::usage(format!("missing argument {key:?}")))
}

fn b(args: &Value, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn u(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(Value::as_u64)
}

fn strings(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn string_map(args: &Value, key: &str) -> BTreeMap<String, String> {
    args.get(key)
        .and_then(Value::as_object)
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

fn out<T: Serialize>(value: T) -> AppResult<Value> {
    serde_json::to_value(value).map_err(|e| AppError::failure(e.to_string()))
}

fn hours(args: &Value, default: Option<&str>) -> AppResult<Decimal> {
    let raw = match (s(args, "hours"), default) {
        (Some(raw), _) | (None, Some(raw)) => raw,
        (None, None) => req(args, "hours")?,
    };
    Decimal::from_str(raw).map_err(|_| AppError::usage("hours must be a decimal number"))
}

fn manifest_text(args: &Value) -> AppResult<ManifestSource> {
    Ok(ManifestSource::Text {
        text: req(args, "manifest")?.to_owned(),
        format: match s(args, "format") {
            Some("json") => ManifestFormat::Json,
            _ => ManifestFormat::Toml,
        },
        // Over MCP there is no directory to read local files from.
        base_dir: None,
    })
}

fn guest_spec(args: &Value) -> GuestSpec {
    GuestSpec {
        argv: strings(args, "argv"),
        script: s(args, "script").map(str::to_owned),
        sudo: b(args, "sudo"),
        timeout_secs: u(args, "timeout_secs"),
        cwd: s(args, "cwd").map(str::to_owned),
        env: string_map(args, "env"),
        secret_env: string_map(args, "secret_env"),
    }
}

/// What the server holds besides the application: where script text is
/// stored, and the work it runs in the background.
#[derive(Clone, Default)]
pub struct Context {
    /// Directory for script text received by `instance_create`. Given by
    /// the composition root; without it script text is refused.
    pub script_dir: Option<PathBuf>,
    pub background: Background,
}

/// Run one tool. The returned value is structured, sanitized JSON.
pub async fn call(app: &App, name: &str, args: &Value) -> AppResult<Value> {
    call_in(&Context::default(), app, name, args).await
}

/// The same, with the server's context.
pub async fn call_in(ctx: &Context, app: &App, name: &str, args: &Value) -> AppResult<Value> {
    let tool =
        find(name).ok_or_else(|| AppError::usage(format!("unknown tool {:?}", sanitize(name))))?;
    validate(tool, args)?;
    if long_running(tool) && args.get("wait").and_then(Value::as_bool) == Some(false) {
        let request_id = req(args, "client_request_id")?.to_owned();
        scwc_application::operations::check_request_id(&request_id)?;
        let (ctx, app, args) = (ctx.clone(), app.clone(), args.clone());
        let background = ctx.background.clone();
        let task_app = app.clone();
        return background
            .start(&app, &request_id, async move {
                Box::pin(dispatch(&ctx, &task_app, tool, &args)).await
            })
            .await;
    }
    Box::pin(dispatch(ctx, app, tool, args)).await
}

/// The operation named by `operation`, or by `client_request_id`.
async fn operation_id(app: &App, args: &Value) -> AppResult<String> {
    match (s(args, "operation"), s(args, "client_request_id")) {
        (Some(id), None) => Ok(id.to_owned()),
        (None, Some(request)) => app
            .operation_by_request(request)
            .await?
            .map(|record| record.id.to_string())
            .ok_or_else(|| {
                AppError::usage(format!(
                    "no operation was recorded for client_request_id {:?}",
                    sanitize(request)
                ))
            }),
        _ => Err(AppError::usage(
            "give exactly one of operation and client_request_id",
        )),
    }
}

/// Each family is its own boxed future, so that no single future holds
/// every workflow of the facade.
async fn dispatch(ctx: &Context, app: &App, tool: &ToolDef, args: &Value) -> AppResult<Value> {
    let name = tool.name;
    if name.starts_with("service_") {
        Box::pin(service_tools(app, name, args)).await
    } else if name.starts_with("anbox_") {
        Box::pin(anbox_tools(app, name, args)).await
    } else if name.starts_with("inference_") {
        Box::pin(inference_tools(app, name, args)).await
    } else if name.starts_with("catalog_") || name.starts_with("artifact_") {
        Box::pin(catalog_tools(app, name, args)).await
    } else if matches!(
        name,
        "resource_discover"
            | "resource_manage"
            | "budget_status"
            | "budget_configure"
            | "cost_forecast"
            | "usage_optimize"
            | "instance_create"
    ) {
        Box::pin(control_tools(ctx, app, name, args)).await
    } else {
        Box::pin(environment_tools(app, name, args)).await
    }
}

fn anbox_overrides(args: &Value) -> crate::anbox_io::AnboxOverrides {
    crate::anbox_io::AnboxOverrides {
        config: None,
        zones: strings(args, "zones"),
        instance_types: strings(args, "instance_types"),
        ssh_key: None,
    }
}

fn anbox_named(args: &Value) -> AppResult<()> {
    match req(args, "appliance")? {
        scwc_application::anbox::ARTIFACT => Ok(()),
        other => Err(AppError::usage(format!(
            "there is one Anbox appliance, {:?}; {:?} is not it",
            scwc_application::anbox::ARTIFACT,
            sanitize(other)
        ))),
    }
}

/// The on-demand Android test environment.
async fn anbox_tools(app: &App, name: &str, args: &Value) -> AppResult<Value> {
    use scwc_application::app_anbox::{AnboxPrepareOptions, AnboxRunOptions};
    match name {
        "anbox_status" => {
            if b(args, "plan") {
                let (profile, settings) = crate::anbox_io::load(&anbox_overrides(args))?;
                out(app.anbox_plan(&profile, &settings).await?)
            } else if b(args, "profile") {
                let (profile, _) = crate::anbox_io::parse_config("", "defaults")?;
                out(profile)
            } else {
                out(app.anbox_status().await?)
            }
        }
        "anbox_prepare" => {
            anbox_named(args)?;
            let (profile, settings) = crate::anbox_io::load(&anbox_overrides(args))?;
            out(app
                .anbox_prepare(
                    &profile,
                    &settings,
                    AnboxPrepareOptions {
                        keep_runtime: b(args, "keep_runtime"),
                        skip_restore_validation: false,
                    },
                    req(args, "client_request_id")?,
                )
                .await?)
        }
        "anbox_run" => {
            let paths = strings(args, "apk");
            let inputs = paths
                .iter()
                .map(|p| crate::anbox_io::apk_input(std::path::Path::new(p)))
                .collect::<AppResult<Vec<_>>>()?;
            let (profile, settings) = crate::anbox_io::load(&anbox_overrides(args))?;
            out(app
                .anbox_run(
                    &inputs,
                    AnboxRunOptions {
                        keep_state: b(args, "keep_state"),
                    },
                    &profile,
                    &settings,
                    req(args, "client_request_id")?,
                )
                .await?)
        }
        "anbox_session" => match req(args, "action")? {
            "link" => out(app.anbox_open().await?),
            "logs" => out(app.anbox_logs(s(args, "package")).await?),
            "adb" => out(app.anbox_adb(&strings(args, "adb_args")).await?),
            "screenshot" => {
                let file = std::path::absolute(s(args, "output").unwrap_or("anbox-screenshot.png"))
                    .map_err(|e| AppError::usage(format!("output: {e}")))?;
                let bytes = app.anbox_screenshot(&file).await?;
                Ok(json!({"file": file.display().to_string(), "bytes": bytes}))
            }
            other => Err(AppError::usage(format!(
                "action is link, logs, screenshot or adb, not {:?}",
                sanitize(other)
            ))),
        },
        "anbox_destroy" => {
            anbox_named(args)?;
            out(app
                .anbox_destroy(b(args, "delete_artifact"), req(args, "client_request_id")?)
                .await?)
        }
        other => Err(no_handler(other)),
    }
}

/// The manifest of a call: `manifest_toml`, or one made from `snap`.
fn inference_manifest(app: &App, args: &Value) -> AppResult<InferenceManifest> {
    match (s(args, "snap"), s(args, "manifest_toml")) {
        (snap, Some(text)) => {
            let manifest: InferenceManifest = toml::from_str(text)
                .map_err(|e| AppError::usage(format!("manifest: {}", e.message())))?;
            match snap {
                Some(snap) if snap != manifest.inference.snap => Err(AppError::usage(format!(
                    "snap is {snap:?} but the manifest is for snap {:?}",
                    manifest.inference.snap
                ))),
                _ => Ok(manifest),
            }
        }
        (Some(snap), None) => shared::snap_manifest(
            app,
            &shared::SnapSpec {
                snap: snap.to_owned(),
                name: s(args, "name").map(str::to_owned),
                zone: s(args, "zone").map(str::to_owned),
                ssh_key: s(args, "ssh_key").map(std::path::PathBuf::from),
                instance_types: args
                    .get("instance_types")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default(),
                channel: s(args, "channel").map(str::to_owned),
                cpu: b(args, "cpu"),
                allow_plain_http: b(args, "allow_plain_http"),
            },
        ),
        (None, None) => Err(AppError::usage(
            "give snap (the name of an inference snap) or manifest_toml",
        )),
    }
}

/// The inference appliance builder.
async fn inference_tools(app: &App, name: &str, args: &Value) -> AppResult<Value> {
    match name {
        "inference_snap_status" => {
            let plan = s(args, "snap").is_some() || s(args, "manifest_toml").is_some();
            match (s(args, "appliance"), plan, b(args, "known_snaps")) {
                (Some(reference), false, false) if b(args, "show_api_key") => {
                    out(app.inference_access(reference).await?)
                }
                (Some(reference), false, false) if s(args, "estimate").is_some() => out(app
                    .inference_estimate(
                        s(args, "estimate").unwrap_or_default(),
                        reference,
                        s(args, "hardware"),
                    )
                    .await?),
                (Some(reference), false, false) => out(app.inference_show(reference).await?),
                (None, true, false) => {
                    out(app.inference_plan(&inference_manifest(app, args)?).await?)
                }
                (None, false, true) => Ok(Value::Array(
                    scwc_application::inference_snaps::SNAPS
                        .iter()
                        .map(|s| {
                            serde_json::json!({
                                "snap": s.name,
                                "title": s.title,
                                "api_port": s.api_port,
                                "reserved_port": s.reserved_port,
                                "appliance_supported": s.chat,
                            })
                        })
                        .collect(),
                )),
                (None, false, false) => out(app.inference_list().await?),
                _ => Err(AppError::usage(
                    "give at most one of appliance, a plan (snap or manifest_toml) and known_snaps",
                )),
            }
        }
        "inference_snap_build" => out(app
            .inference_build(
                &inference_manifest(app, args)?,
                InferenceBuildOptions {
                    no_capture: b(args, "no_capture"),
                    skip_restore_validation: b(args, "skip_restore_validation"),
                },
                req(args, "client_request_id")?,
            )
            .await?),
        "inference_snap_validate" => out(app
            .inference_validate(
                req(args, "appliance")?,
                s(args, "deployment"),
                b(args, "reboot"),
                req(args, "client_request_id")?,
            )
            .await?),
        "inference_snap_capture" => out(app
            .inference_capture(
                req(args, "appliance")?,
                b(args, "skip_restore_validation"),
                req(args, "client_request_id")?,
            )
            .await?),
        "inference_snap_deploy" => out(app
            .inference_deploy_instance(
                req(args, "artifact")?,
                s(args, "instance"),
                &args
                    .get("instance_types")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect::<Vec<String>>()
                    })
                    .unwrap_or_default(),
                b(args, "allow_unvalidated"),
                req(args, "client_request_id")?,
            )
            .await?),
        "inference_snap_destroy" => {
            let (appliance, request) = (req(args, "appliance")?, req(args, "client_request_id")?);
            let destroyed = app.inference_destroy(appliance, request).await?;
            if b(args, "delete_snapshot") {
                let removed = app
                    .inference_remove(appliance, true, &format!("{request}.remove"))
                    .await?;
                Ok(serde_json::json!({"destroyed": out(destroyed)?, "removed": out(removed)?}))
            } else {
                out(destroyed)
            }
        }
        other => Err(no_handler(other)),
    }
}

fn no_handler(name: &str) -> AppError {
    AppError::usage(format!("tool {name} has no handler"))
}

/// The tools of the first build (MCP-02, MCP-03).
async fn environment_tools(app: &App, name: &str, args: &Value) -> AppResult<Value> {
    let profile = s(args, "profile");
    match name {
        "discover_capabilities" => out(app.discover(profile).await?),
        "validate_connection" => out(app.validate_connection(profile).await?),
        "list_environments" => out(app.list_environments().await?),
        "get_environment" => out(app.get_environment(req(args, "environment")?).await?),
        "list_resources" => out(app.list_resources(profile).await?),
        "get_deployment" => out(app.get_deployment(req(args, "deployment")?).await?),
        "get_operation_status" => out(app
            .operation_status(&operation_id(app, args).await?)
            .await?),
        "get_consumption" => out(app.costs(profile, s(args, "period")).await?),
        "estimate_deployment_cost" => out(app
            .estimate_cost(req(args, "environment")?, hours(args, None)?)
            .await?),
        "find_idle_resources" => out(app.find_idle(profile).await?),
        "find_orphaned_resources" => out(app.find_orphans(profile).await?),
        "register_environment" => {
            let manifest: EnvironmentManifest = toml::from_str(req(args, "manifest_toml")?)
                .map_err(|e| AppError::usage(format!("manifest: {}", e.message())))?;
            out(app
                .register_environment(&manifest, req(args, "client_request_id")?)
                .await?)
        }
        "build_environment" => {
            let capture = b(args, "capture").then(CaptureOptions::default);
            out(app
                .build(
                    req(args, "environment")?,
                    None,
                    capture,
                    req(args, "client_request_id")?,
                )
                .await?)
        }
        "capture_environment" => out(app
            .capture(
                None,
                Some(req(args, "deployment")?),
                CaptureOptions {
                    application: s(args, "application").map(str::to_owned),
                    application_version: s(args, "application_version").map(str::to_owned),
                    unprotected: false,
                    snapshot_name: None,
                },
                req(args, "client_request_id")?,
            )
            .await?),
        "restore_volume" => out(app
            .restore_volume(
                profile,
                req(args, "artifact")?,
                req(args, "client_request_id")?,
            )
            .await?),
        "deploy_environment" => {
            let environment = req(args, "environment")?;
            if b(args, "plan_only") {
                out(app.plan_deployment(environment, None).await?)
            } else {
                out(app
                    .deploy(environment, None, req(args, "client_request_id")?)
                    .await?)
            }
        }
        "install_application" => out(app
            .install_application(
                None,
                Some(req(args, "deployment")?),
                req(args, "client_request_id")?,
            )
            .await?),
        "destroy_environment_runtime" => out(app
            .destroy(
                None,
                Some(req(args, "deployment")?),
                req(args, "client_request_id")?,
            )
            .await?),
        "cleanup_failed_deployments" => {
            let report = app
                .cleanup(profile, b(args, "dry_run"), req(args, "client_request_id")?)
                .await?;
            // Unresolved cleanup is an error for the caller, with the report.
            match App::reconcile_error(&report.result) {
                Some(e) if !b(args, "dry_run") => Err(e),
                _ => out(report),
            }
        }
        "plan_optimization" => out(app.plan_optimization(profile).await?),
        "apply_optimization" => out(app
            .apply_optimization(
                profile,
                req(args, "plan")?,
                b(args, "authorize"),
                req(args, "client_request_id")?,
            )
            .await?),
        "cancel_operation" => out(app
            .cancel_operation(&operation_id(app, args).await?)
            .await?),
        other => Err(no_handler(other)),
    }
}

/// Design v2: upstream resources, budgets, optimization, direct instance.
async fn control_tools(ctx: &Context, app: &App, name: &str, args: &Value) -> AppResult<Value> {
    let profile = s(args, "profile");
    match name {
        "resource_discover" => match (s(args, "tool"), s(args, "kind")) {
            (Some(_), Some(_)) => Err(AppError::usage("give tool or kind, not both")),
            (Some(tool), None) => out(app.resource_describe(profile, tool).await?),
            (None, Some(kind)) => app.resource_list(profile, kind).await,
            (None, None) => {
                let mut catalog = app.resource_discover(profile).await?;
                if let Some(namespace) = s(args, "namespace") {
                    catalog.namespaces.retain(|n| n.name == namespace);
                }
                out(catalog)
            }
        },
        "resource_manage" => out(app
            .resource_manage(
                profile,
                ManageRequest {
                    tool: req(args, "tool")?.to_owned(),
                    arguments: string_map(args, "arguments"),
                    confirm_foreign: b(args, "confirm_foreign"),
                    dry_run: b(args, "dry_run"),
                    actor: app.actor().to_owned(),
                },
                req(args, "client_request_id")?,
            )
            .await?),
        "budget_status" => {
            let since = u(args, "since_hours").map(|h| {
                let secs = i64::try_from(h.saturating_mul(3600)).unwrap_or(i64::MAX);
                Timestamp(app.ports.clock.now().seconds().saturating_sub(secs))
            });
            // The status already says whether the supervisor runs; the
            // notifications it wrote are added next to it.
            let mut status = out(app.budget_status().await?)?;
            let notifications = out(app.notifications(since).await?)?;
            if let Some(map) = status.as_object_mut() {
                map.insert("notifications".to_owned(), notifications);
            }
            Ok(status)
        }
        "budget_configure" => {
            let request_id = req(args, "client_request_id")?;
            match req(args, "action")? {
                "set" => out(app.budget_set(&manifest_text(args)?, request_id).await?),
                _ => out(app.budget_remove(req(args, "scope")?, request_id).await?),
            }
        }
        "cost_forecast" => out(app.cost_forecast(s(args, "scope")).await?),
        "usage_optimize" => match req(args, "action")? {
            "plan" => out(app.plan_optimization(profile).await?),
            _ => out(app
                .apply_optimization(
                    profile,
                    req(args, "plan")?,
                    b(args, "confirm"),
                    req(args, "client_request_id")?,
                )
                .await?),
        },

        // --- design v2: direct instance ---
        "instance_create" => {
            let instance = req(args, "name")?;
            let script = match (s(args, "script"), &ctx.script_dir) {
                (None, _) => None,
                (Some(text), Some(dir)) => Some(shared::store_script(dir, instance, text).await?),
                (Some(_), None) => {
                    return Err(AppError::unsupported(
                        "this server was started without a directory for script text; create the instance without script and use service_execute, or use the CLI",
                    ));
                }
            };
            shared::instance_create(
                app,
                profile,
                &InstanceSpec {
                    name: instance.to_owned(),
                    types: strings(args, "types"),
                    image: s(args, "image").map(str::to_owned),
                    snapshot: s(args, "snapshot").map(str::to_owned),
                    zone: s(args, "zone").map(str::to_owned),
                    ssh_user: s(args, "ssh_user").unwrap_or("root").to_owned(),
                    ssh_key: s(args, "ssh_key_path").map(PathBuf::from),
                    script,
                    validate: None,
                },
                req(args, "client_request_id")?,
            )
            .await
        }
        other => Err(no_handler(other)),
    }
}

/// Design v2: catalog and artifacts.
async fn catalog_tools(app: &App, name: &str, args: &Value) -> AppResult<Value> {
    let agent = shared::agent(app);
    match name {
        "catalog_search" => {
            let kind = s(args, "kind").map(shared::entity_kind).transpose()?;
            out(app
                .catalog_search(s(args, "query").unwrap_or(""), kind, &strings(args, "tags"))
                .await?)
        }
        "catalog_get" => out(app
            .catalog_get(
                shared::entity_kind(req(args, "kind")?)?,
                req(args, "reference")?,
            )
            .await?),
        "catalog_register" => out(app
            .catalog_register(
                &manifest_text(args)?,
                agent,
                req(args, "client_request_id")?,
            )
            .await?),
        "catalog_remove" => out(app
            .catalog_remove(
                shared::entity_kind(req(args, "kind")?)?,
                req(args, "reference")?,
                agent,
                req(args, "client_request_id")?,
            )
            .await?),

        "artifact_build" => out(app
            .artifact_build(
                req(args, "service")?,
                ArtifactBuildOptions {
                    agent: agent.map(str::to_owned),
                    keep_runtime: b(args, "keep_runtime"),
                    unprotected: b(args, "unprotected"),
                },
                req(args, "client_request_id")?,
            )
            .await?),
        "artifact_capture" => out(app
            .artifact_capture(
                req(args, "instance")?,
                ArtifactCaptureOptions {
                    agent: agent.map(str::to_owned),
                    unprotected: b(args, "unprotected"),
                },
                req(args, "client_request_id")?,
            )
            .await?),
        other => Err(no_handler(other)),
    }
}

/// Design v2: service lifecycle and guest use.
async fn service_tools(app: &App, name: &str, args: &Value) -> AppResult<Value> {
    let agent = shared::agent(app);
    match name {
        "service_estimate" => out(app
            .service_estimate(req(args, "service")?, hours(args, Some("1"))?, agent)
            .await?),
        "service_deploy" => out(app
            .service_deploy(
                req(args, "service")?,
                DeployServiceOptions {
                    agent: agent.map(str::to_owned),
                    lease_secs: u(args, "lease_secs"),
                    reuse: args.get("reuse").and_then(Value::as_bool),
                },
                req(args, "client_request_id")?,
            )
            .await?),
        "service_execute" => Box::pin(service_execute(app, args)).await,
        "service_status" => match s(args, "instance") {
            Some(instance) => out(app.service_status(instance, b(args, "touch")).await?),
            None => {
                let state = s(args, "state")
                    .map(|raw| {
                        ServiceState::parse(raw)
                            .ok_or_else(|| AppError::usage("unknown service state"))
                    })
                    .transpose()?;
                out(app
                    .service_list(&InstanceFilter {
                        service: s(args, "service").map(str::to_owned),
                        agent: None,
                        state,
                        include_destroyed: b(args, "all"),
                    })
                    .await?)
            }
        },
        "service_logs" => out(app
            .service_job_logs(
                req(args, "instance")?,
                req(args, "job")?,
                u(args, "offset"),
                u(args, "max_bytes").unwrap_or(MAX_LOG_CHUNK_BYTES),
            )
            .await?),
        "service_transfer" => {
            let instance = req(args, "instance")?;
            let local = Path::new(req(args, "local_path")?);
            let remote = req(args, "remote_path")?;
            match req(args, "direction")? {
                "upload" => out(app
                    .service_upload(
                        instance,
                        local,
                        remote,
                        shared::file_mode(s(args, "mode").unwrap_or("0644"))?,
                        b(args, "sudo"),
                        None,
                        req(args, "client_request_id")?,
                    )
                    .await?),
                _ => out(app
                    .service_download(instance, remote, local, b(args, "sudo"), None)
                    .await?),
            }
        }
        "service_suspend" => out(app
            .service_suspend(
                req(args, "instance")?,
                s(args, "reason").unwrap_or("requested"),
                agent,
                req(args, "client_request_id")?,
            )
            .await?),
        "service_resume" => out(app
            .service_resume(
                req(args, "instance")?,
                agent,
                req(args, "client_request_id")?,
            )
            .await?),
        "service_destroy" => out(app
            .service_destroy(
                req(args, "instance")?,
                DestroyOptions {
                    delete_retained: b(args, "delete_retained"),
                },
                agent,
                req(args, "client_request_id")?,
            )
            .await?),

        other => Err(no_handler(other)),
    }
}

/// `service_execute`: a synchronous run, or job control, by `mode`.
async fn service_execute(app: &App, args: &Value) -> AppResult<Value> {
    let instance = req(args, "instance")?;
    let mode = s(args, "mode").unwrap_or("run");
    let request_id = || {
        s(args, "client_request_id")
            .ok_or_else(|| AppError::usage(format!("mode {mode} needs client_request_id")))
    };
    let job = || s(args, "job").ok_or_else(|| AppError::usage(format!("mode {mode} needs job")));
    match mode {
        "run" => {
            let request = shared::run_request(app, &guest_spec(args)).await?;
            out(app.service_execute(instance, &request).await?)
        }
        "job_start" => {
            let request_id = request_id()?;
            let name = s(args, "job_name")
                .ok_or_else(|| AppError::usage("mode job_start needs job_name"))?;
            let request =
                shared::job_request(app, name, b(args, "persistent"), &guest_spec(args)).await?;
            out(app
                .service_job_start(instance, &request, request_id)
                .await?)
        }
        "job_status" => out(app.service_job_status(instance, job()?).await?),
        "job_cancel" => out(app
            .service_job_cancel(instance, job()?, request_id()?)
            .await?),
        "job_list" => out(app.service_job_list(instance).await?),
        _ => out(app
            .service_job_remove(instance, job()?, request_id()?)
            .await?),
    }
}

/// Stable read-only resource URIs (MCP-04).
pub const RESOURCES: &[(&str, &str, &str)] = &[
    (
        "scaleway-client://catalog/environments",
        "environments",
        "Registered environment definitions",
    ),
    (
        "scaleway-client://catalog/artifacts",
        "artifacts",
        "Registered artifacts with protection and lineage",
    ),
    (
        "scaleway-client://policy/cost",
        "cost-policy",
        "Default cost policy and timeouts",
    ),
    (
        "scaleway-client://policy/errors",
        "error-kinds",
        "Stable error kinds and exit codes",
    ),
];

pub async fn read_resource(app: &App, uri: &str) -> AppResult<Value> {
    match uri {
        "scaleway-client://catalog/environments" => out(app.list_environments().await?),
        "scaleway-client://catalog/artifacts" => out(app.list_artifacts().await?),
        "scaleway-client://policy/cost" => Ok(json!({
            "default_cost": app.config.default_cost,
            "timeouts": app.config.timeouts,
            "note": "budget limits are local checks, not a provider billing cap"
        })),
        "scaleway-client://policy/errors" => Ok(Value::Array(
            scwc_application::error::ErrorKind::ALL
                .iter()
                .map(|k| json!({"kind": k.code(), "exit_code": k.exit_code()}))
                .collect(),
        )),
        _ => Err(AppError::usage("unknown resource URI")),
    }
}
