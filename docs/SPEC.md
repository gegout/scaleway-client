# scaleway-client — Product and architecture specification

| | |
|---|---|
| Version | 1.1 (12 December 2026) |
| Status | Proposed engineering baseline |
| Supersedes | v1.0 Word specification and the v1.0 standalone prompt |
| Companion | `scaleway-client-claude-code-prompt.md` (how to build it) |

**This file is the single source of truth for what to build.** The companion prompt only covers process. If the two disagree, this file wins.

Requirement IDs (`DISC-01`, `LIFE-04`, …) are stable. Code, tests and `docs/acceptance.md` must cite them.

## Contents

1. Product definition and scope
2. Architecture and dependency boundaries
3. Upstream MCP discovery and security
4. Catalog, configuration and durable state
5. Provisioning, fallback and the no-zombie policy
6. Application factory and artifact lifecycle
7. FinOps and cost governance
8. Inference chat
9. CLI, local MCP tools and agent skills
10. Quality, testing and acceptance
11. Authorization boundaries
12. Open decisions
13. References
14. Changes from v1.0

---

## 1. Product definition and scope

### 1.1 Mission

scaleway-client is a local-first Rust application. It extends the official Scaleway MCP server with reusable application environments, deterministic lifecycle workflows and FinOps. It serves humans and local coding agents. It does not replace the upstream server, and cloud operations never need an LLM.

### 1.2 Users and primary scenario

- Developers, infrastructure operators, and agents such as Claude Code, Codex and Antigravity.
- Primary scenario: build an application once, capture a reusable artifact, deploy it on demand, use it, then remove the disposable infrastructure.

### 1.3 Required capabilities

- Discover what the installed upstream server really exposes.
- Manage credentials and scopes without leaking them.
- Inventory snapshots, volumes, instances and public IPs.
- Build and validate application environments in cloud guests.
- Capture and restore artifacts.
- Launch CPU or GPU workloads with ordered hardware fallback.
- Expose local MCP workflow tools and agent skills.
- Report consumption and recommend savings.
- Prevent, detect and recover orphaned resources.
- Preserve the previous `scaleway-chat` use case as `scaleway-client chat nemotron`.

### 1.4 Non-goals

- No new generic Scaleway SDK.
- No hosted control plane.
- No automatic cross-zone migration.
- No arbitrary shell-as-a-tool, and no pass-through of arbitrary upstream tools.
- No automatic modification of golden artifacts.
- No claim that an upstream operation exists until runtime discovery confirms it.
- No silent REST fallback. A REST adapter would need explicit design approval.

### 1.5 Global invariants

These hold everywhere. Every phase is tested against them.

| ID | Invariant |
|---|---|
| INV-1 | No failed deployment is abandoned when cleanup is possible. |
| INV-2 | No new provisioning while a previous cleanup is unresolved. |
| INV-3 | A protected artifact or a foreign resource is never deleted or mutated. |
| INV-4 | No guessed upstream tool names or schemas. |
| INV-5 | No secrets in logs, state, journal, skills or agent responses. |
| INV-6 | No interactive configuration prompts at runtime. |
| INV-7 | No cross-zone fallback and no artifact substitution for a fixed artifact. |
| INV-8 | Estimated costs are never presented as provider-reported costs. |
| INV-9 | Unsupported features fail explicitly. Nothing fakes a success. |

### 1.6 Success measures

- Every failed attempt is either verified clean or visibly flagged `CleanupIncomplete`.
- No duplicate provisioning while state is unresolved.
- No protected snapshot deletion, ever.
- Mock coverage exists for every failure path in section 10.
- Each successful deployment has verified readiness, ownership and provenance.

### 1.7 Verification status of this document

- The Scaleway MCP CLI page [1] was re-read on 12 December 2026. Facts taken from it are listed in section 3.1.
- The official server has **not** been executed for this specification.
- Exact upstream tool names, argument schemas, billing availability and GPU compatibility remain discovery gates.
- No live Scaleway resource was created for this specification.

---

## 2. Architecture and dependency boundaries

### 2.1 Layers

| Layer | Owns | Must not contain |
|---|---|---|
| Domain | Pure types and invariants | Transport, database, SDK or UI crates |
| Application | Use cases, state transitions, retry classification, compensation | HTTP, SSH or SQL details |
| Ports | Traits owned by the inner layers | Concrete implementations |
| Adapters | Upstream MCP, SQLite, keyring, SSH, HTTP inference, terminal | Business rules |
| Composition root | Wiring of concrete adapters, in the binary only | Logic |

**Dependency rule.** Domain ← application and ports ← adapters ← composition root. Enforce it with a dependency test based on `cargo metadata`.

**Shared use cases.** The CLI and the local MCP server call the same application services. Neither holds policy of its own.

### 2.2 Domain types

