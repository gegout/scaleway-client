# Lifecycle, ownership and exit codes

## State machine (spec 5.1)

`Planned → Creating → Booting → Networking → Validating → Ready → Destroying → Closed`

Any failure, timeout or cancellation before `Ready` goes to `Compensating`.
Cleanup ends in `Closed` (every owned resource verified absent) or
`CleanupIncomplete`. `CleanupIncomplete` becomes `Closed` when a later
reconciliation verifies absence. Invalid transitions are rejected in
`crates/domain/src/state.rs`. A new attempt starts only when the previous
one is `Closed` (INV-2).

## Provisioning sequence (LIFE-03)

1. Journal the intention.
2. Create the server from the snapshot: stopped, no public IP, marker name.
3. Persist the server ID (memory first, then journal, then catalog).
4. Discover the boot volume, persist it, and label it with the marker.
5. Power on. 6. Wait for running.
7. Allocate a public IP, attached to the server in the same call when
   upstream allows; otherwise attach in a second journaled step.
8. Health: poll `/v1/models`, then a small inference smoke test.
9. Commit `Ready`.

## Ownership marker (CAT-05, decided under OD-7)

| Carrier | Format |
|---|---|
| Resource name | `scwc-<deployment uuid, 32 hex>-<attempt uuid, first 12 hex>` (50 characters). Secondary resources add a suffix: `…-vol0`, `…-restore` |
| Tags | `scaleway-client`, `scwc:deployment=<uuid>`, `scwc:attempt=<uuid>` |

- The name is always written on servers. Boot volumes are renamed right
  after creation when upstream supports it.
- Tags are written only where the discovered schema has a plain `tags`
  array. The v2.68.0 source exposes only `tags.{index}`, so with that
  server the marker is carried by names. `discover` reports this.
- IPs have no name. Their ownership is derived (below).

**Ownership proof = marker and journal together.**

| Marker evidence | Journal record | Verdict |
|---|---|---|
| match | yes | owned |
| match | no | ambiguous: operator needed, never deleted |
| another deployment's marker | any | foreign |
| none | yes, and derived link holds | owned (derived) |
| none | yes, no derived link | ambiguous |
| none | no | foreign |

Derived link: the resource ID came from a journaled mutation of this
attempt (or it is attached to a server proven ours), and inventory does not
show it attached to anything else. A name alone never authorizes deletion.

## Central cleanup (LIFE-05)

Reconcile IDs (memory, catalog, journal, inventory by marker) → verify
ownership → detach retained volumes → stop → delete the server without
cascade → delete generated volumes → delete allocated IPs → poll each until
authoritative absence → verify the protected snapshot still exists.
Independent steps continue when one fails. Anything uncertain keeps its ID
and ends in `CleanupIncomplete`, with cost exposure and the recovery command.

Absence is authoritative only when `get` says not found **and** a successful
list of the scope does not contain the ID.

## Service lifecycle (design v2, section 5)

`discover → estimate → provision → initialize → validate → consume →
suspend → resume → destroy`

A service (`kind = "service"` in the catalog) deploys through the
environment lifecycle above. `crates/application/src/service.rs` compiles
it to an environment and calls `Lifecycle`; it never mutates the cloud
itself. Ownership markers, the journal, hardware fallback, central cleanup
and reconciliation apply unchanged.

| Runtime of | Environment name |
|---|---|
| a deploy in the profile's zone | `svc-<service>` |
| a deploy in another zone | `svc-<service>-<zone>` |
| a resume from a retained snapshot | `svc-<service>-i-<instance, first 8 hex>` |

Each deploy creates a **service instance** (`ServiceInstance`, a
`service.instance` document). Its ID is what `service deploy` returns and
what every other `service` command takes.

### States and transitions

States (`crates/domain/src/service.rs`): `provisioning`, `initializing`,
`ready`, `suspending`, `suspended`, `resuming`, `destroying`, `destroyed`,
`failed`. Invalid transitions are rejected by `ServiceState::transition`.

