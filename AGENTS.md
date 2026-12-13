# AGENTS.md — permanent rules for scaleway-client

`docs/SPEC.md` is the single source of truth for behaviour. Requirement IDs
(`DISC-02`, `LIFE-05`, …) are stable: cite them in tests, comments and
`docs/acceptance.md`. `docs/design-v2.md` is the contract of the second
build (catalog, services, budgets, guest execution, delegation, agent
integration). It wins over the spec on the points its section 2 lists, and
its section 11 records where the code deliberately differs from it.

## Layer rule

Domain ← application (use cases and ports) ← adapters ← composition root.

| Crate | Layer | May depend on |
|---|---|---|
| `scwc-domain` | domain | nothing in the workspace; no transport, database, SDK or UI crate |
| `scwc-application` | application + ports | `scwc-domain` |
| `scwc-adapters-scaleway`, `scwc-adapters-local`, `scwc-installers`, `scwc-inference`, `scwc-mcp-server` | adapters | `scwc-domain`, `scwc-application` |
| `scaleway-client` (crates/cli) | composition root | everything |
| `scwc-test-support` | tests only | everything except the CLI |

`crates/cli/tests/dependency_rule.rs` enforces this with `cargo metadata`.
The CLI and the local MCP server call the same `App` methods
(`crates/application/src/app.rs`, `app_services.rs`, `app_budget.rs`).
Neither holds policy. `crates/mcp-server/src/shared.rs` only builds facade
requests for both.

Version 2 added no crate. Where its subsystems live:

| Subsystem | Domain (pure types and rules) | Application (use case) | Adapter |
|---|---|---|---|
| Catalog | `domain/src/catalog.rs` | `catalog.rs` (`Catalog`, port `ManifestIo`) | `adapters-local/src/manifest.rs` (TOML, files) |
| Service lifecycle | `domain/src/service.rs` | `service.rs` (`Services`), `lifecycle/runtime.rs` (suspend, resume) | — |
| Applications on a guest | `domain/src/catalog.rs` (`ApplicationDef`) | `apps.rs` (`AppEngine`) | `scwc-installers` (recipes) |
| Guest execution | — | `guest.rs` (`GuestService`), `guest/job-helper.sh` | `adapters-local/src/ssh.rs` |
| Budgets | `domain/src/budget.rs` (`evaluate`, `assess`) | `budget.rs` (`BudgetEngine`) | — |
| Supervisor | — | `supervisor.rs` (`Supervisor`) | `cli/src/commands/supervisor.rs` (systemd unit) |
| Upstream delegation | — | `delegate.rs` (`Delegation`, `MutationGate`), `gate.rs` (`BudgetGate`) | `adapters-scaleway/src/adapter.rs` (`UpstreamGateway`) |
| Agent integration | — | — | `cli/src/agents.rs` |
| Android test environment (Anbox) | — | `anbox.rs` (device profile, hardware selection, APK pre-check, record), `app_anbox.rs` (facade) | `scwc-installers` (`anbox_arm64.rs`, guest helper `anbox_arm64/scwc-anbox.sh`, viewer), `mcp-server/src/anbox_io.rs` (config file, ZIP entries), `cli/src/commands/anbox.rs` |
| Inference snap appliance builder | — | `inference_build.rs` (manifest, record, `Lifecycle::validate_appliance`), `inference_snaps.rs` (documented snaps and ports), `app_inference.rs` (facade) | `scwc-installers` (`inference_appliance.rs`), `cli/src/commands/inference.rs` |

The application crate may not parse TOML or read files: that is why
manifest I/O is a port. Storage is still SQLite: JSON documents in the
`documents` table plus the append-only `audit` table of migration `0002`.
Never edit a shipped migration; add a new one. See `docs/architecture.md`.

## Invariants (spec 1.5, as amended by design v2 section 2)

| ID | Invariant |
|---|---|
| INV-1 | No failed deployment is abandoned when cleanup is possible. |
| INV-2 | No new provisioning while a previous cleanup is unresolved. This includes billable delegated calls. |
| INV-3 | A protected artifact or a foreign resource is never deleted or mutated. A snapshot retained by a service instance is never deleted without an explicit flag. |
| INV-4 | No guessed upstream tool names or schemas. Delegation uses only tools that discovery returned. |
| INV-5 | No secrets in logs, state, journal, audit, skills or agent responses. One exception, requested by the owner on 13 December 2026: the API key this client generates for an inference snap appliance is returned to whoever asked for that appliance (`App::inference_access`). It is still never written to the state database, the journal, the audit trail, a log or a stored operation result. |
| INV-6 | No interactive configuration prompts at runtime. |
| INV-7 | Zone fallback only for a service that lists zones explicitly and boots from an image label. A snapshot or artifact base is zonal and is never substituted. Plain environments never change zone. |
| INV-8 | Estimated costs are never presented as provider-reported costs. Reported, estimated and projected figures are never merged. |
| INV-9 | Unsupported features fail explicitly. Nothing fakes a success. |

Version 2 also changed three spec rules:

- **MCP surface (MCP-02/03).** The local server has 55 tools: the 22 of the
  spec, the 22 of design v2 section 9 and the 6 `inference_snap_*` tools of the
  appliance builder (`docs/inference-appliance.md`) and the 5 `anbox_*`
  tools of the Android test environment (`docs/anbox.md`). Add a tool only with its facade
  method, its strict schema and a parity test.
- **Guest commands.** They run only on the guest of a deployment this
  client owns (`Services::ready_target`, `Lifecycle::exec`). Nothing a
  guest prints is executed locally.
- **Upstream delegation.** It goes only through `Delegation::manage`:
  policy → schema validation → ownership → budget gate → call → sanitized
  result. There is still no "call any tool" path around it.

How the code keeps them:

- **Cleanup cannot be skipped.** `Lifecycle::provision` returns a `Result`;
  its only caller reacts to `Err` by calling `cleanup_attempt`. An early `?`
  inside `provision` therefore cannot skip compensation. Do not add a second
  caller, and do not mutate the cloud outside that structure.
- **Cleanup never errors.** `cleanup_attempt` returns a report. State is
  cleared only after an authoritative read shows absence.
- **Ownership is marker and journal together.** See `docs/lifecycle.md`.
  A resource created through delegation is owned by its
  `delegated.resource` record.
- **Runtime cleanup cannot delete a snapshot.** `CloudProvisioner` has no
  such method; `SnapshotDeleter` is a separate port and a separate upstream
  session.
- **Upstream contracts are checked at runtime.** `contract.rs` states what
  the adapter expects; nothing is used unless the discovered schema agrees.
  Fixtures that were not recorded from a real server are labelled SYNTHETIC.
- **The service layer never mutates the cloud itself.** `service.rs`
  compiles a service to an environment and calls `Lifecycle`. Keep it so:
  markers, journal, fallback and cleanup then apply unchanged.
- **Every cost-generating operation passes `BudgetEngine::authorize`**
  (or `authorize_and_reserve`) before anything is created or restarted:
  service deploy and resume, environment deploy and build, capture, volume
  restore, artifact build, billable delegated calls, and every billable
  step of an inference appliance build. A new billable path
  must call it too. The one deliberate exception is the snapshot of a
  `release` suspend, which reduces spend and is not gated.
- **Delegated mutations pass `MutationGate`.** `Delegation::run` calls
  `authorize` before and `record` after every non-read call. The production
  gate is `BudgetGate` (`gate.rs`): INV-2 check, then the spend gate, then
  an audit entry.
- **Suspend and resume are journaled lifecycle methods.**
  `Lifecycle::suspend_runtime` and `resume_runtime` write intent, call,
  write outcome, then verify by an authoritative read. Do not stop or start
  a server any other way.
- **Retained data is kept.** `service destroy` deletes retained snapshots
  only with `delete_retained`. The supervisor suspends; it never deletes a
  snapshot, a registered artifact or anything foreign.
- **A generated API key leaves in one place.** Reports are stored by
  `run_op` without the key; `inference_build`, `inference_capture` and
  `inference_deploy` add `access` after `run_op` returned, from the key
  store (`CredentialStore::generate`, reference `generated:<name>`). Do not
  put a key into anything `run_op`, `appliance_save` or the audit writes.
- **The public port of an appliance is not configurable.** 443 for HTTPS,
  80 for plain HTTP (`InferenceManifest::public_port`).
- **Snap facts come from the documentation or from the snap.** The
  registry in `inference_snaps.rs` holds only what the inference snaps
  documentation states (names, ports). Engines and model identifiers are
  read from the installed snap; never add a guessed one.
- **Estimates are information.** `estimates.rs` and the estimates file
  (`docs/estimates.md`) give expected durations and costs before a run and
  record durations after it. They never gate a run, never replace the
  budget engine, and are always labelled as estimates (INV-8). Only a
  successful run that really ran is a sample.
- **The Anbox appliance listens on a stable private address.** Every
  Anbox service binds `10.171.171.1` on a dummy interface (given to
  `init --preseed`); only HTTPS 443 and the WebRTC ports are published,
  by address-agnostic nftables rules. That is what makes its snapshot
  restorable on another machine, and what keeps AMS, NATS, the gateway,
  LXD and ADB off the public address. Do not initialise it on the public
  address, and do not publish another port.
- **A browser link is a secret that is handed out, like a generated API
  key.** `App::anbox_open` builds it after the operation result was
  stored; it is in no record, journal or log.
- **Secrets travel by reference.** Manifests, requests, documents and audit
  entries hold `file:` or `keyring:` references. Values are resolved at run
  time and reach the guest in a file of mode 0600, never on a command line.
- **Instance documents are written under the per-service lease lock.**
  Budget decisions and reservations are made under the budget lease.

## Authorization (spec 11)

| Action | Rule |
|---|---|
| Build, test, run with fakes | Allowed |
| `scw version`, `scw mcp server list-tools`, `list-resources` without credentials | Allowed if `scw` is installed |
| Read-only Scaleway calls through a `read-only=true` session and an owner-configured profile | Allowed; log each call family in `docs/progress.md` |
| Creating, changing or deleting cloud resources (including `service deploy`, `resume`, `suspend`, `destroy`, `artifact build`, `inference-snap build`, `capture`, `deploy`, `destroy`, `anbox prepare`, `run`, `stop`, `destroy`, `resource manage`, a real supervisor tick); SSH to guests; paid inference | Not allowed without separate, explicit owner approval, per session |
| `git push`, publishing, adding remotes | Not allowed without approval |
| Installing skills into an agent directory; `agent install`; `supervisor install` | Only on request |
| Writing `~/.config/scw`, `scw init`, `scw config set`; writing `~/.claude.json` | Never |

Never print, copy or store a secret value. Never ask for one to be pasted.
Never claim live validation that is not recorded in
`docs/live-validation.md` or `docs/progress.md`.

## Engineering rules

- Stable Rust, committed `Cargo.lock`, the four release gates in
  `docs/SPEC.md` 10.3.
- No `panic!`, `unwrap` or `expect` outside tests (workspace lints deny them).
- No blocking I/O on async executor threads.
- Subprocesses use argument vectors. No shell strings. On a guest the only
  shell text the client sends is fixed (`RUN_WRAPPER`, `TCP_PROBE`,
  `job-helper.sh`) or the operator's own script on stdin or in a file.
- Never weaken or delete a test to make it pass.
- All automated tests use fakes (QA-03).