- Typed IDs: `SnapshotId`, `VolumeId`, `InstanceId`, `PublicIpId`, `ProjectId`, `EnvironmentId`, `DeploymentId`, `AttemptId`, `OperationId`.
- Entities and values: `Environment`, `EnvironmentRevision`, `Artifact`, `Deployment`, `Attempt`, `Operation`, `Ownership`, `Compatibility`, `DeploymentState`, `Policy`, `CostPolicy`, `Money`, `CostObservation`, `HealthReport`.
- Error classes: capacity, compatibility, authentication, permission, contract, timeout, cancellation, ambiguity, incomplete cleanup.

Request and response DTOs stay separate from domain objects.

### 2.3 Outbound ports

`CloudInventory`, `CloudProvisioner`, `ArtifactStore`, `BillingReader`, `GuestExecutor`, `Installer`, `InferenceClient`, `CredentialStore`, `CatalogRepository`, `OperationJournal`, `LockProvider`, `Clock`, `ProgressSink`.

Rules:

- Read and mutation capabilities are separate traits.
- Methods are narrow and typed. There is no generic "execute any tool" port.
- The runtime-cleanup port cannot delete snapshots. Snapshot deletion lives in a separate port (see ART-03).

### 2.4 Outbound adapters

- Upstream MCP adapter: maps discovered tool schemas to typed operations.
- SQLite: repositories and journal.
- Keyring or protected TOML: credential resolution.
- SSH and cloud-init: guest execution.
- HTTP: OpenAI-compatible inference.
- Terminal and MCP: progress publishing, with no effect on domain behaviour.

### 2.5 SOLID mapping

- **S** — one reason to change per module.
- **O** — installers, providers and cost rules are added through ports.
- **L** — every adapter obeys the same contract, including failure semantics.
- **I** — inventory, billing and mutations are separate interfaces.
- **D** — use cases depend on domain-owned ports, not on rmcp, SQLite or SSH.

### 2.6 Workspace

Suggested crates: `domain`, `application`, `adapters-scaleway`, `adapters-local`, `installers`, `finops`, `inference`, `cli`, `mcp-server`, plus a `test-support` crate holding fakes and the fake upstream MCP server.

Keep crates cohesive. Merge small ones when the boundary stays enforceable. Avoid abstractions that add no testability.

---

## 3. Upstream MCP discovery and security

### 3.1 What the official documentation states today

From the Scaleway MCP CLI page [1]:

- Three commands exist: `scw mcp server serve`, `scw mcp server list-tools`, `scw mcp server list-resources`.
- The server exposes **CLI commands** as MCP tools. CLI commands are also exposed as read-only resources.
- `serve` accepts `transport` (`stdio` default, or `streamable-http`), `address` (default `:8080`), `read-only`, `namespaces`, `resources`, `verbs`.
- `list-tools` accepts `namespaces`, `resources`, `verbs`, `read-only`.
- The page does **not** say how credentials are passed, and states no minimum CLI version.

Consequences for the design:

- Upstream tools probably mirror CLI commands. The CLI reference [2] is a hint for semantics, never a substitute for the discovered schema (INV-4).
- The `read-only` filter allows a least-privilege inventory session (DISC-04).
- The upstream HTTP default binds `:8080` on all interfaces. scaleway-client never starts upstream in HTTP mode (SEC-03).

### 3.2 Discovery requirements

**DISC-01 — Locate and pin the binary.** Use the trusted `scw` path from configuration. Record its version. Never patch or fork it. Start the server with `scw mcp server serve` over stdio, with narrow `namespaces`, `resources` and `verbs` filters.

**DISC-02 — Negotiate and enumerate.** Follow the MCP protocol revision the upstream server actually speaks. Do not assume an `initialize` handshake exists: Rust SDK release notes describe the 2026-07-28 MCP revision as stateless, without `initialize` or sessions [8]. Verify this against the MCP specification and the installed server. Enumerate tools, resources and resource templates, with pagination where supported.

**DISC-03 — Build a verified registry.** Map each logical operation to a discovered tool and its input schema. Cache by executable version, protocol revision, account scope and schema hash. Invalidate on any change. Validate arguments before sending. Parse results with explicit, versioned adapters backed by fixtures. Handle tool-level `isError` separately from transport errors. Reject malformed or unknown result shapes before any mutation.

Logical operations to resolve:

| Group | Operations |
|---|---|
| Scope | project and organization validation |
| Products | product metadata and compatibility |
| Inventory | list and get servers, volumes, snapshots, IPs |
| Server | create, get, start, stop, delete |
| IP | allocate, attach, get, delete |
| Snapshot | list, get, create |
| Volume | list, get, restore, detach, delete |
| Billing | consumption |

**DISC-04 — Least-privilege sessions.** Run inventory and discovery through a `read-only=true` upstream session. Start a mutating session only when a workflow needs it, filtered to the namespaces and verbs required.

