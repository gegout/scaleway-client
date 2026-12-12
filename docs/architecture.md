# Architecture

This document describes the whole system as it is after the second build.
Behaviour is specified in `docs/SPEC.md` and `docs/design-v2.md`. Nothing
here claims live validation: see `docs/live-validation.md`.

## Layers and crates

| Crate | Layer | Owns |
|---|---|---|
| `crates/domain` (`scwc-domain`) | Domain | Typed IDs, deployment state machine, failure classes, ownership marker, artifacts, environments, money, policies; catalog entities (`catalog.rs`); budget policies and the pure decision functions `evaluate` and `assess` (`budget.rs`); service instances, their state machine and notifications (`service.rs`) |
| `crates/application` (`scwc-application`) | Application and ports | Port traits, the use-case services below, configuration model, redaction, the `App` facade |
| `crates/adapters-scaleway` | Adapter | Upstream MCP sessions, verified registry, result parsers, `scw` launcher; implements the cloud ports and `UpstreamGateway` |
| `crates/adapters-local` | Adapter | SQLite store (catalog, journal, leases, documents, audit); configuration; credentials; OpenSSH guest executor (run, upload, download, tunnel); manifest files and TOML; clock |
| `crates/installers` | Adapter | Recipes `inference-snap`, `anbox-cloud-appliance`, `script` |
| `crates/inference` | Adapter | OpenAI-compatible HTTP client and SSE parser |
| `crates/mcp-server` | Adapter (inbound) | Local MCP tools and resources, background work for `wait = false`, request building shared with the CLI |
| `crates/cli` (`scaleway-client`) | Composition root | Argument parsing, wiring (`compose.rs`), rendering, the agent installer, the supervisor unit writer |
| `crates/test-support` | Tests | Scriptable fake cloud, fake upstream MCP server, `fake-scw`, other fakes |

Dependency rule: domain ← application ← adapters ← composition root. It is
enforced by `crates/cli/tests/dependency_rule.rs`. The second build added
modules, not crates.

`finops` is a module of the application crate, not a crate of its own: its
rules are use cases over the same ports. `ports` live in the application
crate.

## Use-case services

All of them are in `crates/application/src`. Each is cheap to clone and
holds only ports and configuration.

| Service | File | What it does |
|---|---|---|
| `Lifecycle` | `lifecycle/`, `factory.rs`, `finops.rs` | Deploys an environment with hardware fallback, central cleanup and reconciliation; build, capture, restore, artifact deletion; `suspend_runtime` and `resume_runtime`; waste detection and optimization plans. The only code that mutates the cloud through the typed ports |
| `Catalog` | `catalog.rs` | Registers, validates, resolves, searches, removes, exports and imports hardware profiles, applications, services and budget policies. Exposes artifacts read-only as the fourth entity type |
| `BudgetEngine` | `budget.rs` | Stores policies, computes usage per scope and window, runs the spend gate (`authorize`, `reserve`, `authorize_and_reserve`, `preview`), keeps reservations and notifications |
| `Services` | `service.rs` | The service lifecycle: estimate, deploy, reuse, status, renew, suspend, resume, destroy, artifact build and capture, recovery of interrupted instances. Compiles a service to an environment and calls `Lifecycle`; it never mutates the cloud itself |
| `AppEngine` | `apps.rs` | Installs and operates an `ApplicationDef` on a guest: recipe, packages, snaps, files, containers, steps, start, stop, health, idle probe, capture preparation |
| `GuestService` | `guest.rs` | Guest execution: bounded upload and download, synchronous run, detached and persistent jobs, probes, tunnel |
| `Delegation` | `delegate.rs`, `gate.rs` | Upstream tools that have no typed port: discover, describe, list, manage. Fixed order: policy → schema → ownership → gate → call → sanitized result |
| `Supervisor` | `supervisor.rs` | The control loop: reconcile (observe), recover interrupted instances, expire reservations, evaluate budgets, apply actions, enforce leases, `max_runtime_secs` and idle timeouts |
| `Operations` | `operations.rs` | Durable operation records keyed by client request ID, cancellation, sweep of interrupted operations |

Dependencies between them:

