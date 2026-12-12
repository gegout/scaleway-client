# FinOps

## Three separate figures (FIN-02, INV-8)

| Figure | Source | Label |
|---|---|---|
| Provider-reported | upstream billing tool, verbatim | `provider_reported` |
| Estimated burn rate | running deployments × hourly rate | `ESTIMATE` |
| Forecast | burn rate × hours | `FORECAST` |

They are never added together. Money is a decimal with currency and tax
treatment; currencies and tax treatments are never summed. Totals are one
per currency. Amounts without a project are labelled unallocated.

## Rates

1. A verified rate from provider product metadata (`hourly_price`), when
   the upstream tool exposes it.
2. Otherwise a rate configured under `[policy.cost.rates]` or the
   environment's `[cost.rates]`, labelled "configured".
3. Otherwise unknown. Unknown is never shown as zero.

Check current prices and minimum billing periods before relying on a
forecast. `costs`, `monitor` and `optimize` estimate compute only. Budget
usage also estimates volumes and public IPs when a rate is configured
(see "Storage rates" below).

## Billing availability (FIN-01)

If the installed server has no usable billing tool, or the key lacks
BillingReadOnly, `costs` says "unavailable" with the reason. Nothing is
invented and the console is never scraped. When a refresh fails, the last
successful read is shown and marked stale.

## Policies (FIN-04)

`max_runtime_secs`, `idle_timeout_secs`, `hourly_ceiling`, `daily_budget`,
`monthly_budget`, `allowed_hardware`. A hard limit that cannot be evaluated
(unknown rate, unknown spend, mismatched currency) refuses the launch
before the expensive mutation. **A budget is a local check, not a provider
billing cap.**

## Waste detection (FIN-03)

Stopped runtimes, runtimes over `max_runtime_secs`, unattached IPs,
detached volumes, marked resources without a record, artifacts beyond
retention, operations that went quiet. Idle needs activity evidence; there
is no telemetry source for plain environments, so their idle state is
reported as **unknown, not idle**, with no action. Service instances have
a defined idle rule (`docs/lifecycle.md`, "Idle"); the supervisor applies
it. The planner never proposes to destroy the stopped runtime of a
suspended service instance.

## Plans (FIN-05)

`optimize --dry-run` writes a read-only plan: resource, evidence,
ownership, saving when known, confidence, risks, policy basis, expiry (15
minutes). `optimize --apply <plan> --yes` rechecks every condition, applies
only what still holds on the same owned resource, and runs through the
same ownership-checked cleanup and artifact gates. A plan is applied once.
Foreign and ambiguous resources never get an action. No preconfigured
auto-authorization exists.

## Monitoring (FIN-06)

`monitor` runs one pass; `monitor --watch` repeats while the process is
alive. There is no implicit daemon. Enforcement is the supervisor's job
(below): an explicit process the owner starts. Last success, next due time and incomplete work
are persisted; stale data is reported as stale. Budget or idle enforcement
is not promised when nothing is running.

## Budgets (design v2, section 7)

A budget policy is a `kind = "budget"` manifest (`catalog/budget-project-default.toml`),
stored with `budget set <file>`. There is one policy per scope; setting it
again replaces it. Code: `crates/domain/src/budget.rs` (pure decision),
`crates/application/src/budget.rs` (`BudgetEngine`).

| Element | Values |
|---|---|
| Scope | `account`, `project`, `agent:<name>`, `service:<name>`, `deployment:<id>` |
| Window of a limit | `hour`, `day`, `week`, `month` (UTC calendar; a week starts on Monday), `deployment` (the whole life of what the scope covers) |
| Caps without money | `max_instances`, `max_gpus`, `allowed_hardware`, `max_hourly_price` |
| Thresholds | `warn` 0.7, `throttle` 0.9, `hard_stop` 1.0 (fractions of a limit; defaults) |
| Actions | `notify`, `reject_new`, `cheaper_hardware`, `reduce_concurrency`, `suspend_idle`, `stop_running`, `release_runtime` |
| `reserve_hours` | Hours of spend a reservation holds when a request does not say how long it runs. Default 1 |