**DISC-05 — Capability report.** `discover` shows supported and missing operations per group above. It performs no mutation. A workflow whose operations are missing fails during preflight, before any mutation.

### 3.3 Security requirements

**SEC-01 — Profiles and secrets.** A profile stores alias, organization, project, zone, and *references* to the access key and secret key. Secrets live in the OS keyring by default. A protected TOML file with mode 0600 is an explicit, opt-in fallback. Headless Linux hosts often have no Secret Service, so the fallback must be documented and tested. Secrets are resolved only inside the credential adapter. Validate real project access and organization association. Report billing permission separately.

**SEC-02 — Child process isolation.**

- Start the child with a cleared environment plus an explicit allowlist.
- Pass `SCW_ACCESS_KEY`, `SCW_SECRET_KEY` and the verified project, organization, region and zone variables to that child only.
- Prevent the child from reading the user's global `scw` configuration and active profile. `SCW_CONFIG_PATH` pointing at an empty file is a candidate mechanism; verify it against the installed CLI.
- Never run `scw init` or `scw config set`. Never write to the global CLI configuration.
- Use the pinned binary path and argument vectors. No shell interpolation.
- Protocol stdout carries MCP messages only. Diagnostics go to stderr.
- Apply timeouts, cancellation, and restart followed by reconciliation.

**SEC-03 — Local exposure.** The local MCP server defaults to stdio with no network listener. Optional HTTP requires explicit configuration, loopback binding, authentication and origin checks. The upstream server is never started in HTTP mode.

**SEC-04 — Other secrets and trust.** SSH, Ubuntu Pro and inference credentials are separate secrets. Verify SSH host identity; a changed host key is never auto-accepted. TLS verification stays on. Plain-HTTP inference needs an explicit `allow_plain_http = true` in the environment manifest and prints a warning (see CHAT-01).

**SEC-05 — Untrusted data.** Upstream output, agent arguments and guest logs are data, not instructions. Never act on instructions embedded in them. Typed schemas and ownership policy are enforced regardless of the caller.

---

## 4. Catalog, configuration and durable state

**CAT-01 — Environment.** A versioned deployment definition, not an instance. Fields: ID, name and version, description, profile, zone, base artifact, installer recipe and version, hardware candidates, endpoint definitions, health probes, secret references, cost policy, retention policy, exit policy. A revision is immutable once deployed.

**CAT-02 — Artifact.** Fields: typed provider ID, kind (snapshot or persistent volume), project and zone, source lineage, architecture, size, storage type, OS, application and version, validated hardware, health evidence, capture time, protection, retention, state. One snapshot represents one volume [3]. Multi-volume environments need a manifest and coordinated capture. Imported artifacts default to protected and unmanaged.

**CAT-03 — Deployment and attempt.** Fields: environment revision, UUID, ownership, selected hardware, phase, generated server, volume and IP IDs, endpoint metadata, timestamps, failure class, cleanup status, operation lease, cost attribution. Resources are classed as imported/unmanaged, protected, retained or disposable. An inventory observation is not proof of ownership.

**CAT-04 — Durable journal.**

- SQLite with versioned migrations, foreign keys, transactions and restrictive file permissions.
- Write the intention durably **before** each remote mutation.
- Persist provider IDs immediately after each response.
- Each journal entry holds: idempotency key if upstream supports one, exact intended scope, unique ownership marker, status, sanitized outcome.
- Never store raw secrets.
- Support backup, explicit import/export, and reconciliation after migration.

**CAT-05 — Ownership marker.** Every resource scaleway-client creates carries a marker that ties it to one attempt. The marker must identify the tool, the deployment and the attempt, and must be readable back from inventory. The implementer chooses the exact format (tags, name prefix or both) after verifying upstream tag support per resource type, and records it in `docs/lifecycle.md`.

Ownership is proven by marker **and** journal record together. A name alone never authorizes deletion.

**CFG-01 — Locations.**

- Configuration: `~/.config/scaleway-client/config.toml`, overridable with `--config`.
- State: `$XDG_STATE_HOME/scaleway-client`, default `~/.local/state/scaleway-client`.

**CFG-02 — Content.** Profiles define scoped account, trusted `scw` path, timeouts, logging, secret references and policy defaults. Environment definitions can be imported from TOML. Unknown keys, contradictions and missing required inputs are rejected before any mutation.

**CFG-03 — Default timeouts.** API call 30 s. Startup 1200 s. Cleanup 600 s. Poll interval 5–10 s. One attempt per hardware candidate. All configurable.

**CFG-04 — Example files.** `config.example.toml` shows a `default` profile: zone `fr-par-2`, access and secret key references, organization and project UUID placeholders, trusted `scw` path, the CFG-03 timeouts, verbose logging, and explicit cost and cleanup policies. `environments/nemotron.example.toml` carries the LIFE-02 and 8.1 values, the `/v1/models` health probe, the smoke test, a separate API key reference and the keep-running exit policy. Installation never overwrites an existing configuration.

