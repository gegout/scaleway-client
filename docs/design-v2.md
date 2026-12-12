# Design contract, version 2: catalog, services, budgets, guest execution

This document is the shared contract for the second build. It adds to
`docs/SPEC.md`; where they disagree on the points listed under "Changes to
the spec", this document wins. Everything else in `AGENTS.md` still holds.

Goal: any local agent can discover a service in a catalog, estimate it,
deploy it, use it, suspend, resume and destroy it, inside enforced budgets,
through the CLI or the local MCP server, without knowing the infrastructure.

## 1. Layering (unchanged)

Domain ← application (use cases, ports) ← adapters ← composition root. The
CLI and the MCP server call the same `App` methods. No policy in delivery
code. New code follows the same lints (no `unwrap`/`expect`/`panic` outside
tests, no shell strings built from untrusted input on the local side,
secrets by reference).

## 2. Changes to the spec

| Spec rule | Version 2 |
|---|---|
| INV-7 "no cross-zone fallback" | Zone fallback is allowed only when a service lists zones explicitly and boots from an image label. A snapshot or volume base is zonal and is never substituted. |
| MCP-02/03 fixed tool list, no command forwarding | The local MCP server gains the tools in section 8. Guest command execution is allowed only on deployments this client owns. Upstream delegation is allowed only through the policy gate in section 7. |
| FIN-06 "no implicit daemon" | Still true: the supervisor is an explicit process (`supervisor run`), optionally installed as a systemd user unit by the owner's command. |
| Idle detection "unknown" | Idle means: no recorded client activity for `idle_timeout_secs`, and, when the application defines an idle probe, the probe agrees. Without both it is still "unknown". |

## 3. Storage

SQLite, same database. Migration `0002` is added; `0001` is not edited.
Existing data must open unchanged.

Entities are JSON documents in the existing `documents` table
(`put_document`, `get_document`, `list_documents`, plus a new
`delete_document`). Kinds and keys:

| Kind | Key | Content |
|---|---|---|
| `catalog.hardware` | `<name>@<version>` | `HardwareProfile` |
| `catalog.application` | `<name>@<version>` | `ApplicationDef` |
| `catalog.service` | `<name>@<version>` | `ServiceDef` |
| `service.instance` | instance UUID | `ServiceInstance` |
| `budget.policy` | scope string | `BudgetPolicy` |
| `budget.reservation` | reservation UUID | `Reservation` |
| `guest.job` | job UUID | `GuestJob` |
| `notification` | zero-padded timestamp + UUID | `Notification` |

Artifacts stay in the `artifacts` table (they already have provenance and
protection). The catalog exposes them as the fourth entity type.

Migration `0002` adds one append-only table:

```sql
CREATE TABLE audit (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    at        INTEGER NOT NULL,
    actor     TEXT NOT NULL,      -- agent name or "cli"
    action    TEXT NOT NULL,      -- e.g. "service.deploy", "budget.decision"
    subject   TEXT NOT NULL,      -- stable identifier
    decision  TEXT NOT NULL,      -- "allowed" | "warned" | "throttled" | "rejected" | "done" | "failed"
    detail    TEXT NOT NULL       -- JSON, sanitized, no secrets
);
```

Port additions on `CatalogRepository`: `delete_document(kind, key) -> bool`,
`append_audit(&AuditEntry)`, `list_audit(limit, action_prefix)`.

## 4. Catalog

Manifests are TOML (JSON accepted on import), one entity per file:

```toml
schema = "scaleway-client/v1"
kind = "hardware" | "application" | "service" | "budget"
name = "nemotron-chat"          # [a-z0-9][a-z0-9-]{0,62}
version = "1.0.0"               # dotted numbers; ordering is numeric
description = "..."
tags = ["gpu", "inference"]
```

A stored `name@version` is immutable. Registering identical content is a
no-op; different content under the same version is a conflict. Unversioned
references (`name`) resolve to the highest version.

### 4.1 Hardware profile

