# Duration and cost estimates

Before a run, `scaleway-client` says how long the run should take and what
it should cost. After a run, it records what the run took. Both use one
configuration file.

Every figure is an **estimate** from earlier runs on this machine,
excluding tax. It is never provider-reported billing, it is not a quote,
and it is never merged with the figures of `costs` (INV-8).

## The file

`~/.config/scaleway-client/estimates.toml`, next to `config.toml`.

- Without the file, the starting values shipped with the client are used
  (`config/estimates.default.toml`: figures measured on real runs on 13
  December 2026).
- The file is created by the first run that has something to record, or
  by `scaleway-client estimates --init`, which never overwrites.
- You may edit it. The client rewrites it after a run; comments are not
  kept.
- A file that cannot be parsed is reported and treated as empty. An
  estimate never stops a run.

```toml
schema = 1

[rates."L4-1-24G"]            # hourly price, EUR excluding tax
eur_per_hour = 0.7875
updated = "2026-12-13"

[storage]
snapshot_eur_per_gb_hour = 0.0000492

[[operation]]
operation = "inference-snap.build"
subject = "qwen3-6"           # the snap; "*" matches any
hardware = "L4-1-24G"         # "" matches any
duration_seconds = 1645       # wall-clock time of the operation
compute_seconds = 2050        # instance-seconds billed during it
samples = 1                   # 0 = a starting value, never measured
updated = "2026-12-13"
```

## How an estimate is made

- **Entry:** the most specific one that exists: same subject and
  hardware, then same subject on other hardware, then any subject on that
  hardware, then the general starting value. The answer says which one
  was used (`basis`) and how many runs it rests on (`samples`).
- **Compute cost of the run:** `compute_seconds / 3600 x eur_per_hour` of
  the hardware. A full build runs two instances for part of the time, so
  its compute seconds exceed its duration.
- **What keeps billing afterwards:** for a deployment, the hourly price
  while it runs; for a build or a capture, the snapshot's price per day.
- **Missing data is said, not invented:** no recorded price for a type
  gives no cost, and the basis says so.

## How it is updated

After a run that succeeded and actually ran (a replayed request and a
reused runtime are not samples):

- duration and compute seconds are folded into the entry for that
  operation, snap and hardware. It is a running mean in which older runs
  fade: after five samples each new run weighs one sixth;
- the hourly price the deployment was attributed, when the provider's
  product list gave one, replaces the recorded price of that type.

A failed run records nothing.

## Where estimates appear

| Where | What |
|---|---|
| `inference-snap build ... --dry-run`, MCP `inference_snap_status` with `snap` or `manifest_toml` | `estimate` in the plan |
| `inference-snap estimate <operation> --env <name> [--type T]`, MCP `inference_snap_status` with `appliance` and `estimate` | The estimate for `build`, `deploy`, `validate`, `capture` or `destroy` |
| Every `inference-snap` command that runs | One `Estimate:` line on standard error before it starts |
| Results of `build`, `capture` and `deploy` | `estimate` (what was expected) and `actual` (measured duration; its cost is still an estimate) |
| `scaleway-client estimates` | The file's location and content |
| Every other operation (deploy, destroy, build, capture, service and artifact operations) | Its duration is recorded per kind of operation (`op.<kind>`) and announced on the progress channel before the next run of that kind. No cost: `service estimate` and the budget engine cover those |

## Limits

- Durations depend on the snap revision, the model size, the zone and the
  day. One sample is one sample.
- Prices change. A recorded price is refreshed only when a run was
  attributed one.
- Storage prices of volumes and IPs are not in this file; the budget
  engine has its own (`[policy.cost.storage]`).
- The cost of a run does not include what the run leaves behind. Those
  are given separately, per hour or per day.
