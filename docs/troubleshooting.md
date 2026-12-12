# Troubleshooting

| Symptom | Meaning | What to do |
|---|---|---|
| Exit 7, `cleanup_incomplete` | Some resource could not be verified absent. It may still bill | Run the printed recovery command (`scaleway-client cleanup`). Read `remaining` and `cost_exposure` |
| Exit 8, `ambiguous_ownership` | A resource carries a marker without a local record, or a marker of another deployment | Inspect with `cleanup --dry-run` and `instance list`. It is never adopted or deleted automatically. Decide by hand |
| Exit 6 "was Ready and is now stopped" | A runtime was stopped outside the tool (OD-6) | `env destroy <env> --deployment <id>`, or start it yourself |
| Exit 3 on deploy | The installed `scw` lacks an operation, or its schema drifted | `discover` shows which one and why. See `docs/upstream-contracts.md` |
| Exit 3 on build, "gated" | A recipe step is not verified by documentation | See `docs/installers.md` |
| Exit 9, `busy` | Another process holds a lock. See "Busy" below | Wait, or check `operation status`. A lease of a dead local process is recovered automatically, followed by reconciliation |
| Exit 5, `capacity_exhausted` | Every candidate was out of stock. See "Capacity exhausted on every candidate" below | Retry later. An environment never changes zone. A service changes zone only when it boots from an image label and lists zones |
| "secret-tool could not be started" | No OS keyring tool | Install `libsecret-tools`, or enable the protected file (see `docs/security.md`) |
| "is writable by group or others" | The pinned `scw` binary is not trusted | `chmod 755` it, owned by you or root |
| Billing "unavailable" | No billing tool or no BillingReadOnly | Expected on some keys. Estimates still work with configured rates |
| Spend unknown, launch refused | A budget is set and cannot be evaluated | Configure a rate, or remove the limit. The refusal is deliberate. See "Budget refusal" below |

## Services, budgets and delegation (version 2)

Every error has a `kind`, a message and usually a `recovery` command. With
`--json` they are fields of `error`. Read the recovery first.

### Budget refusal (exit 6, `policy_refused`)

Nothing was created. The message names the policy, its scope and the
reason:

| Message contains | Meaning | What to do |
|---|---|---|
| `the request would exceed the <window> limit: budget <name> (<scope>): <basis> of <limit> <currency> per <window> (<n>%)` | Spend so far plus reservations plus this request is above the limit | `budget status`; wait for the next window, raise the limit (`budget set`), or free spend (`service suspend`) |
| `a <window> limit is set but the price of the request is unknown` | No rate for the hardware. Fail closed | Add `[policy.cost.rates."<TYPE>"]` to `config.toml`, or check `discover` for product metadata |
| `the <window> limit cannot be evaluated: spend so far is not fully known: deployment <id> ran at an unknown hourly rate` | Something that still runs has no known rate | Configure its rate, or destroy that deployment |
| `… is in <X> but the limit is in <Y>; currencies are never converted` | Mixed currencies | Use one currency for rates and limits |
| `max_instances is <n>; <m> already run or are reserved` / `max_gpus is …` | Concurrency cap of a budget. Open reservations count | `service list`; suspend or destroy an instance. A reservation of a crashed deploy is released by the next supervisor tick, or expires after 2 × `reserve_hours` |
| `hourly price … exceeds max_hourly_price …` / `hardware … is not in the allowed hardware list` | A cap without money | Choose other hardware or change the policy |
| `the throttle threshold is reached and the policy rejects new spend` | The policy lists `reject_new` under `throttle` | `budget status` |
| `service <s>: no hardware candidate may be used; nothing was provisioned. <type> (<zone>): <reason>; …` | Every candidate of the service was refused, each for the reason given | `service estimate <s>` shows the decision per candidate |
| `service <s> allows <n> instance(s) and has <n>: …` | The service's own `max_instances`. Suspended instances count | `service resume <instance>` or `service destroy <instance>` |