```
App (facade: app.rs, app_services.rs, app_budget.rs)
 ├── Lifecycle ───────────────► cloud ports, journal, locks, catalog store
 ├── Catalog ─────────────────► catalog store, ManifestIo
 ├── Services
 │     ├── Catalog            (service, hardware, application definitions)
 │     ├── BudgetEngine       (gate and reservation, per profile)
 │     ├── Lifecycle          (deploy, destroy, capture, suspend, resume)
 │     ├── AppEngine ── GuestService ──► GuestExecutor, CredentialStore
 │     └── GuestService       (exec, jobs, transfer, tunnel)
 ├── Delegation
 │     ├── UpstreamGateway    (list tools, call)
 │     └── MutationGate = BudgetGate ──► Lifecycle (reconcile, observe),
 │                                        BudgetEngine, audit
 ├── Supervisor ──► Lifecycle, Services, BudgetEngine
 └── Operations
```

`BudgetEngine` depends on no other service: it reads deployments, service
instances and reservations from the store, and billing and volume sizes
from the read ports.

## Ports

All in `crates/application/src/ports.rs`, except `ManifestIo`
(`catalog.rs`) and `MutationGate` (`delegate.rs`).

| Port | Purpose | Adapter |
|---|---|---|
| `CapabilityProbe` | What the installed upstream supports | `adapters-scaleway` |
| `CloudInventory` | Reads: servers, volumes, snapshots, IPs, products (availability, hourly price, GPU count) | `adapters-scaleway` |
| `CloudProvisioner` | Runtime mutations: server create, start, stop, delete; volume attach, detach, delete, label; IP allocate, attach, delete. No snapshot method | `adapters-scaleway` |
| `ArtifactStore` | Create a snapshot; create a volume from a snapshot | `adapters-scaleway` |
| `SnapshotDeleter` | Explicit artifact deletion only | `adapters-scaleway` |
| `UpstreamGateway` | Delegation: `list_tools(scope)`, `call(scope, tool, arguments, class)` | `adapters-scaleway` |
| `BillingReader` | Provider consumption | `adapters-scaleway` |
| `GuestExecutor` | `run`, `upload`, `download`, `open_tunnel` over a verified connection | `adapters-local` (`ssh.rs`) |
| `Installer`, `InstallerRegistry` | Built-in recipes | `installers` |
| `InferenceClient` | Chat | `inference` |
| `CredentialStore` | Resolve a secret reference | `adapters-local` |
| `CatalogRepository` | Environments, artifacts, deployments, attempts, resources, operations, documents, audit | `adapters-local` (`sqlite.rs`) |
| `OperationJournal` | Intent and outcome of each remote mutation | `adapters-local` |
| `LockProvider`, `Lease` | Leases with expiry | `adapters-local` |
| `Clock`, `ProgressSink` | Time and progress | `adapters-local`, CLI |
| `ManifestIo` | TOML ⇄ JSON, bounded file reads, writes that never overwrite | `adapters-local` (`manifest.rs`) |
| `MutationGate` | `authorize` before and `record` after each delegated mutation | `gate.rs` (`BudgetGate`), in the application crate |

There is no "execute any tool" port. `UpstreamGateway::call` is reached
only from `Delegation`, after its policy, schema and ownership checks.

### Upstream sessions

The adapter opens one `scw mcp server serve` child per session kind,
profile and zone, with least-privilege filters
(`SessionKind::serve_filters` in `adapter.rs`):

| Session | Filters | Used for |
|---|---|---|
| `ReadOnly` | `read-only=true namespaces=instance,block,billing,account` | discovery, inventory, billing |
| `Runtime` | `namespaces=instance,block resources=server,ip,volume` and a verb list | provisioning and cleanup; no snapshot tool is visible |
| `Artifacts` | `namespaces=block resources=snapshot,volume verbs=create,get,list` | capture and restore |
| `SnapshotDelete` | `namespaces=block resources=snapshot verbs=delete,get,list` | explicit artifact deletion |
| `ReadOnlyAll` | `read-only=true`, every namespace | delegated reads |
| `Delegation(ns)` | `read-only=false namespaces=<ns>` | delegated mutations of exactly one namespace, opened on demand |
| `Enumerate` | `read-only=false` | opened to list every tool, closed at once; no tool is called on it |