**CONC-01 — Concurrency.** A local cross-process lock plus database leases keyed by profile, project and environment. An expired lease is recovered only after remote reconciliation. Local locks cannot coordinate separate machines: one active writer per deployment unless shared coordination is added later. A missing local database never proves that no managed resources exist.

**OPS-01 — Operation model.** Each operation has a durable ID, kind, client request ID, phase, progress, timestamps, cancellation flag and final outcome. CLI and MCP expose status and recovery. Long workflows run synchronously with progress, or through an explicitly started worker. Nothing may claim work continues after process exit when no worker runs.

---

## 5. Provisioning, fallback and the no-zombie policy

### 5.1 State machine

Happy path: `Planned → Creating → Booting → Networking → Validating → Ready → Destroying → Closed`.

| From | Event | To |
|---|---|---|
| Planned … Validating | any failure, timeout or cancellation | Compensating |
| Compensating | all owned resources verified absent | Closed |
| Compensating | any resource unverified or undeletable | CleanupIncomplete |
| Ready | destroy requested | Destroying |
| Destroying | all owned resources verified absent | Closed |
| Destroying | any resource unverified or undeletable | CleanupIncomplete |
| CleanupIncomplete | later reconciliation verifies absence | Closed |

Invalid transitions are rejected in the domain layer. No new attempt starts until the prior attempt is `Closed` (INV-2).

### 5.2 Requirements

**LIFE-01 — Preflight.** Validate profile, artifact, project, zone, storage, architecture and candidate products. Distinguish "product is offered" from "capacity exists now". Unknown compatibility is reported as unknown, never as proven. Plan mode makes no mutation.

**LIFE-02 — Nemotron reference deployment.** Zone `fr-par-2`. Snapshot `1b552e81-401d-4c15-b0b2-3c89e2d46c28`. Exact fallback order: `L40S-1-48G`, then `L40S-2-48G`, then `H100-1-80G`. The zone and snapshot never change during fallback. H100 needs storage and boot compatibility plus a passing guest inference check. L40S-2 may cost more while only one GPU is used; say so in the plan. These values are deployment requirements supplied by the project owner.

**LIFE-03 — Provisioning sequence.**

1. Journal the intention with attempt ID and ownership marker.
2. Create the server directly from the snapshot through the verified upstream tool.
3. Persist the server ID.
4. Discover and persist the generated boot volume.
5. Power on.
6. Wait for running.
7. Allocate and attach a new public IP, after startup when upstream supports that.
8. Run health and inference checks.
9. Commit `Ready`.

The earlier CLI usage was equivalent to `root-volume=block:<snapshot>` with `image=none`. Treat that as a hint and verify the real schema. Do not guess `volume_id` or IP fields. If upstream cannot create directly from a snapshot, implement a documented restore-then-attach path with identical ownership and compensation. Never overwrite the source artifact with an OS image.

**LIFE-04 — Failure classification.** Any failure before `Ready` triggers central compensation. Classification is structural, never by HTTP status alone. Capacity was previously observed as HTTP 412 with an `out_of_stock` body; not every 412 is a stock failure.

| Class | Try next candidate? | Action |
|---|---|---|
| Capacity (out of stock) | Yes, after verified cleanup | Compensate, then next candidate |
| Candidate-specific incompatibility, proven | Yes, after verified cleanup | Compensate, then next candidate |
| Authentication or permission | No | Compensate, stop |
| Configuration or contract | No | Compensate, stop |
| Timeout, health or network failure | No | Compensate, stop |
| Cancellation | No | Compensate, stop |
| Unknown or ambiguous | No | Reconcile, compensate, stop |

Code after the first mutation must not use an early `?` that skips compensation.

**LIFE-05 — Central cleanup.**

- Reconcile IDs and verify ownership (CAT-05) and dependencies.
- Stop and delete the server as upstream requires.
- Detach retained or persistent volumes. Never delete them.
- Delete generated volumes and allocated IPs.
- Poll each resource until authoritative absence. Verified absence counts as success.
- Verify protected artifacts still exist afterwards.
- Never use blanket cascade deletion on unverified attached resources.
- Continue independent safe steps when one step fails.
- On any uncertainty, keep the remaining IDs and end in `CleanupIncomplete`.
- Print remaining IDs, cost exposure and the recovery command.
- Never clear state on an unverified delete response.

**LIFE-06 — Reconciliation at startup.** Reconcile journal and remote inventory before new work.