To see why a decision was taken:

```
scaleway-client budget status
scaleway-client budget audit --action budget. --limit 20
scaleway-client service estimate <service> --hours 4
```

A decision `warned` with "snapshot/volume storage is not estimated: no
storage rate configured" is not a refusal: the capture or restore went
ahead. Configure `[policy.cost.storage]` to price it.

### "it is NOT running now" — the supervisor is not running

`budget status` and `supervisor status` print "budgets are only enforced
while the supervisor runs; it is NOT running now (last tick: …)". The gate
still refuses new spend, but nothing suspends idle instances, expired
leases or instances over budget.

```
scaleway-client supervisor once --dry-run     # what a tick would do
scaleway-client supervisor run                # foreground loop
scaleway-client supervisor install            # writes the systemd user unit, prints the systemctl commands
```

"another supervisor tick or loop holds the supervisor lease" (exit 9)
means one is already running. `supervisor status` shows its host and
process ID. Last error not empty: read it, then `supervisor once` to see
the failing action.

### An instance is stuck in `provisioning`, `initializing`, `suspending`, `resuming` or `destroying`

A process died in the middle of an operation. `service list` shows the
state. First check that no operation is still running
(`operation status <id>`, or wait: a live process holds the service lock).
Then:

```
scaleway-client supervisor once --dry-run     # lists interrupted instances with a recovery command each
scaleway-client supervisor once               # marks as failed those whose runtime provably does not exist
```

| State | Recovery |
|---|---|
| `provisioning`, `initializing` | `scaleway-client cleanup`, then `scaleway-client service destroy <instance>` |
| `suspending` | `scaleway-client service suspend <instance>` again |
| `resuming` | `scaleway-client cleanup`, then `scaleway-client service destroy <instance>`. A retained snapshot is kept unless `--delete-retained` is given. The instance cannot be resumed again |
| `destroying` | `scaleway-client service destroy <instance>` again |
| `failed` | `scaleway-client service destroy <instance>` |

`cleanup --dry-run` first shows what would be deleted. Nothing foreign or
ambiguous is ever deleted.

### "service instance … is suspended, not ready"

`service exec`, jobs, transfers and tunnels need a `ready` instance. The
instance was suspended by you, or by the supervisor: its lease expired, it
was idle past `idle_timeout_secs`, it ran past `max_runtime_secs`, or a
budget reached a threshold. `budget notifications` says which.

```
scaleway-client budget notifications --since-hours 24
scaleway-client service resume <instance>          # BILLABLE; passes the budget gate
scaleway-client service renew <instance> --secs 7200
```

To avoid it: renew the lease before it ends, or use the instance
(`service status <instance> --touch` records a use). In `stop` mode the
volume and the IP of a suspended instance still bill; in `release` mode
the snapshot does.

### Capacity exhausted on every candidate (exit 5)

The lifecycle tried each hardware candidate in order, cleaned up after
each, and each was out of stock. For a service, every listed zone was
tried too, if the service boots from an image label. Nothing is left
running and the instance is `failed`. (When a later candidate succeeds,
the `skipped` list of the result names each candidate that was passed
over, with stage `capacity`, `budget`, `availability` or `zone`.)

- `service estimate <service>` shows current availability per candidate.
- Add candidates (other types, or other zones for an image-based service)
  in a new version of the hardware profile.
- A service that boots from a snapshot or an artifact cannot change zone.

### "SSH authentication was refused" (exit 4)

The image did not accept the key in `ssh.key_ref`. On Scaleway an image
takes its authorized keys from the project's IAM SSH keys **at boot**. The
public key must be registered in Scaleway IAM before the server is
created; registering it afterwards does not reach a running server.

- Check that `ssh.key_ref` names the private key whose public key is in
  IAM, and that `ssh.user` is the image's user.
- The failed deployment was compensated: the runtime is destroyed and the
  instance is `failed`. `service destroy <instance>`, fix the key, deploy
  again.