Which scopes a request touches: always `account` and `project`; a service
operation adds `service:<name>`; an agent actor adds `agent:<name>`. Every
policy whose scope is touched is evaluated and the strictest decision wins.
A `project` policy therefore covers every agent.

### The three figures of a budget

Per scope and window, never merged (`UsageFigures`):

| Figure | What it is | When it is absent |
|---|---|---|
| **reported** | Provider billing, verbatim. Delayed | Always, except for scope `project` or `account` and window `month`. Billing is reported per month, for the project or the organization only |
| **estimated** | ESTIMATE. Hourly rate × compute time inside the window, plus volumes and public IPs when a rate is configured. For a service instance, suspended time is not counted as compute | When nothing with a known price ran |
| **projected** | FORECAST. `estimated` + current hourly burn rate × time left in the window | For the `deployment` window (it has no end) |

Next to them: `reserved` (open reservations), `burn_rate_hourly`,
`incomplete` (what the figures leave out; informational) and `blocking`
(spend that exists but cannot be counted).

A decision uses `max(reported, estimated) + reserved + the request`.
Currencies and tax treatments are never converted or mixed: an amount in
another currency is listed under `blocking`.

**What the estimate leaves out.** Egress, always. Snapshot storage that
already exists, always (a snapshot rate is used only to price a new
capture). Volumes and IPs when no rate is configured. Each gap is listed in
`incomplete`.

### The gate

`BudgetEngine::authorize` runs before every cost-generating operation:
service deploy and resume, environment deploy and build (`env deploy`,
`env build`, `instance create`, `chat`), capture, volume restore, artifact
build, and every delegated upstream call that can start billing (creates,
start-like actions on `instance` and `block`, an `instance server` update
that names a commercial type, a volume update with `size` or `perf-iops`).
The delegation gate also refuses a billable call while a previous cleanup
is unresolved (INV-2).

Not gated, on purpose: suspend, destroy, and the snapshot a `release`
suspend creates. They reduce spend, and a budget must never prevent a
suspend.

Checks, in order, per policy (`evaluate`):

1. `allowed_hardware`.
2. `max_hourly_price` against the request's hourly rate. Unknown rate:
   rejected.
3. `max_instances`, `max_gpus` against what runs **plus open
   reservations**.
4. Each monetary limit: request cost = rate × hours (`expected_hours`, or
   else `reserve_hours`, capped at the length of the window). Unknown
   price, unknown spend so far (`blocking` not empty) or another currency:
   rejected. Fail closed.

| Decision | Meaning | Audit `decision` |
|---|---|---|
| `allowed` | Below every threshold | `allowed` |
| `warned` | At or above `warn`, or the request has an unpriced storage part | `warned` |
| `throttled { actions }` | At or above `throttle`; the request may proceed | `throttled` |
| `rejected { reason }` | The request would exceed a limit, breaks a cap, cannot be evaluated, or the policy's throttle actions contain `reject_new` and `throttle` is reached | `rejected` |

A request may bring usage exactly to `hard_stop`; it is rejected when it
would go above. Usage that already sits on `hard_stop` rejects new spend.
A rejection is the error `policy_refused`, exit code 6, with the recovery
`scaleway-client budget status`. Without any policy the decision is
`allowed`, and it is still audited. A decision that cannot be written to
the audit table is not handed out.

`service estimate` and `resource manage --dry-run` use `preview`: the same
decision, read only, with no reservation and no audit entry. It can be
stale by the time the real gate runs.

**Service candidates.** Before the policy gate, a service's own ceilings
apply per candidate: the hardware profile's `max_hourly_price`, the
service's `[budget] max_hourly_price`, and `max_cost_per_deployment`
(rate × lease or `max_runtime_secs`). A candidate refused by a ceiling or
by any budget policy is skipped and recorded, like a capacity failure. If
none is left the deploy fails with `policy_refused` and nothing is
provisioned.

**Environments.** `env deploy` and `env build` send one request that names
the first candidate and carries the highest known rate of all candidates.
One unknown rate makes the price unknown. Rates are looked up only when at
least one policy exists.

### Reservations

