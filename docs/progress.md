# Progress log

Build date: 12 December 2026. Built from an empty repository.

> This file is the log of the first build and of the first live session.
> The second build (catalog, services, budgets, supervisor, guest
> execution, delegation, agent integration) is described in
> `docs/design-v2.md`; its live validation, defects and costs are in
> `docs/live-validation.md`; its status per requirement is in
> `docs/acceptance.md`. Statements below that the second build made
> obsolete are marked.

## Real Scaleway calls

During the first build itself: none. The owner then configured a profile
and authorized live runs; they are listed below and in
`docs/live-validation.md`.

The upstream `scw` 2.68.0 binary was run locally on the owner's instruction
(12 December 2026): `scw version`, `scw mcp server list-tools`,
`list-resources`, and `scw mcp server serve` for `tools/list` and
`resources/list` only, directly and through `scaleway-client discover`.
`serve` needs credentials to start, so placeholder keys were supplied; they
are not real and no tool was called, so no request reached the Scaleway API.

First live read-only calls (12 December 2026), through the owner's `scw`
profile and a `read-only=true namespaces=account,instance` upstream session:
`account_project_get` (project found, status active) and
`instance_server_list` in fr-par-2 (empty list). Results arrive as indented
JSON text plus `structuredContent {"result": …}`, as derived from source.
These calls used the installed `scw` directly, not `scaleway-client`, which
has no configuration on this host yet.