```toml
kind = "hardware"
[requirements]              # informational and used for search and checks
min_vcpus = 8
min_memory_gb = 48
min_gpus = 1
gpu_model = "L4"            # optional
min_disk_gb = 50
[[candidates]]              # ordered fallback
type = "L4-1-24G"
zone = "fr-par-2"           # optional; default is the profile zone
note = ""
[max_hourly_price]          # optional hard ceiling for any candidate
amount = "1.50"
currency = "EUR"
```

### 4.2 Application

Declarative. No Rust code per application.

```toml
kind = "application"
[install]
recipe = { name = "inference-snap", version = "1", params = { snap = "gemma3" } }  # optional built-in recipe
packages = ["nginx"]                       # apt-get install -y
snaps = [{ name = "hello", channel = "latest/stable", classic = false }]
[[install.files]]
source = "./app.conf"                      # local path, relative to the manifest
dest = "/etc/app/app.conf"
mode = "0644"
[[install.containers]]
name = "web"
image = "docker.io/library/nginx:1.27"
ports = ["8080:80"]
env = { KEY = "value" }
args = []
gpus = false
restart = "unless-stopped"
[[install.steps]]
name = "configure"
run = "set -e\necho configured > /opt/marker"   # inline script, or: script = "./configure.sh"
sudo = true
timeout_secs = 600
[env]                                      # exported to every step and to start
MODE = "production"
[secret_env]                               # references only; resolved at run time
API_TOKEN = "file:app_token"
[start]
run = "systemctl start app"
[stop]
run = "systemctl stop app"
[[health]]
name = "http"
kind = "http"                              # "command" | "http" | "tcp"
port = 8080
path = "/healthz"
expect_status = 200
retries = 30
interval_secs = 5
[[endpoints]]
name = "api"
scheme = "http"
port = 8080
base_path = "/"
protocol = "http"                          # "openai" marks a chat-capable endpoint
[idle]
probe = "test \"$(nvidia-smi --query-gpu=utilization.gpu --format=csv,noheader,nounits | sort -n | tail -1)\" -lt 5"
[capture]
supported = true
prepare = "sync"
```

Order of installation: recipe, packages, snaps, files, containers, steps,
start, health. Every step is safe to repeat. Containers use Docker: the
engine installs `docker.io` with apt when `docker` is missing.

Scripts and applications are untrusted workloads: they run only on the
guest, their output is bounded, sanitized and treated as data, and secret
values travel on stdin or in a 0600 env file on the guest, never on a
command line and never in logs, state or tool output.

### 4.3 Service

```toml
kind = "service"
hardware = "gpu-l4"                         # catalog reference, or inline [[candidates]]
application = "nemotron"                    # optional catalog reference
profile = "default"
[base]
image = "ubuntu_resolute"                   # Ubuntu 26.04, the default when [base] is omitted; or snapshot = "<id>", or artifact = "<artifact id>"
disk_gb = 80                                # optional root volume size, image base only
[ssh]
user = "root"
key_ref = "/home/me/.ssh/id_ed25519"
[policy]
max_runtime_secs = 28800
idle_timeout_secs = 1800
lease_secs = 14400                          # default lease of an instance
suspend_mode = "stop"                       # "stop" keeps server, volume, IP; "release" snapshots then deletes the runtime
reuse = true                                # reuse a compatible Ready instance
max_instances = 1
[budget]
max_hourly_price = { amount = "1.50", currency = "EUR" }
max_cost_per_deployment = { amount = "10.00", currency = "EUR" }
[chat]                                      # optional, for openai endpoints
model = "nemotron-3-nano"
api_key_ref = "file:nemotron_api_key"
allow_plain_http = true
```

A service deploys through the existing lifecycle: it is compiled to an
`EnvironmentRevision` named `svc-<service name>` (one per zone tried), so
ownership markers, journal, central cleanup and reconciliation are reused
unchanged.

## 5. Service lifecycle

`discover → estimate → provision → initialize → validate → consume → suspend → resume → destroy`