| From | To | When |
|---|---|---|
| `provisioning` | `initializing` | the environment deployment is `Ready` |
| `initializing` | `ready` | guest reachable, application installed or started, health checks pass |
| `provisioning`, `initializing` | `failed` | any failure; the runtime is destroyed first |
| `ready` | `suspending` | `service suspend`, a capture, or the supervisor |
| `suspending` | `suspended` | the server is stopped (`stop`), or the snapshot is on record and the runtime destroyed (`release`) |
| `suspending` | `ready` | the stop failed; the server still runs |
| `suspending` | `failed` | a capture failed and the server state could not be verified |
| `suspended` | `resuming` | `service resume`, after the budget gate |
| `resuming` | `ready` | started (or redeployed) and healthy |
| `resuming` | `suspended` | the start failed, or the service was not healthy and the server was stopped again (or the new runtime destroyed) |
| `resuming` | `failed` | not healthy, and the server could not be stopped or the new runtime not destroyed |
| any except `destroyed` | `destroying` | `service destroy` |
| `destroying` | `destroyed` | the runtime is verified absent |
| `destroying` | `failed` | cleanup incomplete; `service destroy` can be run again |
| `failed` | `destroying`, `destroyed` | `failed` can only be destroyed |

`suspended` cannot become `failed`: a suspended instance keeps its data
and stays resumable or destroyable.

### Deploy

`service deploy <ref> [--lease-secs N] [--no-reuse]`, under the service
lock:

1. **Reuse.** With `reuse` (the service's `policy.reuse`, or the flag), a
   `ready` instance of the same service version, profile and project is
   returned. Its `last_used_at` is set and its lease is extended, never
   shortened. A **suspended** instance is never resumed silently: the
   result carries a warning with the `service resume` command.
2. **`max_instances`.** Counts every instance that is not `destroyed` or
   `failed`, suspended ones included. At the limit the deploy is refused
   (`policy_refused`, exit 6).
3. **Candidates.** The hardware profile's (or the service's inline)
   candidates, in order, with availability, hourly rate and its provenance
   from product metadata or configured rates.
4. **Budget.** Each candidate passes the service's own ceilings and the
   budget gate. A refused candidate is skipped and recorded in `skipped`
   with stage `budget`; one not offered in its zone with stage
   `availability`; one excluded by the zone rule with stage `zone`. If none
   is left, nothing is provisioned. One reservation is held for the most
   expensive remaining candidate.
5. **Hardware, then zone fallback.** Remaining candidates are grouped by
   zone, in order of first appearance. Inside a zone the environment
   lifecycle tries the hardware candidates in order, with verified cleanup
   between attempts (LIFE-04). When a zone ends in capacity exhaustion (or
   proven incompatibility) the next zone is tried; its candidates are
   recorded with stage `capacity`. Any other failure stops.
6. **Initialize and validate.** Wait for SSH, then the application engine:
   on an image base the full install (recipe, packages, snaps, files,
   containers, steps, start); on a snapshot or artifact base only restore
   finalization and start. Then health checks and endpoint discovery. A
   service without `[ssh]` has no guest step: the runtime is the service.
7. **Ready.** The lease is set from `--lease-secs` or `policy.lease_secs`.

A failure after provisioning destroys the runtime through central cleanup,
marks the instance `failed` and releases the reservation. If that cleanup
is incomplete the error is `cleanup_incomplete` (exit 7).

### The zone rule (INV-7 as amended)

- Zone fallback happens only for a service that boots from an **image
  label** and whose candidates name zones explicitly.
- A **snapshot** or **artifact** base is zonal and is never substituted. A
  service with such a base whose hardware lists zones is refused at
  registration. At launch, a candidate outside the base's zone is skipped,
  never tried.
- A resume from a retained snapshot tries only candidates in the
  instance's zone.
- Plain environments (`env deploy`) never change zone.

### Suspend: two modes

The mode is the service's `policy.suspend_mode`, copied to the instance
when it is created.