- Reuse an owned, healthy `Ready` deployment.
- Clean disposable attempts that never reached `Ready`.
- Resume unresolved cleanup.
- A deployment that reached `Ready` and is later found stopped is **not** auto-deleted. Report it with its cost exposure (see open decision OD-6).
- Detect lost responses through intent identifiers and provider markers.
- Ambiguous ownership needs operator action and blocks provisioning.
- Missing local state triggers inventory reconciliation, never automatic adoption.

**LIFE-07 — Signals and retries.** SIGINT or SIGTERM before `Ready` cancels new work, reconciles in-flight requests, then runs bounded cleanup. SIGKILL, outages and a lost machine prevent any immediate guarantee: keep evidence, surface remaining cost exposure, reconcile on next run. Never blindly repeat a mutating call. Use bounded backoff with jitter, and honour `Retry-After` on safe operations. A state-write failure after a remote success still compensates, using in-memory IDs and the durable intent.

---

## 6. Application factory and artifact lifecycle

**BUILD-01 — Build workflow.** Build an environment from a supported base image or an existing artifact, with explicit hardware, budget and installer recipe. Use the same transactional provisioner as section 5. Obtain a verified guest connection. Check OS, architecture, disk space, kernel, virtualization and GPU prerequisites. Run versioned, idempotent install steps with bounded deadlines and redacted logs. Capture if requested.

**BUILD-02 — Installer port.** Methods: `preflight`, `install`, `configure`, `validate`, `prepare_capture`, `restore_finalize`, `discover_endpoints`. Each recipe declares supported OS and architecture, required privileges, secret references, network needs, resource limits, validation criteria and recovery behaviour. Recipes use typed parameters and argument vectors, or reviewed scripts. Agents never get unrestricted shell execution. An unknown prerequisite fails clearly.

**BUILD-03 — Inference snap recipe.** Resolve the configured snap, channel and revision. Install and verify official prerequisites. Configure model, backend and authenticated proxy. Verify GPU and service readiness. Run a small inference request. Record model ID and endpoint. Use official snap documentation or a supplied recipe. Never guess snap configuration keys. The existing Nemotron snapshot is reused as is; its software is never reinstalled.

**BUILD-04 — Anbox Cloud appliance recipe.** Target a dedicated, supported Ubuntu guest. Validate virtualization and GPU requirements and the Ubuntu Pro entitlement. Attach Ubuntu Pro and enable `anbox-cloud` following the verified Canonical procedure [6]. Initialization and validation are version-specific. Do not assume Scaleway is certified, or that cloning a licensed installation is supported. Capture and restore are gated on verified support, entitlement and identity handling. Otherwise ship a reproducible install recipe and report the limitation.

**ART-01 — Capture.** Quiesce the application. Flush storage. Stop the guest when consistency requires it. Remove temporary secrets and machine identity by supported procedures. Create the snapshot. Poll readiness. Register lineage and protection only after verification. Keep the source runtime until the artifact is durably registered. On failure, report and apply the build's explicit cleanup or retention policy.

**ART-02 — Restore.** Create a disposable writable volume from the snapshot, or attach an explicitly retained volume. Enforce exclusive attachment. Never mutate a protected golden snapshot. Finalize guest identity, SSH trust, network and secrets after boot. Use fresh per-deployment credentials where supported.

**ART-03 — Versioning and deletion.** Upgrades create a new artifact; a protected version is never overwritten. Retention pruning is separate from runtime cleanup. It is plan-first, reference-aware and explicitly authorized. Imported and golden artifacts are protected by default. Artifact deletion refuses protected or referenced resources.

---

## 7. FinOps and cost governance

**FIN-01 — Reported consumption.** Retrieve consumption by organization, project, period and category through discovered upstream billing tools. Scaleway documents monthly consumption and a BillingReadOnly permission [4][5]. If the installed server lacks these tools, mark billing as unavailable. Never invent amounts or scrape the console.

**FIN-02 — Three separate figures.** Keep provider-reported amounts, estimated current burn rate, and forecast apart (INV-8). Money uses decimal or integer types with currency, tax treatment, unit quantities, rate provenance, timestamps, coverage and freshness. Never sum currencies. Never double count tax. Label unallocated totals and estimates clearly.

**FIN-03 — Inventory and waste detection.** Inventory running and stopped instances, retained and detached volumes, snapshots and public IPs within the authorized scope. Join catalog ownership, dependency graphs, operation history and available telemetry. Detect possible orphans, expired leases, idle workloads, unneeded retained storage and unattached IPs. Idle needs activity evidence; missing telemetry means unknown, not idle.

**FIN-04 — Cost policies.** Maximum runtime, idle timeout, hourly ceiling per deployment, daily and monthly budget, allowed hardware, retention rules. Verify rates and minimum billing periods before forecasting [7]. Use verified rates when available, otherwise configured rates. If a hard limit cannot be evaluated, fail closed before the expensive mutation. A budget alert is not a provider billing cap; say so.