- `resource list ssh-key` lists the IAM SSH keys, when the installed
  `scw` publishes that list tool (`resource discover --namespace iam`).

"SSH host key verification failed" (also exit 4) is different: the host
key changed since first contact, or does not match `pinned_host_key`. It
is never accepted automatically. Investigate before anything else.

### "<tool> is denied by policy: …" (exit 6)

`resource manage` refused before anything was sent.

| Reason | Meaning |
|---|---|
| `namespace <ns> is not in policy.upstream.allowed_namespaces` | Mutations are allowed only in the configured namespaces (default `instance`, `block`, `vpc`, `ipam`, `iam`). The owner may add one under `[policy.upstream]` |
| `policy.upstream.allow_mutations is false` | Delegation is read-only on this machine |
| `listed in policy.upstream.denied_tools` | The owner denied this tool |
| `iam <resource> manages identities or credentials; only iam ssh-key is delegated`, `namespace <ns> holds secrets …`, `… can return or change credentials`, `tools that configure the upstream client itself …`, `mutations in namespace billing/account …` | Fixed denials. Configuration cannot open them |

`resource discover` shows the decision for every tool. "upstream tool …
was not discovered on the installed server" (exit 3) means the name is not
one the installed `scw` publishes: no name is guessed.

### "… targets a resource this client does not own" (exit 6)

An update, action or delete through `resource manage` named a resource
without an ownership record, or named no identifier at all. Check the
target with `resource manage <tool> … --dry-run` and `instance list`. Only
if changing something this client did not create is intended:

```
scaleway-client resource manage <tool> <key>=<value> --yes-foreign
```

The call is audited (`budget audit --action upstream.`). "protected and
registered artifacts are managed with the artifact commands only" cannot
be overridden: use `artifact delete <id> --yes`.

"… is refused: … (INV-2: no new billable resource while a previous cleanup
is unresolved)" means a delegated create was blocked by an unfinished
cleanup. Run `scaleway-client cleanup`.

### Busy (exit 9)

| Message | Lock | What to do |
|---|---|---|
| `<profile>/<project>/<environment> is locked by <host>:<pid>:… until <time>` | An environment lease: a deploy, destroy, capture, suspend or resume of that runtime is running | Wait. If the process is dead on this host the lease is recovered automatically; on another host it expires at the time shown |
| The same with `svclock-<service>` | The per-service lock. The command already waited | Another service operation is running: `service list`, `operation status` |
| The same with `budget-gate` | The budget gate was busy for the whole wait | Retry |
| `another supervisor tick or loop holds the supervisor lease` | The supervisor lease | Expected while `supervisor run` is active. Do not start a second one |
| `operation <id> for this request is still running` | The same `--request-id` / `client_request_id` was sent again | Poll `operation status <id>`; do not repeat with a new ID unless the first was cancelled |

## After a crash, SIGKILL or power loss

Nothing was cleaned at that moment. Run `scaleway-client cleanup --dry-run`,
then `scaleway-client cleanup`. Reconciliation also runs before every new
deployment.

For service instances also run `scaleway-client supervisor once`: it
reports instances left mid-operation, marks as `failed` those whose
runtime provably does not exist, and releases budget reservations the
dead process held. See "An instance is stuck" above.

## Moving to another machine

`state export <file>` on the old one, `state import <file>` into an empty
state directory on the new one, then `cleanup --dry-run`. Secrets are not
in the export: store them again in the new keyring under the same
references. Only one machine may write for a deployment at a time.

## Before uninstalling

`cleanup --dry-run`, `instance status`, `state backup <file>`. The
uninstall script removes only the binary.

## `scw` from a snap: "cannot read config file … permission denied"

A strictly confined snap cannot read hidden directories in your home, and
the state directory defaults to `~/.local/state/scaleway-client`. Point it
at the snap's own data directory:

```
export XDG_STATE_HOME=~/snap/<snap-name>/common/scaleway-client-state
```