## Shared use cases

```
CLI (clap) ─┐
            ├─> App ─> use-case services ─> ports
MCP tools ──┘
```

Every mutation goes through `App::run_op`, which records a durable
operation keyed by the client request ID. The actor of a facade is `cli`,
or an agent name (`--as-agent`, `SCALEWAY_CLIENT_AGENT`, or the MCP
client's name). The actor is written to audit entries and adds the
`agent:<name>` budget scope to spend requests.

## Storage

One SQLite database, `state.sqlite`, opened and migrated by
`SqliteStore::open`. WAL, foreign keys on, files mode 0600.

| Migration | Adds |
|---|---|
| `migrations/0001_init.sql` | `environments`, `artifacts`, `deployments`, `attempts`, `resources`, `journal`, `operations`, `leases`, `documents` |
| `migrations/0002_catalog_budget.sql` | `audit`, one append-only table. Version 1 tables and data are not touched |

Applied versions are recorded in `schema_migrations`. Each migration runs
once, in one transaction. A database newer than the binary is refused.

Version 2 entities are JSON documents in the `documents` table
(`put_document`, `get_document`, `list_documents`, `delete_document`):

| Kind | Key | Content |
|---|---|---|
| `catalog.hardware` | `<name>@<version>` | `HardwareProfile` |
| `catalog.application` | `<name>@<version>` | `ApplicationDef`, with the local files it named embedded |
| `catalog.service` | `<name>@<version>` | `ServiceDef` |
| `budget.policy` | scope string | `BudgetPolicy`, one per scope |
| `budget.reservation` | reservation UUID | `Reservation` |
| `service.instance` | instance UUID | `ServiceInstance` |
| `guest.job` | job UUID | `GuestJob` (local record of a guest job) |
| `notification` | zero-padded timestamp + UUID | `Notification` |
| `supervisor.status` | `global` | last tick, last error, loop owner |
| `supervisor.notice` | dedup key | marks a notification as already sent for a window |
| `delegated.resource` | `<kind>:<id>` | ownership record of a resource created through delegation |
| `billing` | per scope and period | cached provider billing read |

The first build's documents (monitor state, optimization plans, artifact
deletion intents) are unchanged. Artifacts stay in the `artifacts` table.

**Audit.** `audit(id, at, actor, action, subject, decision, detail)` is
append-only: the store has `append_audit` and `list_audit(limit,
action_prefix)` and no update or delete. Written by: every budget gate
decision (`budget.decision`), policy changes, `catalog.register`,
`service.deploy`, `service.suspend`, `service.resume`, `service.destroy`,
`service.release`, `artifact.build`, `artifact.capture`, every delegated
mutation that reached the ownership check (`upstream.<class>`), and every
supervisor action (`supervisor.<action>`). `state backup`, `state export`
and `state import` include the table. Read it with `budget audit`.

State directory: `$XDG_STATE_HOME/scaleway-client/` (default
`~/.local/state/scaleway-client`): `state.sqlite` (mode 0600), `locks/`,
`known_hosts/`, `scw-isolation/`, `registry-cache.json`,
`instance-scripts/` (script text received by the MCP tool
`instance_create`).

## Request flow: `service deploy`