| | `stop` (default) | `release` |
|---|---|---|
| What happens | The application's `stop` command (a courtesy; failure is a warning), then the server is stopped through `Lifecycle::suspend_runtime` | Capture preparation on the guest, snapshot through the capture path, the snapshot is recorded on the instance, then the runtime is destroyed through central cleanup |
| Still exists | Server (stopped), volume, public IP | The snapshot only |
| **Still bills** | **Volume and public IP** | **Snapshot storage** |
| Compute bills | No | No |
| Deployment record | Stays `Ready`; reconciliation reports the server as `suspended`, not as degraded | `Closed`; the instance has no deployment |
| Needs | — | `[capture] supported = true` in the application; refused before anything changes otherwise |

`Lifecycle::suspend_runtime` and `resume_runtime` journal the intent, call
the provisioner, journal the outcome, and verify the state by an
authoritative read. An ambiguous answer is settled by that read, not by
repeating the mutation. A stopped server without a suspended instance is
still reported as `stopped` (OD-6).

Failure cases of a `release` suspend:

- The snapshot fails and the server still runs: the instance is `ready`
  again.
- The snapshot fails and the server is stopped: the instance is
  `suspended` in place, with its volume and IP (they still bill).
- The snapshot succeeds and the runtime cannot be fully destroyed: the
  instance is `suspended`, the snapshot is retained and safe, the error is
  `cleanup_incomplete`. The next resume, destroy or `cleanup` finishes it.

A second `release` suspend keeps the earlier snapshot
(`superseded_artifacts`). It still bills and is deleted only by
`service destroy --delete-retained`.

A retained snapshot is a managed, **unprotected** artifact, so that an
explicit `--delete-retained` can delete it through the artifact deletion
path. While an instance that is not `destroying` or `destroyed` retains
it, that path refuses to delete it: the instance is a reference.

### Resume

`service resume <instance>` is billable: the budget gate runs first and a
refusal leaves the instance `suspended`.

| Situation | Path |
|---|---|
| The instance has a `Ready` deployment (`stop` mode) | `resume_runtime` starts the server; wait for SSH; restore finalization, application start, health checks |
| No runtime, a retained snapshot (`release` mode) | A new deployment from the snapshot, in the instance's zone, with hardware fallback there; then start and health checks. No install runs |
| A leftover runtime that is not `Ready` | It is cleaned through central cleanup first, then the snapshot path |
| No runtime and no snapshot | Refused; destroy the instance |

After a resume the lease is set from `policy.lease_secs`.

### Leases

- An instance has `lease_expires_at`, set at `ready` from `--lease-secs`
  or `policy.lease_secs` (1 second to 90 days). No value: no lease.
- `service renew <instance> [--secs N]` sets the lease to N seconds from
  now. It works in every state except `destroying`, `destroyed` and
  `failed`.
- An expired lease changes nothing by itself. The **supervisor** suspends
  the instance at its next tick, in the instance's suspend mode. It never
  destroys it.
- `service status` shows `lease_expired` and `lease_remaining_secs`.

### Idle

Idle is decided by `Services::idle_state`:

| Result | When |
|---|---|
| `active` | A use was recorded within `idle_timeout_secs`, or the application's idle probe says busy |
| `idle` | No recorded use for `idle_timeout_secs`, and the idle probe (if the application has one) agrees |
| `unknown` | The instance is not `ready`; the service sets no `idle_timeout_secs`; or the probe could not run |

A use is recorded (`last_used_at`) by `service exec`, every `service job`
command that contacts the guest (start, status, logs, cancel, remove),
upload, download, tunnel, `service status --touch`, and a reuse by
`service deploy`. `chat` does not record a use on a service instance. The
supervisor suspends only `idle`; `unknown` is reported and left alone.

### Concurrency

Every write of an instance document happens under one lease lock per
service name (`svclock-<service>`). `max_instances` and reuse are decided
under it, so two concurrent deploys of a service limited to one instance
share one runtime (with reuse) or the second is refused. A runtime that
belongs to a service instance is never reused by a plain environment
deploy. Budget concurrency caps are decided under the budget lease.