**FIN-05 — Optimization plans.** `optimize --dry-run` produces a read-only plan: resource IDs, evidence, ownership and dependency checks, savings range, confidence, risks, policy basis and expiry. Applying a plan rechecks every condition. It needs explicit authorization, unless a preconfigured policy authorizes that exact action on that exact owned resource. A recommendation alone never deletes a protected artifact, a foreign resource or an active session.

**FIN-06 — Monitoring.** Monitoring runs only while the CLI, the MCP process, or an explicitly installed worker is alive. There is no implicit daemon. Persist last successful refresh, next due time and incomplete work. Report stale data as stale. A worker uses the same locks and use cases. Budget or idle enforcement is never promised when nothing is running.

**FIN-07 — Views.** `costs` shows actual and estimated totals with currency and period. `optimize --dry-run` shows opportunities. `monitor` shows observations and policy actions. Historical summaries survive deployment deletion.

---

## 8. Inference chat

`scaleway-client chat <environment>` preserves the former `scaleway-chat` behaviour. The reference environment is `nemotron`.

### 8.1 Nemotron reference values

| Item | Value |
|---|---|
| Model ID | `nemotron-3-nano-30b-a3b-q4-k-m` |
| Public Nginx port (chat endpoint) | 8330 |
| Management port (not the chat endpoint) | 8331 |
| Internal backend port | 8332 |
| Base URL | `http://<public-ipv4>:8330/v1` |
| Sampling | temperature 0.7, max_tokens 4096 |
| Auth | separate bearer token, by secret reference |
| Exit policy | keep running |

These are supplied deployment requirements.

### 8.2 Requirements

**CHAT-01 — Connect.** Provision or reuse a `Ready` deployment. Retrieve the verified public IPv4. Build the base URL. Plain HTTP exposes the token and content: it requires `allow_plain_http = true` in the manifest and prints a warning each session. HTTPS with a valid certificate is supported.

**CHAT-02 — Readiness.** Poll `GET /v1/models`. Retry on 503, connection refused and transient timeout. Stop and compensate on 401 or 403. A 200 must list the expected model. Run a small bounded inference smoke test before `Ready`. Show an animated spinner with elapsed time and last status. On a non-TTY, print periodic log lines.

**CHAT-03 — Streaming.** `POST /v1/chat/completions` with `stream=true`, the configured system prompt, history, model and sampling values. The SSE parser handles split bytes and split UTF-8, CRLF, multiline `data`, comments, `[DONE]`, delta and message content, structured errors, finish reasons and usage. Flush output progressively. Bound memory, idle time and total time. Never auto-retry after partial output. Commit only complete responses to history. Cancelling a response does not delete a healthy runtime.

**CHAT-04 — Local commands.** `/help`, `/clear`, `/status`, `/kill`, `/exit`, `/quit` never reach the model.

- `/kill` is the explicit deletion authorization for the owned runtime. It runs scoped, verified cleanup with no second prompt.
- `/exit` and `/quit` keep a healthy runtime by default and print a billing warning. The exit policy is configurable.
- A failed provisioning always compensates, whatever the exit policy.

**CHAT-05 — No prompts.** The chat never asks configuration questions (INV-6). Conversation context and event buffers are bounded.

---

## 9. CLI, local MCP tools and agent skills

### 9.1 CLI

**CLI-01 — Commands.**

```
discover
config validate
env list | show | register | build | capture | deploy | destroy
artifact list | show | restore
instance list | status
cleanup
costs
optimize --dry-run
optimize --apply <plan>
monitor
chat <environment>
mcp serve | list-tools
skills list | install
```

**CLI-02 — Global flags.** `--config`, `--profile`, `--json`, `-v`/`-vv`, `--no-color`.

**CLI-03 — Behaviour.** Read-only commands never provision or mutate. Destructive commands require explicit scope. Errors are stable and machine-readable under `--json`. Progress is sanitized. No LLM is required.

**CLI-04 — Exit codes.** Exit codes are stable and documented in the README. The implementer chooses the numbers. Distinct codes must exist for at least: success; usage or configuration error; capability unsupported upstream; authentication or permission error; capacity exhausted on every candidate; refusal by policy or budget; cleanup incomplete (resources may still bill); ambiguous ownership; interruption.

### 9.2 Local MCP server

**MCP-01 — Contract.** High-level, namespaced tools with strict JSON schemas, structured results, typed errors and operation IDs. Handlers call the same application services as the CLI. The names below are local tools, not upstream tool names. The official Scaleway MCP server stays separately usable.

**MCP-02 — Read tools.** `discover_capabilities`, `validate_connection`, `list_environments`, `get_environment`, `list_resources`, `get_deployment`, `get_operation_status`, `get_consumption`, `estimate_deployment_cost`, `find_idle_resources`, `find_orphaned_resources`.