```
scaleway-client service deploy web-demo        MCP: scaleway_client_service_deploy
        │ cli/src/commands/service.rs                  │ mcp-server/src/tools.rs
        └──────────────┬───────────────────────────────┘
                       ▼
App::service_deploy(service, options, request_id)            app_services.rs
  run_op(ServiceDeploy, request_id)      durable operation; a repeated ID replays
                       ▼
Services::deploy                                             service.rs
  1. Catalog: resolve service, hardware profile, application
  2. lock  svclock-<service>             per-service lease
  3. reuse a compatible ready instance?  → return it, extend the lease
  4. max_instances check
  5. base: image label | snapshot | artifact (zonal)
  6. candidates: CloudInventory::products per zone → availability, rate
  7. plan_launch: per candidate, the service's own ceilings, then
     BudgetEngine::authorize (audited). Refused candidates are skipped.
     One reservation for the costliest allowed candidate.
  8. save ServiceInstance (provisioning)
  9. run_launch, zone by zone:
       compile → EnvironmentRevision svc-<service>[-<zone>]
       Lifecycle::deploy ────────────────────────────────┐
 10. instance → initializing; release the reservation    │
 11. Lifecycle::wait_for_guest                           │
 12. AppEngine::install → health → endpoints             │
 13. instance → ready; lease set; audit service.deploy   │
                                                         ▼
Lifecycle::deploy                                 lifecycle/deploy.rs
  lease <profile>/<project>/<environment>
  reconcile (INV-2) → preflight → for each hardware candidate:
    journal intent → CloudProvisioner call → journal outcome → catalog
    capacity failure: verified cleanup, next candidate
  any other failure: cleanup_attempt, stop
                       ▼
ScalewayAdapter (Runtime session)              adapters-scaleway/src/adapter.rs
  contract check against the discovered schema → tools/call
                       ▼
UpstreamSession ── stdio ──► child: scw mcp server serve <filters>
                                   └─► Scaleway API

AppEngine / GuestService ─► GuestExecutor (OpenSshExecutor)
  ssh argv, host key verified ─► guest VM
    apt-get, snap, docker, the operator's scripts (stdin or file),
    env file 0600, curl / bash probes against the guest's loopback
```

A failure after step 9 goes through `Services::abandon`: the runtime is
destroyed through central cleanup, the instance is marked `failed`, the
reservation is released.

## Concurrency model

Leases are rows of the `leases` table with a holder (`<host>:<pid>:<nonce>`) and an
expiry, backed by a file lock in `locks/` on the same host. A lease whose
local holder is dead, or that expired, is taken over; `recovered_expired`
tells the new holder to reconcile first. One machine may write for a
deployment at a time.

| Lock | Key | Held by | When busy |
|---|---|---|---|
| Environment | `<profile>/<project>/<environment>` | `Lifecycle::deploy`, destroy, capture, `suspend_runtime`, `resume_runtime` | error `busy`, exit 9 |
| Service | `<profile>/<project>/svclock-<service>` | every write of a `service.instance` document: deploy, renew, suspend, resume, destroy, artifact build and capture, release | waits (600 tries of 100 ms plus jitter, at least 60 s), then `busy` |
| Budget gate | `<profile>/<project>/budget-gate` | each gate decision, with its reservation and its audit entry | waits (600 tries of 50 ms plus jitter, at least 30 s), then `busy` |
| Supervisor | `supervisor/global/supervisor` | one tick, or the whole `supervisor run` loop (renewed) | `busy` at once; nothing is done |

Consequences, each covered by a test:

- Two concurrent deploys of a service with `max_instances = 1` create one
  runtime (`svc_max_instances_holds_for_two_concurrent_deploys`).
- Two requests cannot both take the last room under a budget limit
  (`bud_two_concurrent_requests_cannot_both_take_the_last_room`).
- A second supervisor tick does nothing
  (`sup_two_concurrent_ticks_one_is_busy_and_does_nothing`).
- Recording a use (`last_used_at`) takes the service lock without waiting.
  If a lifecycle operation holds it, the use is not recorded.

## Idempotency

- **Client request IDs.** Every mutation takes one (`--request-id`, or
  `client_request_id` over MCP; 1–128 of `[A-Za-z0-9._:-]`). `operations`
  has a unique index on it. A repeated ID with the same kind and subject
  returns the stored result (`replayed: true`) or the stored error; while
  the first call still runs it returns `busy`. The same ID for another
  operation is a usage error.
- **Not replayable:** `service exec` and the MCP `service_execute` mode
  `run`. Running them twice runs the command twice.
- **Catalog.** A stored `name@version` is immutable. Identical content is a
  no-op, different content is a conflict.
- **Journal.** Intent is written before each remote mutation and the
  outcome right after. An ambiguous answer is settled by an authoritative
  read, not by repeating the mutation.