`ServiceInstance` states: `provisioning`, `initializing`, `ready`,
`suspending`, `suspended`, `resuming`, `destroying`, `destroyed`, `failed`.

- **estimate**: per candidate: availability, hourly rate and provenance,
  storage estimate, cost for the requested hours, budget decision. Read only.
- **deploy**: budget gate, optional reuse, reservation, lifecycle deploy
  with hardware then zone fallback, application install, health checks,
  endpoint discovery. Failure compensates through central cleanup.
- **execute / logs / upload / download / tunnel**: section 6.
- **suspend** (`stop`): stop the server. Volume and IP stay and still bill;
  that residual cost is shown. (`release`): capture a snapshot, register it
  as the instance's retained artifact, destroy the runtime. Only the
  snapshot bills.
- **resume**: `stop` mode starts the server and re-runs health checks.
  `release` mode deploys from the retained snapshot.
- **destroy**: destroy the runtime. A retained snapshot is deleted only
  with an explicit flag; persistent data is never deleted silently.
- **leases**: an instance has `lease_expires_at`. `service renew` extends
  it. The supervisor suspends (never destroys) an expired instance.
- **concurrency**: one lease lock per service name; `max_instances` and the
  budget concurrency limits are checked under it.

Every use updates `last_used_at` on the instance (execute, logs, status
with `--touch`, chat, tunnel).

## 6. Guest execution

All of it runs over the verified SSH connection of an owned deployment.

- `upload(local, remote, mode)` and `download(remote, local)`: bounded size.
- Synchronous `run`: argv or script on stdin, timeout, exit code, bounded
  output.
- Asynchronous jobs: a job directory `/var/lib/scaleway-client/jobs/<id>/`
  on the guest holds `script`, `env` (0600), `log`, `pid`, `exit`. Started
  detached (`setsid nohup`), survives the SSH session. `status` reads
  `pid`/`exit`; `logs` returns a bounded tail from an offset; `cancel`
  sends TERM then KILL to the process group. `GuestJob` records are also
  kept locally. `persistent = true` jobs are installed as a systemd unit
  `scwc-job-<id>.service` instead, so they survive a reboot.
- Tunnel: a local `ssh -N -L <local>:<host>:<remote>` child process, host
  key verified the same way. It lives as long as the foreground command.

## 7. Budgets and the supervisor

`BudgetPolicy`:

```toml
kind = "budget"
name = "project-default"
scope = "project"       # "account" | "project" | "agent:<name>" | "service:<name>" | "deployment:<id>"
[[limits]]
window = "day"          # "hour" | "day" | "week" | "month" | "deployment"
amount = "5.00"
currency = "EUR"
max_instances = 2
max_gpus = 1
allowed_hardware = []
[max_hourly_price]
amount = "1.50"
currency = "EUR"
[thresholds]            # fraction of a limit
warn = 0.7
throttle = 0.9
hard_stop = 1.0
[actions]
throttle = ["notify", "reject_new", "cheaper_hardware", "reduce_concurrency", "suspend_idle"]
hard_stop = ["notify", "reject_new", "suspend_idle", "stop_running"]   # "release_runtime" only when listed here
reserve_hours = 1
```

Usage per scope and window has three separate figures, never merged:
**reported** (provider billing, delayed, project or organization level
only), **estimated** (local: rate × running time, plus storage and IP
estimates when rates are known; otherwise flagged incomplete), **projected**
(estimated plus current burn rate to the end of the window). Decisions use
`max(reported, estimated) + open reservations + the request`.

`authorize(request)` is called before every cost-generating operation:
service deploy and resume, environment deploy and build, capture, volume
restore, `instance create`, and every delegated upstream mutation whose verb
can create billable resources. Unknown price with a hard limit in scope
rejects (fail closed), as `CostPolicy` already does.

Decision: `allowed`, `warned`, `throttled { actions }`, `rejected { reason }`.
Every decision is written to `audit`.