Between the gate and the moment the new spend shows up in the estimate, a
**reservation** holds the request against its budgets
(`budget.reservation` documents).

- Service deploy and resume use `authorize_and_reserve`: decision and
  reservation under one budget lease, so two callers cannot both take the
  last room under a limit. A deploy reserves for the most expensive
  candidate that passed, so whichever the fallback selects is covered.
- The reservation counts towards monetary limits and towards
  `max_instances` and `max_gpus`.
- It is released when the instance carries its deployment and rate (the
  estimate now sees the spend), or when the operation fails.
- **Expiry.** A reservation expires `2 × reserve_hours` after it was made
  (2 hours by default). Expired reservations stop counting at once and are
  deleted when the next reservation is made or at the next supervisor tick. A crash therefore
  cannot leak one forever.
- **After a crash.** The supervisor does not wait for the expiry: when it
  settles an interrupted instance of a service, it releases the open
  `service.*` reservations of that service
  (`release_orphaned_reservations` in `service.rs`). It does so under the
  service lock, so a live deploy or resume is never affected. Test:
  `sup_a_crashed_deploy_s_reservation_is_released_when_its_instance_is_settled`.
- Environment deploys, captures, restores and delegated calls are
  authorized but take no reservation.

### Thresholds and actions

`assess` gives each policy a level: the highest level any of its limits
reached. Exceeding `max_instances` or `max_gpus` counts as `throttle`. A
limit that cannot be evaluated counts as `warn` and rejects new spend.

| Level | Actions applied |
|---|---|
| `ok` | none |
| `warn` | `notify` |
| `throttle` | the policy's `actions.throttle` (default `["notify"]`) |
| `hard_stop` | the policy's `actions.hard_stop` (default `["notify", "reject_new"]`); new spend is rejected whatever the list says |

| Action | Effect | Who applies it |
|---|---|---|
| `notify` | A `notification` document; once per policy, window and level | supervisor |
| `reject_new` | New spend in the scope is rejected | the gate, at request time |
| `cheaper_hardware` | **None today.** It is accepted in a policy and reported by the supervisor, but candidate order is not changed. `service estimate` shows `cheapest_allowed` | — |
| `reduce_concurrency` | Suspends instances above `max_instances`: idle ones first, then the least recently used | supervisor |
| `suspend_idle` | Suspends `ready` instances in scope that are idle. Unknown idle state: reported, not suspended | supervisor |
| `stop_running` | Suspends every `ready` instance in scope, in its own suspend mode, and stops the server of plain environment deployments in scope | supervisor |
| `release_runtime` | Only where the policy lists it. For instances that are suspended in place or idle: snapshot first, then destroy the runtime. The snapshot is kept | supervisor |

Actions run in a fixed order, whatever order the policy lists: notify,
reject_new, cheaper_hardware, reduce_concurrency, suspend_idle,
stop_running, release_runtime. No action deletes a snapshot, a volume kept
by policy, a registered artifact or a foreign resource.

## Storage rates

`[policy.cost.storage]` in `config.toml`:

```
[policy.cost.storage]
volume_gb_month   = { amount = "<price per GB and month>", currency = "EUR" }
snapshot_gb_month = { amount = "<price per GB and month>", currency = "EUR" }
ip_hour           = { amount = "<price per hour>", currency = "EUR" }
```

- Every key is optional. There are **no built-in values**: the operator
  writes current prices. All rates must use one currency. The section is
  refused in an environment manifest.
- A monthly price is prorated per hour as `price × GB / 730`
  (`HOURS_PER_MONTH = 730`, that is 365 × 24 / 12). A GB is 10⁹ bytes.
  This is a convention of the estimate, not a provider billing rule.
- Used for: pricing a capture (`snapshot_gb_month`) or a volume restore
  (`volume_gb_month`) at the gate, when the size is known; the residual
  cost of volumes (sizes read from inventory) and public IPs in the usage
  estimate.

**Compute fails closed, storage is warned.** An unknown compute price
under a monetary limit rejects the operation. Storage is different:
without a rate, or without a known size, a capture or a restore is
evaluated at zero and the decision is `warned` with "snapshot/volume
storage is not estimated: no storage rate configured" (or "the size is not
known"), in the decision, the status and the audit entry.