Live read-only calls through `scaleway-client` itself (12 December 2026,
owner's keys in the protected file, snap `scw` at `/snap/bin/scw`):
`discover` (all operations supported), `instance list` in fr-par-2 (server,
IP, volume and snapshot lists; one foreign snapshot found) and `costs`
(`billing_consumption_list`). Two defects found and handled:

- Billing sent `organization-id` and `project-id` together; the API answers
  400 "field already set for oneof project_identifier". Fixed: the project
  alone is sent. The synthetic test expected the rejected arguments and was
  corrected.
- A strictly confined snap `scw` cannot read `~/.local/state`, so the
  isolation directory is unreadable ("permission denied"). Workaround:
  `XDG_STATE_HOME=~/snap/<snap>/common/scaleway-client-state`. Not fixed in
  code.

**Owner-authorized deletion (12 December 2026).** On the owner's explicit,
confirmed instruction the block snapshot `hal-machine-nemotron-3-nano-1`
(`1b552e81-401d-4c15-b0b2-3c89e2d46c28`, fr-par-2) was permanently deleted
with `scw block snapshot delete`, outside `scaleway-client` (which refuses
foreign resources, INV-3). A following get returned "cannot find resource".
The registered `nemotron` environment now points to a snapshot that no
longer exists.

**Owner-authorized live runs (12 December 2026, fr-par-2).** Each resource
was created by `scaleway-client` and deleted by it afterwards; the account
was checked empty in fr-par-1, 2 and 3 at the end.

| Run | What happened |
|---|---|
| `env deploy smoke` (PLAY2-PICO, `ubuntu_noble`) | Server, routed IPv4 and labelled boot volume created; SSH reachable; `env destroy` left nothing |
| `instance create demo --script --validate` | Script uploaded and run over SSH, validate script passed |
| `instance exec` | A command and a script ran; guest exit code 7 was reported as a failure |
| `instance snapshot` | Block snapshot created and registered; the source server stays stopped afterwards |
| `instance create demo2 --snapshot` | Booted from the snapshot; the application marker was present |
| `artifact delete` | Refused while an environment referenced it, then deleted |
| `instance create gpu` (L40S-1-48G, `ubuntu_noble_gpu_os_12`) | `nvidia-smi` reported an NVIDIA L40S; destroyed after about two minutes |

One account change was made outside `scaleway-client`: the public key of a
new key pair (`~/.ssh/scaleway-client_ed25519`) was registered as IAM SSH key
`scaleway-client`, because no private key for the existing IAM keys was on
this host.

Defects found live and fixed: `hourly_price` and availability values were
not parsed (rates showed as unknown). Not fixed: `instance exec` does not
wait for SSH on a freshly booted server; retry after a few seconds.

Added on the owner's request: recipe `script`, `env unregister`,
`instance create`, `instance exec`, `instance snapshot`. They are CLI
commands only. The local MCP tool set is fixed by the spec (MCP-02/03) and
forbids forwarding shell commands, so it was not extended.

Inference appliance builder (12 December 2026). Added `inference build`,
`validate`, `capture`, `deploy`, `destroy`, `list`, `show`, six
`inference_*` MCP tools, the recipe `inference-appliance` (versions `1` and
`1-tls`), the skill `inference-snap-builder`, the manifest
`appliances/nemotron-3-nano.toml` and `docs/inference-appliance.md`.
Tested with fakes only: 673 tests pass. No live build ran and no cloud
resource was created: a live build needs the owner's explicit
authorization. Read-only web lookups made for it: the inference snaps
network ports and CLI reference pages, and the `nemotron-3-nano` page on
snapcraft.io.

Inference snap appliance, second pass (13 December 2026), on the owner's
four changes. The command is `inference-snap` and the recipe
`inference-snap-appliance`; the MCP tools are `inference_snap_*`. The
public port is fixed: HTTPS on 443 (certificate generated on each
instance, new recipe version `1-tls-selfsigned`) or plain HTTP on 80 with
`allow_plain_http`. A build needs only the snap name: 25 snaps and their
ports are in `inference_snaps.rs`, from the inference snaps documentation;
engine and model are read from the installed snap. The API key is
generated by the client per build and per deployment and returned to the
caller (`access`), a deliberate, documented exception to INV-5. Tested with
fakes only. No live build ran and no cloud resource was created. Read-only
web lookups made for it: the inference snaps pages "Available snaps",
"Network ports", "CLI", "Configure", "OpenAI API" and "Model manifest".

Live validation of inference snap appliances (13 December 2026),
authorized by the owner. `smollm2` (CPU, `POP2-2C-8G`) and `qwen3-6` (GPU,
`L4-1-24G`) were built, validated, snapshotted, restored, deployed, used
and destroyed in `fr-par-2`. Three defects were found and fixed (shortened
SSH output, reasoning-only streams, port check after reboot). Left on
Scaleway: the two protected snapshots `smollm2-root-v1` and
`qwen3-6-root-v1`; no server, volume or IP. Details and costs:
`docs/live-validation.md`, section 6. The unified catalog now lists
appliance snapshots as such. Known leak in the test suite: each run of the
CLI tests leaves a 147 MB copy of the fake `scw` in `/tmp`.

Eight-instance test and removal (13 December 2026), authorized by the
owner: four instances of each appliance snapshot, throughput measured on
"describe the History of France" (L4 about 66 tokens per second, L40S
about 155, SmolLM2 on 2 vCPU about 75 to 95), then every instance and both
snapshots deleted with `inference-snap destroy --delete-snapshot`.
`fr-par-2` is empty. Open defect: parallel provisioning from several client
processes. Details: `docs/live-validation.md`, section 7.

SmolLM3 appliance (13 December 2026), authorized by the owner: built from
`appliances/smollm3.toml`, deployed on L4, L40S and H100,
throughput about 108, 254 and 287 tokens per second, instances destroyed.
Kept at the owner's request: the protected snapshot `smollm3-root-v1`
(100 GB) in `fr-par-2`; it bills as storage. Details:
`docs/live-validation.md`, section 8.

Estimates (13 December 2026). `estimates.toml` in the configuration
directory holds expected durations and costs per operation, snap and
hardware, seeded from the live runs of that day
(`config/estimates.default.toml`). The client gives the estimate before a
run and updates the file after it. Tested with fakes; the file was created
on this machine with `estimates --init`. No cloud call. Also on that day:
the SmolLM3 snapshot was deleted at the owner's request; `fr-par-2` is
empty.

Parallel provisioning (13 December 2026). Fixed the defect found in the
eight-instance test: reconciliation before a deployment no longer repairs
unfinished work of an environment whose lease a live process holds, and
reads ownership markers after the inventory. Tested with fakes
(`conc_02_*`) and live: six parallel `instance create` processes, then six
parallel destroys, nothing left.

Anbox for APK testing (13 December 2026), authorized by the owner. New
catalog service `anbox-s22-ultra`: Anbox Cloud on an ARM instance with a
Samsung Galaxy S22 Ultra profile and the guest helper `apk-test`.
Validated live (deploy, third-party ARM APKs, screenshots, suspend and
resume). A snapshot of an installed appliance does not restore usably, so
it installs on each deployment. Nothing left on Scaleway. Details:
`docs/anbox-appliance.md`, `docs/live-validation.md` section 9.
Removed the same day, with its document, in favour of the `anbox` command.

`anbox` command (13 December 2026): implemented (recipe `anbox-arm64`,
guest helper, viewer, facade, CLI, five MCP tools, supervisor limits) and
validated live, see `docs/live-validation.md` section 10. Live call
families: instance, block volume and snapshot create and delete, IP,
server-type list, SSH to owned guests. Left on Scaleway on purpose: the
snapshot `anbox-arm64-1797188806` (rebuilt with the TURN relay fix and
the native display; the first one was deleted).

Budget and supervisor on mele-2 (13 December 2026, on the owner's
request): the policy `catalog/budget-project-default.toml` was set
(project scope, 5 EUR per day, 60 EUR per month) and the supervisor runs
as the systemd user unit `scaleway-client-supervisor.service`, one tick
every 300 seconds. First tick: 0 applied, 0 failed; nothing was deployed.
Live call families: read-only instance, block and billing reads.

## Phases

| # | Phase | Status |
|---|---|---|
| 0 | Orientation, research, contracts file | Done, with the blocker below |
| 1 | Workspace, domain, ports, fakes, dependency-rule test | Done |
| 2 | Upstream discovery, registry, credentials, child isolation | Done against the fake upstream; unverified live |
| 3 | SQLite catalog, journal, locks, leases, operations | Done |
| 4 | Provisioning, fallback, cleanup, reconciliation, signals | Done; full 10.1 lifecycle matrix |
| 5 | Build factory, capture, restore, artifact versioning | Done |
| 6 | Installer recipes | Done against mock guests; unverified steps gated (`docs/installers.md`) |
| 7 | Inference chat | Done; SSE parser and mock end-to-end |
| 8 | FinOps and monitoring | Done |
| 9 | CLI, local MCP server, skills, scripts, CI, docs | Done |
| 10 | Acceptance | `docs/acceptance.md` |

## Blockers

1. *(Resolved.)* Live behaviour was unverified until the owner configured
   a profile. See the live runs above and `docs/live-validation.md`.
2. **No Git identity.** `git init` was run; nothing was committed, because
   no author identity is configured. Needed: `git config user.name/email`,
   then commit.
3. **The Scaleway MCP CLI documentation page returned HTTP 403** to the
   fetch tool. The same facts were taken from the CLI source at tag
   v2.68.0 instead.

## Decisions

| Decision | Reason |
|---|---|
| Ownership marker: name prefix plus tags where supported (OD-7) | The v2.68.0 schema exposes only `tags.{index}`, unusable through a closed schema; names always work |
| Boot volumes are renamed with the marker after creation | A generated volume carries no marker; without it a lost ID could not be found again |
| IP allocated with `server=<id>` when the schema allows | Ties an untaggable IP to our marked server, so a lost response is recoverable |
| Exit codes 0–9 and 130 (OD-8) | Small, distinct, 130 matches shell convention for SIGINT |
| Absence = `get` not found and list without the ID | One "not found" text must not clear state |
| Unknown upstream error text is `Ambiguous` | Ambiguous never falls back; safer than guessing a class |
| Discovery also enumerates the mutating sessions (tool listing only) | The read-only session cannot show mutating tools; no tool is called |
| `finops` is a module of the application crate | Same ports and use cases; boundary still enforced by the dependency test |
| OpenSSH subprocess instead of an SSH crate | Most validated implementation; argument vector; host keys always verified |
| OS keyring through `secret-tool` / `security` | Avoids a large native dependency; protected-file fallback for headless hosts |
| rmcp 3.13.0, `Auto` lifecycle | Stateless `server/discover` first, legacy handshake only as fallback (DISC-02) |
| rmcp values built and read as JSON at the edges | Independent of rmcp struct details |
| Local MCP server is stdio only | SEC-03 conditions for HTTP are not approximated |
| A restored volume is tracked as a small deployment | Reuses the ownership proof and cleanup path |
| Artifact deletion intent is a durable document, not a journal row | The journal is keyed by attempt; deletion has none |
| Skills default directory only for Claude Code | `~/.claude/skills/<name>/SKILL.md` was observed locally; Codex and Antigravity conventions were not verified |
| Three crates were written by delegated agents (inference, installers, skills) | Independent of the core; reviewed through the workspace gates and tests |
| `root-volume` prefix defaults to `block` | The spec's hint; the reference also shows `local:` and `sbs:`. Needs live verification |

## Known limitations

The list of the first build is obsolete. Current limitations are the
Partial and Not implemented rows of the "Version 2" section of
`docs/acceptance.md`, the "Not validated live" table of
`docs/live-validation.md` and the known limitations in `docs/security.md`.
Still true from the first build: multi-volume capture is refused, the local
MCP server is stdio only, there is no proxy pass-through to the `scw` child,
and macOS is untested.

## Release gates, first build (12 December 2026)

| Gate | Result |
|---|---|
| `cargo fmt --all -- --check` | exit 0 |
| `cargo clippy --locked --all-targets --all-features -- -D warnings` | exit 0, no warnings |
| `cargo test --locked --all-features` | exit 0: 324 passed, 0 failed, 0 ignored |
| `cargo build --locked --release` | exit 0: `target/release/scaleway-client` |

One flaky failure was seen and fixed during the build: process tests that
copied the fake `scw` binary in parallel could hit "text file busy". The
tests now hard-link one prepared copy. The product code was not involved.