The **supervisor** (`scaleway-client supervisor run [--interval N]`, or
`supervisor once`) is a separate long-lived process, independent of agent
sessions. Each tick, under a global lease: reconcile, recompute usage,
evaluate every policy, then apply actions in order: notify (a
`notification` document; agents read them with `budget_status`), mark
scopes that reject new deployments, suspend idle services, suspend expired
leases, stop running instances at hard stop, release runtimes only where
the policy lists `release_runtime`. It never deletes snapshots, volumes
kept by policy, or foreign resources. `supervisor install` writes a systemd
user unit; nothing is installed implicitly.

Limits of what can be promised (also in the docs and tool output): billing
is delayed; storage, IP and egress keep billing while compute is stopped;
enforcement works only while the supervisor runs; Scaleway has no hard
spending cap, so a budget is a control loop, not a guarantee.

## 8. Upstream delegation and resource management

Port `UpstreamGateway`: `list_tools(scope)`, `describe_tool(scope, name)`,
`call(scope, name, arguments, class)`.

`resource discover` lists resource kinds with their upstream tools, by
discovery. `resource manage` runs a verb on a resource:

- Verb class from the tool name's verb and the discovered schema: `read`
  (`get`, `list`), `create`, `update`, `delete`, `action` (start, stop,
  reboot, attach, detach...). Unknown verbs are treated as `delete`-level.
- `read` goes through the read-only session.
- `create`, `update`, `action`: allowed by default policy for the
  namespaces in `[policy.upstream] allowed_namespaces` (default: `instance`,
  `block`, `vpc`, `ipam`, `iam ssh-key` only), budget gate first when the
  verb is `create` or a start-like action. Arguments are validated against
  the discovered schema before the call.
- `delete`, or any mutation of a resource this client does not own:
  requires `confirm_foreign = true` / `--yes-foreign` and is audited.
  Protected artifacts are never deleted this way.
- Every delegated mutation is written to `audit`. Results are sanitized.

Native typed commands cover: servers (create through services or
`instance create`, start, stop, reboot, delete), volumes, snapshots, images
(list), IPs, security groups, private networks and SSH keys; anything else
goes through delegation.

## 9. Interfaces

CLI groups (existing commands stay): `resource`, `catalog`, `service`,
`budget`, `supervisor`, `agent`, plus `--agent <name>` (or
`SCALEWAY_CLIENT_AGENT`) to attribute usage.

Local MCP tools added (prefix `scaleway_client_`; existing tools stay):

| Tool | Effect |
|---|---|
| `resource_discover` | read |
| `resource_manage` | billable / destructive, by verb |
| `catalog_search` | read |
| `catalog_get` | read |
| `catalog_register` | local write |
| `catalog_remove` | local write |
| `artifact_build` | billable |
| `artifact_capture` | billable |
| `service_estimate` | read |
| `service_deploy` | billable |
| `service_execute` | guest write |
| `service_status` | read |
| `service_logs` | read |
| `service_transfer` | guest write (upload, download) |
| `service_suspend` | changes runtime |
| `service_resume` | billable |
| `service_destroy` | destructive |
| `budget_status` | read |
| `budget_configure` | local write |
| `cost_forecast` | read |
| `usage_optimize` | read (plan) / destructive (apply) |
| `instance_create` | billable |

Long-running tools return an operation ID at once when called with
`wait = false`; `get_operation_status` and `cancel_operation` already exist.
Errors keep the structured form: `kind`, `class`, `message`, `recovery`.

## 10. Agent integration

`scaleway-client agent install --agent <claude|codex|opencode|antigravity|generic>`
registers the local MCP server in that agent's configuration and copies the
skills. It is idempotent, keeps every unrelated setting, writes a backup of
any file it changes, and has `--dry-run`. `agent status` reports what is
installed. Configuration formats are taken from each agent's documentation,
not guessed; an unverified format is refused with a message that names
`--config-path`/`--skills-dir`.

## 11. Deviations recorded during implementation