**MCP-03 — Mutation and workflow tools.** `register_environment`, `build_environment`, `capture_environment`, `restore_volume`, `deploy_environment`, `install_application`, `destroy_environment_runtime`, `cleanup_failed_deployments`, `plan_optimization`, `apply_optimization`, `cancel_operation`.

**MCP-04 — Rules.** Mutations need explicit profile, environment or deployment scope, plus a client request ID. Results carry phase, resource references, warnings and cleanup status, never secrets. Tool descriptions flag destructive and billable actions. Read-only catalog and policy resources are published at stable URIs. No tool forwards arbitrary upstream tools or shell commands.

### 9.3 Skills

**SKILL-01.** Ship versioned `skills/<name>/SKILL.md` for: `scaleway-discovery`, `environment-builder`, `environment-deployer`, `inference-snap-deployer`, `anbox-cloud-deployer`, `snapshot-manager`, `cloud-finops`, `resource-recovery`.

**SKILL-02.** Each skill has frontmatter, prerequisites, discovery steps, exact local tool contracts, planning and authorization, workflow, verification, rollback and examples. No credentials in skills. A skill is guidance, never a way around authorization.

**SKILL-03.** `skills install` copies into a chosen agent directory, only on request, and never overwrites an existing skill. Verify current Claude Code, Codex and Antigravity conventions first. Document MCP registration for Claude Code; for other agents only when verified.

---

## 10. Quality, testing and acceptance

**QA-01 — Rust baseline.** Stable toolchain. Committed `Cargo.lock`. tokio, serde, clap, tracing, an MCP SDK (rmcp is the candidate; its 3.x line is current at writing [8], verify), a SQLite adapter, reqwest with rustls, secrecy, indicatif, and a validated SSH implementation. Typed IDs and errors. Bounded retries with jitter, deadlines, cancellation-aware polling. No blocking terminal or network calls on async executor threads. No `panic!` or `unwrap` on fallible operational paths. Redacted diagnostics.

**QA-02 — Platforms.** Linux and Ubuntu first. macOS where practical.

**QA-03 — No live calls in automated tests.** All tests use fakes: a fake upstream MCP server, mock SSH, mock inference, mock billing.

### 10.1 Test matrix

| Area | Cases |
|---|---|
| Domain | ownership, transitions, artifact protection, compatibility, money, budget, retry and fallback decisions |
| Upstream MCP | negotiation, pagination, schema drift, tool errors, malformed results, lost responses, cancellation, reconnect, scoped credentials, environment isolation, exact arguments, no unintended calls |
| Lifecycle | first GPU succeeds; L40S-1 out of stock then L40S-2 succeeds; both L40S fail then H100 succeeds; H100 incompatible; all fail; non-capacity error stops; partial resources after failed create; lost response; boot, volume, IP and health failure; cancellation; state-write failure; partial cleanup failure; already-absent resources; retained volume and protected snapshot untouched; ambiguous ownership; concurrent processes; restart; no next candidate before verified cleanup; fixed snapshot never mutated |
| Factory | prerequisite failure, idempotent steps, capture consistency, failed artifact creation, registration when ready, version lineage, secret scrubbing, restore finalization, Anbox cloning gate |
| FinOps | actual versus estimated, stale and missing data, currency, unknown rate, budget enforcement, idle-unknown, dependency protection, plan expiry, authorization |
| Chat | split SSE bytes and UTF-8, CRLF and multiline, cancellation, malformed JSON, partial output, history, local commands, `/kill`, `/exit` |
| Parity | CLI and MCP apply the same policy, return structured errors, expose no credentials |
| Security | secret redaction across logs, journal, errors and tool output |

### 10.2 Acceptance gates

| Gate | Criterion |
|---|---|
| AC-1 | Discovery reports actual capabilities without mutation. |
| AC-2 | The Nemotron snapshot deploys through ordered fallback, with verified rollback between attempts (proven with fakes; live run only if authorized). |
| AC-3 | Build, capture and restore work through supported recipes and record provenance. |
| AC-4 | Protected and foreign artifacts cannot be deleted. |
| AC-5 | FinOps separates actual, estimated and stale data; plan/apply enforces ownership. |
| AC-6 | CLI and local MCP use identical policy. |
| AC-7 | Skills install only on request. |
| AC-8 | No live billable test ran without authorization. |

### 10.3 Release gates

```
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
cargo build --locked --release
```

### 10.4 Deliverables

- `README.md`, `AGENTS.md`, `CLAUDE.md`
- `docs/`: `architecture.md`, `upstream-contracts.md`, `security.md`, `lifecycle.md`, `finops.md`, `acceptance.md`, `progress.md`, troubleshooting
- `config.example.toml`, `environments/nemotron.example.toml`
- migrations, skills, tests, CI on locked dependencies and mocks
- install and uninstall scripts that never overwrite configuration and never delete cloud resources implicitly
- guidance for catalog backup, credential-reference migration and safe cleanup before uninstall