- **`wait = false` (MCP).** Long-running tools can return at once with
  `{status: "accepted", client_request_id, poll: "get_operation_status"}`.
  The work is the same facade call in a task of the server process
  (`background.rs`). `Background::start` returns only when the operation
  record exists, so the caller can always poll it. A refusal before any
  operation exists is returned directly instead of `accepted`.
  `cancel_operation` sets a durable flag that the running operation
  watches.

## Failure handling and crash recovery

- **Before `Ready`.** Any failure, timeout, signal or cancellation goes
  through `cleanup_attempt` (INV-1). Capacity and proven incompatibility
  try the next candidate after verified cleanup; everything else stops.
- **After `Ready`, in the service layer.** Install, health or save failures
  destroy the runtime (`abandon`). A failed `stop` suspend leaves the
  instance `ready`. A failed capture follows what inventory says about the
  server. A resume that does not become healthy stops the server again, or
  destroys the new runtime and keeps the snapshot.
- **MCP server shutdown.** `Background::shutdown` requests cancellation of
  running work and waits, so a deployment cancelled before `ready` is
  compensated.
- **Process death (SIGKILL, power loss).** Nothing is cleaned at that
  moment. What remains:
  - Operations still `running` whose owner process is gone are marked
    `interrupted` at the next start (`Operations::sweep`).
  - The environment lease of a dead local process is taken over, and the
    next deploy reconciles before any new work.
  - A service instance left in `provisioning`, `initializing`,
    `suspending`, `resuming` or `destroying` is found by
    `Services::interrupted` (run by each supervisor tick). It is marked
    `failed` only when no runtime can exist for it; otherwise it is
    reported with the command that recovers it. Nothing is deleted there.
  - A budget reservation left by the dead process is released when the
    supervisor settles that service (`release_orphaned_reservations`), and
    in any case expires after `2 × reserve_hours`.
- **Limits.** No cleanup guarantee holds across SIGKILL, an outage or a
  lost machine (LIFE-07). A missing database never proves that nothing
  exists.

## Decisions that differ from the suggested stack

| Decision | Reason |
|---|---|
| SSH through the system OpenSSH client, with an argument vector | It is the most widely validated SSH implementation and avoids a large native dependency. Host keys are always verified |
| OS keyring through `secret-tool` / `security` | Keeps a native keyring dependency tree out of the binary. The protected TOML fallback covers headless hosts |
| rmcp model values built and read through JSON at the edges | Keeps the adapter independent of rmcp struct details across 3.x releases |
| No HTTP transport for the local MCP server | SEC-03 requires authentication, loopback binding and origin checks; it is not approximated. stdio only |
| Version 2 entities as JSON documents, not tables | Existing data opens unchanged; only `audit` needed a migration |
| The supervisor is a foreground process | FIN-06: no implicit daemon. `supervisor install` only writes a systemd user unit |

## Extension points

**An application** is a manifest, not code. Write a `kind = "application"`
TOML file (`docs/design-v2.md` 4.2; examples in `catalog/`), then
`catalog validate <file>` and `catalog register <file>`. Local files it
names are embedded at registration. A service manifest refers to it by
name.

**A recipe** is code, for installs that a manifest cannot express safely.
Implement `Installer` (`ports.rs`) in `crates/installers/src/`, add it to
`scwc_installers::builtin()`, document every step in `docs/installers.md`
as verified by documentation or gated, and test it against the mock guest.
An application uses it with `[install] recipe = { name, version, params }`.
A recipe unknown to the running build is a note at registration; the
install then fails explicitly.

**An agent integration** lives in `crates/cli/src/agents.rs`. Add the
agent's documented configuration path and format, and its skills
directory, with the source in `docs/agents.md`. An unverified format must
be refused with a message that names `--config-path` and `--skills-dir`.
Add tests in `crates/cli/tests/agents.rs` for install, idempotence, backup
and uninstall.

**An MCP tool** is a `ToolDef` in `crates/mcp-server/src/tools.rs` with a
strict schema and an effect class, a handler that only parses, calls an
`App` method and renders, and a parity test in
`crates/mcp-server/tests/parity.rs`.

**A cloud operation with a typed port** needs its contract in
`adapters-scaleway/src/contract.rs` and must be journaled inside
`Lifecycle`. Anything else stays behind `Delegation`.