## The supervisor

`supervisor once [--dry-run]` runs one tick. `supervisor run [--interval
SECS]` repeats it (default 300 s, 10 to 86 400). `supervisor install`
writes a systemd user unit and starts nothing. The supervisor is the only
thing that enforces budgets, leases, idle timeouts and `max_runtime_secs`
on what already runs. Code: `crates/application/src/supervisor.rs`.

**Lease.** One global lease (`supervisor/global/supervisor`). A single
tick holds it for the tick; `supervisor run` holds and renews it for the
whole run. A second tick or loop gets exit code 9 and does nothing. If the
loop loses the lease (the host slept) it takes it again or stops; it never
runs unlocked. A failing tick is recorded and retried with a growing
delay; it does not end the loop.

**One tick, in order:**

1. Drop notification markers whose window is over.
2. Reconcile in **observe** mode for the profile's scope. Unresolved
   cleanups, ambiguous resources and possible orphans are reported with
   the command to run. Nothing foreign or ambiguous is cleaned.
3. Find service instances a crashed process left in `provisioning`,
   `initializing`, `suspending`, `resuming` or `destroying` (their service
   lock is free). One is marked `failed` only when no runtime can exist
   for it, and never when it was `resuming`. Everything else is reported
   with its recovery command. Orphaned reservations of that service are
   released. Nothing is deleted.
4. Expire reservations.
5. Evaluate every policy and apply the actions of its level, **most
   specific scope first**: deployment, service, agent, project, account.
   An instance handled once in a tick is not handled again.
6. Independent of budgets, for each remaining `ready` instance: suspend
   when its lease expired; else when it ran longer than the service's
   `max_runtime_secs`; else when it is idle past `idle_timeout_secs`.
   Unknown idle state: reported, no action.

The supervisor suspends. It destroys a runtime only for `release_runtime`,
and then it snapshots first. It never deletes a retained snapshot.

**Notifications and their dedup.** Agents read notifications with
`budget status` / `budget_status`; operators with `budget notifications`.
To keep a 5-minute loop from repeating itself:

| Notification | Sent |
|---|---|
| A policy reached a level | Once per policy scope, window, level and window start. A level reached without a monetary limit (concurrency): once per day |
| An action was applied | Every time (it happens once) |
| An action failed | Once per action and target per UTC day; the failure is still audited every tick |
| An interrupted instance | Once per instance and state per UTC day |

**Audit.** Every action is an audit entry `supervisor.<action>` with
`done` or `failed`.

**Status.** `supervisor status` and `budget status` say plainly whether
enforcement runs. The status is `stale` when the last real tick is older
than twice the loop interval (at least 60 s), or 900 s when no loop
interval is known. A dry run does not count as a tick. The message then
reads "budgets are only enforced while the supervisor runs; it is NOT
running now".

**Scope of one supervisor.** A tick works with one profile (the default,
or `--profile`): reconciliation and the `project` scope are that
profile's. Run one supervisor per profile that needs enforcement. The
lease is global, so they must not tick at the same moment.

## Limits of what a budget can promise

These four lines are shown with every `budget status`:

1. Provider billing is delayed: the reported figure lags behind real usage.
2. Storage, public IPs and egress keep billing while compute is stopped.
3. Enforcement works only while the supervisor runs.
4. Scaleway has no hard spending cap: a budget is a control loop, not a
   guarantee.

In addition:

- The gate decides on **estimates**. They use product metadata or
  operator-configured rates, a local clock and local records. Minimum
  billing periods and price changes are not modelled.
- Between two ticks nothing is enforced. Overshoot is bounded by burn rate
  × tick interval, plus anything started outside this client.
- Resources created outside this client, or by delegated calls with a
  price this client cannot know, are not in the estimate. They appear only
  in the delayed `reported` figure, and only for the project or account
  month.
- A suspend can fail (the provider refuses, the snapshot fails). The
  supervisor reports it and tries again at the next tick.
- GPUs of plain environment deployments are not counted towards
  `max_gpus`; instances are.