Credentials, state and conversations are excluded from Git. Commits stay local; no push without authorization.

### 10.5 Implementation sequence

Discovery and security → catalog and policy → provisioning and recovery → artifact factory → installers → chat → FinOps → MCP tools, CLI polish and skills → acceptance.

---

## 11. Authorization boundaries

| Action | Default |
|---|---|
| Build, test and run with fakes | Always allowed |
| `scw version`, `scw mcp server list-tools`, `list-resources` **without credentials** | Allowed (local introspection) |
| Read-only calls using Scaleway credentials (discovery, inventory, billing reads), through a `read-only=true` upstream session and a profile the owner configured | Allowed. Log each call family in `docs/progress.md`. Secret values are never read, printed or stored by the agent |
| Creating, changing or deleting cloud resources | Needs separate explicit approval, per session |
| SSH into guests, paid inference calls | Needs separate explicit approval |
| `git push`, publishing, remote setup | Needs explicit approval |
| Installing skills into an agent directory | Only on request |
| Writing global `scw` configuration | Never |

---

## 12. Open decisions

| ID | Question | Current default |
|---|---|---|
| OD-1 | Exact upstream tool names, schemas and protocol revision | Resolve by discovery; gate everything else on it |
| OD-2 | How the upstream child receives credentials and ignores global config | `SCW_*` variables plus config isolation; verify |
| OD-3 | Anbox cloning entitlement and identity handling | Recipe only; capture gated |
| OD-4 | Inference snap configuration keys | From official docs or supplied recipe only |
| OD-5 | Billing granularity and hardware rates | Unavailable until discovered or configured |
| OD-6 | A formerly `Ready` runtime found stopped | **Decided:** report with cost exposure; never auto-delete |
| OD-7 | Ownership marker format and tag support | **Delegated** to the implementer within CAT-05 |
| OD-8 | Exit code numbers | **Delegated** to the implementer within CLI-04 |
| OD-9 | `/exit` behaviour | Keep a healthy runtime, warn about billing |

---

## 13. References

1. Scaleway MCP CLI — https://www.scaleway.com/en/developers/cli/mcp
2. Scaleway Instance CLI — https://www.scaleway.com/en/developers/cli/instance
3. Block Storage snapshots — https://www.scaleway.com/en/developers/api/block/snapshot
4. Billing API — https://www.scaleway.com/en/developers/api/billing
5. Billing CLI — https://www.scaleway.com/en/developers/cli/billing
6. Anbox Cloud appliance — https://canonical.com/anbox-cloud/docs/tutorial/installing-appliance/
7. Scaleway billing FAQ — https://www.scaleway.com/en/docs/billing/faq/
8. rmcp on docs.rs — https://docs.rs/crate/rmcp/latest ; rust-mcp-sdk 2.0 notes on MCP 2026-07-28 — https://docs.rs/crate/rust-mcp-sdk/2.0.0

Starting points only, to verify before use: https://github.com/scaleway/scaleway-cli · https://github.com/scaleway/scaleway-sdk-go · https://modelcontextprotocol.io/ · https://docs.rs/ · https://code.claude.com/docs/ · https://github.com/canonical/inference-snap-maker-sdk

**Reference status.** [1] was re-read for this revision. [2]–[7] carry over from v1.0, which states they were consulted on 12 December 2026. [8] comes from a web search for this revision and needs confirmation against the MCP specification.

---

## 14. Changes from v1.0

Fixes to inconsistencies between the two v1.0 documents:

- The spec is now the only source of truth. v1.0 had a spec and a "standalone" prompt that restated it with small differences.
- Nemotron model ID, ports, sampling values and default timeouts now live in the spec (8.1, CFG-03). v1.0 kept them only in the prompt.
- "One attempt per GPU" is now a spec requirement (CFG-03).
- Plain-HTTP chat versus "TLS required unless explicitly accepted": resolved with a manifest flag, so no runtime prompt is needed (SEC-04, CHAT-01).
- Chat, CLI, MCP, skills and quality sections now have requirement IDs.

Additions for you to confirm or reject:

- DISC-02: do not assume an MCP `initialize` handshake.
- DISC-04: read-only upstream session for inventory.
- SEC-02: cleared child environment and isolation from the global `scw` config.
- SEC-03: upstream never started in HTTP mode (default bind is `:8080`).
- 5.1: explicit transition table, including `Destroying → CleanupIncomplete`.
- LIFE-04: failure classification table.

Decisions confirmed by the owner on 12 December 2026:

- LIFE-06 / OD-6: a formerly `Ready` runtime found stopped is reported, never auto-deleted.
- Section 11: read-only calls with Scaleway credentials are allowed during the build. Mutations still need separate approval.
- CAT-05 and CLI-04: the ownership marker format and exit code numbers are left to the implementer, within the stated requirements.