Sections 1 to 10 are the contract as it was written before the build and
are left unchanged. This table lists where the code deliberately differs,
or stops short. Where the two disagree, the code and this table describe
the product. Status of each area: `docs/acceptance.md`, "Version 2".

| # | Section | Contract | Implementation | Reason |
|---|---|---|---|---|
| 1 | 9 | Global flag `--agent <name>` attributes usage | The flag is `--as-agent <name>` (and `SCALEWAY_CLIENT_AGENT`) | `agent install`, `agent status`, `agent uninstall` and `skills install` already have an `--agent` option that names the agent program. A global flag of the same name cannot coexist with it |
| 2 | 7 | "Decision: `allowed`, `warned`, `throttled { actions }`, `rejected { reason }`" (a budget decision) | The type is `SpendDecision`. `warned` and `throttled` also carry `messages` | It decides one spend request, not a budget. The messages say which limit was reached |
| 3 | 1, 4 | Catalog use cases in the application layer; manifests are TOML | Parsing TOML and reading files sit behind a port, `ManifestIo` (`application/src/catalog.rs`), implemented in `adapters-local/src/manifest.rs` | The application crate may not parse TOML or read files (layer rule) |
| 4 | 5 | A `release` suspend registers the snapshot as the instance's retained artifact | The snapshot is captured as a managed, **unprotected** artifact. While an instance that is not destroying or destroyed retains it, artifact deletion refuses it (`artifact_references`) | A protected artifact can never be deleted, so `service destroy --delete-retained` could not work. The instance reference gives the same protection until that explicit request |
| 5 | 5 | Deploy: "budget gate, optional reuse, reservation, lifecycle deploy with hardware then zone fallback" (one gate per deploy) | Each candidate is authorized on its own. A candidate refused by **any** budget rule, or by the service's own ceilings, is skipped and recorded like a capacity failure. One reservation is held for the most expensive candidate that passed | A cheaper candidate further down the list may be allowed. The reservation must cover whichever the fallback selects |
| 6 | 8 | "`delete`, or any mutation of a resource this client does not own: requires `confirm_foreign`" | Deleting (or updating, or acting on) a resource that is **proven owned** needs no confirmation. `update`, `action` and `delete` need `confirm_foreign` when the target is foreign, unknown, or not named. `create` never needs it | Ownership is the existing proof (record and marker, or a `delegated.resource` record). Asking for "foreign" confirmation on an owned resource would be a wrong label |
| 7 | 8 | Policy is `[policy.upstream] allowed_namespaces`, default `instance`, `block`, `vpc`, `ipam`, `iam ssh-key` | The default list is `instance`, `block`, `vpc`, `ipam`, `iam`, where `iam` covers `ssh-key` only. Two more keys exist: `allow_mutations`, `denied_tools`. A set of **fixed denials** cannot be opened by configuration: the upstream client's own configuration, `iam` other than `ssh-key`, secret and key-manager namespaces, anything that names credentials (reads included), and mutations in `billing` and `account` | A configuration mistake must not expose credentials or identity. A namespace filter cannot carry a resource name |
| 8 | 7 | "Unknown price with a hard limit in scope rejects (fail closed)" | True for compute. Storage (capture, volume restore) without a configured rate, or without a known size, is evaluated at zero and the decision is `warned`, with the note in the decision, the status and the audit entry | No built-in storage price exists. Refusing every capture under any budget would make artifacts and `release` suspends unusable by default |
| 9 | 5, 6, 9 | Tunnel is part of guest execution | `service tunnel` is CLI only. There is no MCP tool for it | A tunnel is a foreground child process that lives as long as the command. A tool call cannot hold it |
| 10 | 9 | MCP tool `resource_discover` (read) | The same tool also describes one tool (`tool`) and lists the resources of one kind (`kind`). The CLI has `resource discover`, `describe` and `list` | Keeps the tool list of section 9 as written while giving agents the three reads they need |
| 11 | 8 | Port `UpstreamGateway`: `list_tools`, `describe_tool`, `call` | The port has `list_tools(scope)` and `call(scope, tool, arguments, class)` only. `Delegation::describe` works on the listed tools. Arguments are a flat map of strings; the adapter converts them to the JSON types of the discovered schema and refuses non-scalar types | `list_tools` already returns each schema. One source of truth for what was discovered |
| 12 | 8 | Verb class "from the tool name's verb and the discovered schema: `read` (`get`, `list`)" | A tool is `read` only when the read-only upstream session has it. A destructive verb is `delete` even there. Other classes come from the verb | A verb alone must never make a tool a read |
| 13 | 8 | "Native typed commands cover: … volumes, snapshots, images (list), IPs, security groups, private networks and SSH keys" | Typed operations exist only where the lifecycle needs them (servers, boot volumes, snapshots, IPs). Images, security groups, private networks, SSH keys and free-standing volumes are reached through `resource list <kind>` (kind aliases) and `resource manage` | No typed contract was verified for them. Delegation validates against the discovered schema instead |
| 14 | 7 | Action list includes `cheaper_hardware` | Accepted in a policy and reported by the supervisor. It changes nothing: candidate order is not altered. `service estimate` reports `cheapest_allowed` | Not implemented |
| 15 | 7 | Tick: "reconcile, recompute usage, evaluate every policy, then apply actions in order: notify, mark scopes that reject new deployments, suspend idle services, suspend expired leases, stop running instances at hard stop, release runtimes" | Tick: reconcile (observe), recover interrupted instances and their reservations, expire reservations, evaluate, then per policy (most specific scope first) the fixed order notify, reject_new, cheaper_hardware, reduce_concurrency, suspend_idle, stop_running, release_runtime; then, independent of budgets, expired leases, `max_runtime_secs` and idle timeouts. No scope is "marked": the gate decides `reject_new` at request time from current usage | Leases and idle timeouts must hold without any budget. A stored mark could go stale |
| 16 | 7 | `authorize` before every cost-generating operation, capture included | The snapshot of a `release` suspend is not gated. Only service deploy and resume take a reservation; environment deploys, captures, restores and delegated calls are authorized without one | A budget must never prevent a suspend. A reservation is needed only where the spend appears in the estimate later |
| 17 | 5 | "Every use updates `last_used_at` (execute, logs, status with `--touch`, chat, tunnel)" | Recorded by exec, job start, status, logs, cancel and remove, upload, download, tunnel, `status --touch` and a reuse by deploy. **Not** by `chat`, which takes an environment and does not attach to a service instance | Not implemented for chat |
| 18 | 4.3 | A service compiles to an environment named `svc-<service name>` (one per zone tried) | `svc-<service>` in the profile's zone, `svc-<service>-<zone>` elsewhere, and `svc-<service>-i-<instance, 8 hex>` for a resume from a retained snapshot | An environment revision is bound to one zone and one base |
| 19 | 3 | Document kinds as listed | Four more kinds: `supervisor.status`, `supervisor.notice` (notification dedup), `delegated.resource` (ownership of delegated creates), `billing` (cached billing read). The audit `decision` column also takes `refused` for a delegated call stopped by the ownership check | Needed by the supervisor and by delegation |
| 20 | 7 | Budget manifest: `max_instances`, `max_gpus`, `allowed_hardware` under `[[limits]]`; `reserve_hours` after `[actions]` | They are accepted per limit **and** at the top level of the policy; the strictest value applies. `reserve_hours` is accepted at the top level and under `[actions]`. A budget has no version history: one policy per scope, replaced by `budget set` | The contract example was ambiguous in TOML (a key after a table header belongs to that table) |
| 21 | 7 | The supervisor is one process under a global lease | True, and one tick works with one profile (the default or `--profile`). Other profiles need their own supervisor run | Reconciliation and billing are per profile scope |
| 22 | 5 | Recovery after a crash is not specified | An instance left in a transitional state is marked `failed` only when its runtime provably does not exist. An instance left in `resuming` is never marked and can only be destroyed; its retained snapshot is kept | Conservative: nothing is deleted or assumed absent without proof |