### Destroy

`service destroy <instance> [--delete-retained]`:

- Destroys the runtime through central cleanup and verifies absence:
  server, generated volume, public IP.
- **Keeps** every snapshot the instance retained, and lists each as still
  billing with the command that deletes it.
- With `--delete-retained`, also deletes the retained snapshots, newest
  first, through the artifact deletion path. One that cannot be deleted is
  reported as kept.
- Keeps registered artifacts built or captured from the instance, the
  instance document (state `destroyed`; `service list --all` shows it),
  the audit log and local job records.
- Works without the service definition: only the instance and its profile
  are needed.

### Artifacts: build and capture

| Command | What it does |
|---|---|
| `artifact build <service>` | The service must boot from an image label, have an application, and that application must support capture. Budget gate; deploy from the clean image (never reusing an instance); install; health checks; capture; register the artifact with provenance (application, version, validated hardware, health evidence). The build runtime is destroyed unless `--keep-runtime`, in which case it is brought back to `ready`. If the capture fails the build runtime is destroyed |
| `artifact capture-service <instance>` | Budget gate (snapshot storage). The instance must be `ready` and healthy now. The server is stopped for the snapshot and started again afterwards. If it does not come back the artifact is still registered and the result carries a warning |

Artifacts from these commands are protected unless `--unprotected`. A
service uses one with `[base] artifact = "<id>"`; independent instances
can then boot from the same artifact.

### After a crash

A process that dies mid-operation leaves the instance in `provisioning`,
`initializing`, `suspending`, `resuming` or `destroying`. Each supervisor
tick finds those whose service lock is free:

| Found | Runtime evidence | Result |
|---|---|---|
| any except `resuming` | provably absent (no linked deployment and no unowned open deployment of the service, or the linked deployment is `Closed`) | marked `failed`; recover with `service destroy <instance>` |
| `suspending` | may exist | reported; run `service suspend <instance>` again |
| `resuming` | any | reported, never marked failed; run `cleanup`, then `service destroy <instance>` |
| `destroying` | any | reported (or marked `failed` when provably absent); run `service destroy <instance>` again |
| `provisioning`, `initializing` | may exist | reported; run `cleanup`, then `service destroy <instance>` |

Nothing is deleted by this pass. A missing deployment record proves
nothing (LIFE-07) and counts as "may exist".

An instance left in `resuming` cannot be resumed again: no command moves
it back to `suspended`. It can only be destroyed. Its retained snapshot is
kept by `service destroy` (without `--delete-retained`) and stays a
registered artifact.

## Failure classes (LIFE-04)

Capacity and proven candidate-specific incompatibility try the next
candidate, after verified cleanup. Everything else stops. Unknown or
ambiguous errors reconcile, compensate and stop.

## Limits of the guarantee (LIFE-07)

SIGINT and SIGTERM before `Ready` cancel new work and run bounded cleanup.
**No cleanup guarantee holds across SIGKILL, a power or network outage, or a
lost machine.** The journal keeps the evidence; the next run reconciles
before any new work. A missing local database never proves that nothing
exists: marked resources without a record block provisioning and are never
adopted.

## Exit codes (CLI-04, decided under OD-8)

| Code | Kind | Meaning |
|---|---|---|
| 0 | — | success |
| 1 | `failure` | any other failure |
| 2 | `usage` | usage or configuration error |
| 3 | `capability_unsupported` | capability unsupported upstream, or a gated step |
| 4 | `auth_permission` | authentication or permission error |
| 5 | `capacity_exhausted` | capacity exhausted on every candidate |
| 6 | `policy_refused` | refused by policy or budget |
| 7 | `cleanup_incomplete` | cleanup incomplete: resources may still bill |
| 8 | `ambiguous_ownership` | ambiguous ownership: operator action needed |
| 9 | `busy` | another process holds the lock or lease |
| 130 | `interrupted` | interrupted or cancelled |

Under `--json`, errors are `{"error": {kind, class, message, remaining,
cost_exposure, recovery}, "exit_code": n}`.
