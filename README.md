# scaleway-client

`scaleway-client` lets a local AI agent, or a person at a terminal, turn a
sentence such as "give me a Qwen endpoint on a GPU" into running Scaleway
infrastructure, use it, and release it, inside a budget that is enforced
while it runs.

It is one Rust binary with two faces over the same logic: a command line
for people and a local MCP server for agents such as Claude Code, Codex,
OpenCode and Antigravity. It drives the official Scaleway CLI
(`scw mcp server serve`) underneath; it does not replace it.

> **Status (12 December 2026).** Everything described here ran against
> real Scaleway, with the exceptions listed in
> [docs/live-validation.md](docs/live-validation.md): zone fallback, a
> long-running supervisor loop and `agent install` without `--dry-run` were
> not exercised live. 735 automated tests pass. This is release 1.1.0:
> build it from source, or take the Linux x86-64 binary attached to the
> GitHub release.

## Contents

1. [Motivation](#motivation)
2. [What is new in the approach](#what-is-new-in-the-approach)
3. [From zero to a running service](#from-zero-to-a-running-service)
4. [The service catalog](#the-service-catalog)
5. [How agents use it](#how-agents-use-it)
6. [How people use it](#how-people-use-it)
7. [Budgets and the supervisor](#budgets-and-the-supervisor)
8. [Safety rules](#safety-rules)
9. [Architecture](#architecture)
10. [Build, test and install](#build-test-and-install)
11. [Reference](#reference)

## Motivation

An agent that can call a cloud API can create a GPU instance. That is the
easy part. The hard parts are what happens next:

- **It forgets.** The session ends, the instance keeps billing.
- **It half-finishes.** A deployment fails after the server exists and
  before the IP is attached. Something is now running that nothing owns.
- **It guesses.** The first GPU type is out of stock, so it tries another
  zone or another image, and the result is not what was asked for.
- **It overreaches.** Given a delete tool, it deletes a snapshot that took
  a week to build.
- **It starts from nothing each time.** Every agent re-derives how to
  install the same application on the same kind of machine.

The official Scaleway MCP server exposes about 1,200 tools. They are the
right primitives, and they are too low-level and too powerful to hand to an
agent directly. `scaleway-client` sits between the agent and those tools and
adds the missing layer: reusable service definitions, a lifecycle that
cleans up after itself, ownership tracking, and budgets.

## What is new in the approach

1. **Services, not resources.** The agent asks the catalog for a service
   ("k8s-nginx", "qwen36-gpu"), not for a server, a volume and an IP. A
   service names its hardware in order of preference, its base image, its
   application and its policies. The agent does not need to know any of it.

2. **Applications are data.** An application is a TOML file listing
   packages, snaps, containers, files, scripts, health checks and endpoints.
   Adding Kubernetes, an inference snap or Anbox needed no Rust code; each
   is a manifest in [`catalog/`](catalog/).

3. **Provisioning is a transaction.** Every cloud change is written to a
   local journal before it is made. A failure at any step runs one central
   cleanup that deletes exactly what that attempt created, and proves the
   deletion with a read. A process killed mid-deployment is recovered by the
   next run from the journal.

4. **Ownership is proven, not assumed.** A resource is this client's only
   if it carries the ownership marker *and* appears in the journal. Anything
   else is foreign and is never changed or deleted without an explicit
   confirmation. Protected snapshots cannot be deleted at all through
   agent-facing tools.

5. **Budgets are a control loop.** A budget is checked before every
   operation that can cost money, with a reservation so two agents cannot
   both spend the last euro. A supervisor process then enforces it during
   execution: it notifies, refuses, suspends idle services and stops
   instances. Reported, estimated and projected costs are kept apart and
   never merged.

6. **Nothing upstream is guessed.** Tool names and argument schemas are
   discovered from the installed `scw` at run time and checked before each
   call. If the upstream server lacks something, the operation fails with a
   clear error instead of faking a success.

7. **Suspend is a first-class state.** A service can be stopped (keeps its
   disk, resumes in seconds) or released (snapshot kept, server deleted,
   only storage bills) and resumed later, by the agent or by the supervisor
   when it is idle.

8. **One logic, two interfaces.** The CLI and the MCP server call the same
   application methods. An agent and a person see the same behaviour, the
   same errors and the same exit codes.

## From zero to a running service

This takes about ten minutes, most of it waiting for the build.

### 1. Requirements

- Linux (macOS is untested).
- Rust, stable (see `rust-toolchain.toml`).
- The official Scaleway CLI `scw`, version 2.68.0 or later, which includes
  the MCP server. Install it from Scaleway's releases or packages.
- `ssh` on your machine.
- A Scaleway API key, your organization ID and project ID.

### 2. Build and install

```
git clone <this repository> && cd scaleway-client
scripts/install.sh
```

The script builds the release binary with locked dependencies and copies
it to `~/.local/bin/scaleway-client`. It never uses sudo and never touches
`~/.config/scw`.

### 3. Configure

```
mkdir -p ~/.config/scaleway-client
cp config.example.toml ~/.config/scaleway-client/config.toml
install -m 600 /dev/null ~/.config/scaleway-client/secrets.toml
```

Put your keys in `secrets.toml` (it must stay at mode 0600):

```toml
access_key = "SCW..."
secret_key = "xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx"
```

Edit `config.toml`:

```toml
[profiles.default]
organization_id = "<organization id>"
project_id = "<project id>"
zone = "fr-par-2"
access_key_ref = "file:access_key"
secret_key_ref = "file:secret_key"
scw_path = "/usr/local/bin/scw"       # absolute path of your scw

[secrets]
protected_file = "~/.config/scaleway-client/secrets.toml"
```

The configuration holds references to secrets, never their values. A
keyring reference (`keyring:<service>/<account>`) works where an OS keyring
is available.

Check it:

```
scaleway-client config validate
scaleway-client discover
```

`discover` starts the upstream server and reports which operations it
supports. If your `scw` is a snap, see
[docs/troubleshooting.md](docs/troubleshooting.md) for the
`XDG_STATE_HOME` setting.

### 4. Give instances an SSH key

Scaleway images accept the SSH keys registered in your project's IAM at
boot. Register the public key you want to use (console, or
`scw iam ssh-key create`), and use the matching private key path as
`key_ref` in service manifests. The examples use `~/.ssh/id_ed25519`.

### 5. Register the catalog and set a budget

```
scaleway-client catalog import catalog/
scaleway-client catalog search inference
scaleway-client budget set catalog/budget-project-default.toml   # 5 EUR/day, 60 EUR/month
```

### 6. Deploy, use, release

```
scaleway-client service estimate web-demo --hours 1
scaleway-client service deploy web-demo
scaleway-client service status
scaleway-client service exec <instance> -- docker ps
scaleway-client service suspend <instance>
scaleway-client service resume <instance>
scaleway-client service destroy <instance>
```

`web-demo` is nginx in a container on the smallest instance: about
0.014 EUR per hour, ready in a little over a minute.

### 7. Turn on enforcement

Budgets are only enforced while the supervisor runs:

```
scaleway-client supervisor run            # foreground
scaleway-client supervisor install        # or: write a systemd user unit
```

### 8. Connect your agent

```
scaleway-client agent install --agent claude      # or codex, opencode, antigravity
```

This registers the local MCP server with the agent and copies the skills.
Use `--dry-run` first to see exactly what it would change.

## The service catalog

The catalog has four kinds of entry. A service is the unit an agent
consumes; it points to the others by name.

| Kind | Answers | Example |
|---|---|---|
| Hardware profile | What to run on, in order of preference | `gpu-l4`: `L4-1-24G`, then `L40S-1-48G` |
| Application | How to install, start and check software | `k8s-nginx`: the `k8s` snap, a bootstrap script, two health checks |
| Service | What can be asked for | `qwen36-gpu` = `gpu-l4` + application `qwen36-gpu` + image + policies |
| Artifact | A reusable snapshot and where it came from | A snapshot captured from a validated service |

Rules that keep it trustworthy: a registered `name@version` never changes;
scripts and files a manifest refers to are embedded at registration; a
service is rejected if anything it refers to is missing; an entry cannot be
removed while an instance uses it. Secrets appear only as references.

### Services shipped in `catalog/`

All were deployed from these manifests on real Scaleway on
12 December 2026, unless the last column says otherwise.

| Service | What you get | Instance, base | First deploy | Validated |
|---|---|---|---|---|
| `web-demo` | nginx in a Docker container, public on port 8080 | `PLAY2-PICO`, Ubuntu 26.04 | about 75 s | Yes |
| `k8s-nginx` | Single-node Canonical Kubernetes 1.36 with a 2-replica nginx Deployment on NodePort 30080 | `POP2-4C-16G`, Ubuntu 26.04 | about 2 min | Yes, including suspend and resume |
| `smollm2-cpu` | SmolLM2 inference snap, OpenAI-compatible API on loopback port 8344 | `POP2-2C-8G`, Ubuntu 26.04 | 2 to 8 min | Yes, including suspend, resume and a chat through a tunnel |
| `inference-gemma-cpu` | Gemma 3 inference snap on the CPU engine, port 8328 | `POP2-4C-16G`, Ubuntu 26.04 | about 5 min | Yes |
| `qwen36-gpu` | Qwen 3.6 (35B) inference snap on a GPU, OpenAI-compatible API on loopback port 8342 | `L4-1-24G` (falls back to `L40S-1-48G`), Ubuntu 24.04 GPU image | about 15 min (21.5 GB model) | Yes, including suspend, resume and a chat through a tunnel |
| `anbox-hello` | Anbox Cloud Appliance running a Hello World Android 15 app built from source on the instance; dashboard on port 443 | `POP2-4C-16G`, Ubuntu 26.04 | about 16 min | Yes, including suspend and resume. Needs an Ubuntu Pro token |
| `anbox-appliance` | Anbox through the built-in recipe | `POP2-4C-16G`, Ubuntu 24.04 | | Up to the install step only: the recipe stops at a deliberate gate. Prefer `anbox-hello` |
| `inference-gemma` | Gemma through the built-in recipe on a GPU | `L4-1-24G`, Ubuntu 24.04 GPU image | | No: without the driver step that `qwen36-gpu` has, the snap sees no VRAM |

Ubuntu 26.04 (`ubuntu_resolute`) is the default base: a service with no
`[base]` section boots it. The GPU services use Scaleway's Ubuntu 24.04 GPU
image because no 26.04 GPU image is published yet.

Three things worth knowing before you use them:

- **Inference APIs listen on loopback.** The endpoint URL printed for those
  services is not reachable from outside. Use `service exec`, or
  `service tunnel <instance> --remote-port <port>` and talk to
  `127.0.0.1`.
- **Scaleway GPU images hide the driver from snaps.** They install a
  compute-only NVIDIA driver; snapd needs the driver's GL library in the
  same version as the kernel module. `qwen36-gpu` fixes this in its first
  install step, with no reboot. The explanation is in the manifest.
- **Anbox consumes an Ubuntu Pro attachment.** Before destroying an
  `anbox-hello` instance, run
  `scaleway-client service exec <instance> --sudo -- pro detach --assume-yes`.

### Run an APK with one command

```
scaleway-client anbox run my-app.apk
```

This restores an Anbox Cloud Appliance from its snapshot on the cheapest
ARM64 instance that fits (about two minutes; the first time it is built
and proven, about seven more), installs the APK on Android 15 with the
display of a Galaxy S22 Ultra (1440 x 3088), and prints a browser link to see and touch
the app. `anbox logs`, `anbox adb -- ...` and `anbox screenshot` inspect
it; `anbox stop` ends the billing of compute and keeps the snapshot. It is
stock Android with software rendering and no Google Play services, not a
Samsung device. See `docs/anbox.md`.

### Inference snap appliances

`inference-snap build` turns a Canonical inference snap into a snapshot that
starts on demand behind an authenticated OpenAI-compatible endpoint. The
name of the snap is enough:

```
scaleway-client inference-snap snaps                      # the snaps it knows
scaleway-client inference-snap build nemotron-3-nano --dry-run
scaleway-client inference-snap build nemotron-3-nano
scaleway-client inference-snap deploy --artifact nemotron-3-nano
scaleway-client chat nemotron-3-nano
scaleway-client inference-snap destroy --env nemotron-3-nano
```

- **Snap facts.** The snap's ports come from the
  [inference snaps documentation](https://documentation.ubuntu.com/inference-snaps/reference/snaps/);
  its engine and model identifier are read from the installed snap.
- **Endpoint.** nginx in front of the snap: HTTPS on port 443 with a
  certificate generated on each instance, or plain HTTP on port 80 with
  `--allow-plain-http`. The snap itself listens on loopback only.
- **API key.** The client generates one for each deployment and prints it
  with the endpoint (and the certificate) to whoever asked. It is never in
  the snapshot. `inference-snap show <name> --show-key` prints it again.
- **Validation.** The build validates the appliance, reboots it, snapshots
  it, restores the snapshot on a fresh instance and validates again before
  it marks the snapshot as validated.

A manifest (`appliances/nemotron-3-nano.toml`) replaces the defaults
when they do not fit.

Before each of these commands runs, the client prints what it should take
and cost, from earlier runs: for example "about 27 min, about 0.45 EUR of
compute, then 0.24 EUR per day for the snapshot". The figures are in
`~/.config/scaleway-client/estimates.toml`, which the client updates after
each run and which you may edit. They are estimates, not billing. See
[docs/estimates.md](docs/estimates.md).

This workflow is tested against fakes only; no live build has run yet. See
[docs/inference-appliance.md](docs/inference-appliance.md).

### Writing your own service

Copy a pair of files from `catalog/` and change them. A minimal
application and service:

```toml
# application-myapp.toml
schema = "scaleway-client/v1"
kind = "application"
name = "myapp"
version = "1.0.0"
description = "My application"

[install]
packages = ["nginx"]

[[install.steps]]
name = "configure"
run = "echo hello > /var/www/html/index.html"
sudo = true

[[health]]
name = "http"
kind = "http"
port = 80
path = "/"
expect_status = 200

[[endpoints]]
name = "web"
scheme = "http"
port = 80
base_path = "/"
protocol = "http"
```

```toml
# service-myapp.toml
schema = "scaleway-client/v1"
kind = "service"
name = "myapp"
version = "1.0.0"
description = "My application on a small instance"
application = "myapp"

[[candidates]]
type = "PLAY2-NANO"

[ssh]
user = "root"
key_ref = "~/.ssh/id_ed25519"

[policy]
idle_timeout_secs = 1800
lease_secs = 3600
suspend_mode = "stop"
reuse = true
```

```
scaleway-client catalog validate service-myapp.toml
scaleway-client catalog register application-myapp.toml
scaleway-client catalog register service-myapp.toml
scaleway-client service deploy myapp
```

The full manifest format is in [docs/design-v2.md](docs/design-v2.md),
section 4. Once a service works, `artifact build <service>` captures it as
a snapshot so later instances skip the installation.

## How agents use it

An agent reaches `scaleway-client` through its local MCP server, which
speaks MCP over standard input and output. There is no network listener.

### Register it

```
scaleway-client agent install --agent claude
scaleway-client agent install --agent codex
scaleway-client agent install --agent opencode
scaleway-client agent install --agent antigravity
scaleway-client agent install --agent generic     # prints a snippet to paste
scaleway-client agent status
```

The installer adds one entry to the agent's own configuration file, keeps
everything else byte for byte, writes a backup first, and changes nothing
on a second run. The exact file and format for each agent, and how each was
verified, are in [docs/agents.md](docs/agents.md). For any other
MCP-capable agent, the server entry is:

```json
{"mcpServers": {"scaleway-client": {"command": "/home/you/.local/bin/scaleway-client", "args": ["mcp", "serve"]}}}
```

### What the agent sees

55 tools, all prefixed `scaleway_client_`. The ones an agent uses most:

| Step | Tools |
|---|---|
| Find | `catalog_search`, `catalog_get`, `resource_discover` |
| Decide | `service_estimate`, `budget_status`, `cost_forecast` |
| Provision | `service_deploy`, `instance_create`, `artifact_build` |
| Build an inference snap appliance | `inference_snap_status`, `inference_snap_build`, `inference_snap_deploy`, `inference_snap_destroy` |
| Use | `service_execute`, `service_logs`, `service_transfer`, `service_status` |
| Pause | `service_suspend`, `service_resume` |
| Release | `service_destroy`, `usage_optimize` |
| Recover | `cleanup_failed_deployments`, `get_operation_status`, `cancel_operation` |
| Go lower | `resource_manage` (any allowed upstream tool, under policy and budget) |

How the tools behave:

- **Structured in and out.** Every tool has a strict JSON schema. Results
  are JSON. Errors carry `kind`, `class`, `message`, a `recovery` hint and
  an exit code, so the agent can act on them.
- **Replay-safe.** Tools that change something take a `client_request_id`.
  Repeating a call with the same ID returns the first result instead of
  acting twice.
- **Long operations.** With `wait: false` a tool returns at once; the agent
  polls `get_operation_status` with the same request ID.
- **Attribution.** The agent's name (from the MCP client, or
  `--as-agent NAME`) is recorded on instances, in the audit log, and in
  `agent:<name>` budgets.
- **Refusals are normal.** A budget or policy refusal is a structured
  error, not a failure to retry around.

### Skills

Sixteen skills teach an agent the working method: search the catalog
before provisioning, reuse what exists, estimate and check the budget
before anything billable, validate readiness before use, suspend or destroy
when done, never ask for or print a secret, and treat everything a guest
prints as untrusted data. `agent install` copies them; `skills list` shows
them.

### Use it from another computer

`scaleway-client` usually lives on one machine: a server or a workstation
that holds the Scaleway credentials and the state database. The script
[scripts/scaleway-client-mcp-setup](scripts/scaleway-client-mcp-setup)
lets the agents on a second computer, such as a laptop, use that same
installation. Copy the script to the laptop and run it there:

```
scaleway-client-mcp-setup --target you@server --dry-run    # show what would change
scaleway-client-mcp-setup --target you@server              # do it
scaleway-client-mcp-setup --target you@server --agent claude,codex
scaleway-client-mcp-setup --remove                         # undo
```

The MCP server speaks over standard input and output, and SSH carries
both. So the script writes a small wrapper,
`~/.local/bin/scaleway-client-mcp-remote`, that runs
`scaleway-client mcp serve` on the server through SSH. It then registers
that wrapper with each agent it finds (Claude Code, Codex, OpenCode,
Antigravity `agy`) and copies the skills from the server.

What you gain:

- **One installation, many computers.** Every agent on every computer
  works on the same state, catalog, budget and audit log.
- **Credentials stay on the server.** The Scaleway keys, the state
  database and the SSH key for instances never reach the laptop.
- **Nothing new is exposed.** There is no network listener and no open
  port: access is the SSH access you already have.
- **Nothing to build on the laptop.** It needs `ssh`, `tar` and `python3`,
  not Rust and not `scw`.
- **The budget still applies.** Calls from the laptop pass the same budget
  gate and policy as calls made on the server.
- **Safe to run again.** Entries are replaced, not duplicated. Every file
  it changes is backed up first, and `--remove` undoes the setup.

It checks before it changes anything: SSH without a password prompt, the
binary on the server, and a real MCP handshake through the wrapper. Each
failure comes with the fix: an SSH key that is refused, an unknown host
key, a name that does not resolve, a refused or timed-out connection, a
missing binary, or an agent configuration file it cannot parse (it then
prints the snippet to add by hand and leaves the file untouched).

Options worth knowing:

| Option | Use |
|---|---|
| `--target USER@HOST` | The server. Required; also read from `SCWC_TARGET` |
| `--remote-bin PATH` | The binary on the server. Default: the one on its `PATH`, else `~/.local/bin/scaleway-client` |
| `--remote-state PATH` | `XDG_STATE_HOME` to use on the server. Needed when `scw` there is a snap, because an SSH command does not read `.bashrc` |
| `--remote-skills PATH` | A skills folder on the server. Default: the skills built into the binary |
| `--agent LIST` | Only these agents: `claude`, `codex`, `opencode`, `agy` |
| `--no-skills` | Register the MCP server only |

Limits to keep in mind:

- **File paths are paths on the server.** A tool that reads a file (an APK,
  a manifest) or writes one (a screenshot) does so on the server. Copy
  files with `scp` first. The script installs one extra skill,
  `scaleway-client-remote`, that tells the agent this.
- **Any agent on the laptop can create billed resources.** Set a budget
  and run the supervisor on the server before you connect one.
- **How it was tested.** In a sandbox with a stand-in `ssh` and a fake
  home directory, and by the owner on one Linux laptop. macOS is untested.

### A typical agent session

1. `catalog_search` for "kubernetes" finds `k8s-nginx`.
2. `service_estimate` returns the candidate hardware, hourly price and the
   budget decision.
3. `service_deploy` with `wait: false`; poll until the operation succeeds.
   The result carries the instance ID and its endpoints.
4. `service_execute` runs `k8s kubectl get pods` on the instance.
5. `service_suspend` when the work pauses; `service_resume` later.
6. `service_destroy` at the end.

If the agent stops at step 4 and never comes back, the supervisor suspends
the instance when its idle timeout or lease expires.

## How people use it

Every use case is a command. `--json` prints one JSON document on stdout,
errors included, so the commands script cleanly. The full list with every
flag is in [docs/commands.md](docs/commands.md).

| Group | Purpose |
|---|---|
| `catalog` | `list`, `search`, `show`, `register`, `import`, `export`, `validate`, `remove` |
| `service` | `estimate`, `deploy`, `list`, `status`, `renew`, `exec`, `job`, `upload`, `download`, `tunnel`, `suspend`, `resume`, `destroy` |
| `artifact` | `build`, `capture-service`, `list`, `show`, `restore`, `import`, `delete`, `prune` |
| `budget` | `status`, `list`, `set`, `remove`, `forecast`, `notifications`, `audit` |
| `supervisor` | `run`, `once`, `status`, `install` |
| `resource` | `discover`, `describe`, `list`, `manage` |
| `instance` | `create`, `list`, `status`, `exec`, `snapshot` |
| `env` | `register`, `deploy`, `build`, `capture`, `destroy`, `unregister` (lower-level environments) |
| `agent`, `skills` | install and inspect agent integration |
| `cleanup`, `costs`, `optimize`, `monitor` | reconcile, read costs, find waste |
| `discover`, `config`, `operation`, `state` | diagnostics, operations, database backup |

Common tasks:

```
# A one-off instance on Ubuntu 26.04 that runs your script after boot
scaleway-client instance create build1 --type PLAY2-NANO \
    --ssh-key ~/.ssh/id_ed25519 --script ./setup.sh

# Run something on a service instance, with a secret passed by reference
scaleway-client service exec <instance> --sudo \
    --secret-env TOKEN=file:my_token -- ./deploy.sh

# A background job that survives the SSH session
scaleway-client service job start <instance> --name train --script ./train.sh
scaleway-client service job logs <instance> <job> --follow

# Reach a loopback-only API from your machine
scaleway-client service tunnel <instance> --remote-port 8342 --local-port 8342

# Anything the upstream CLI can do, under policy
scaleway-client resource list security-group
scaleway-client resource manage instance_security-group_create name=web --dry-run

# What is running, what it costs, what is left over
scaleway-client instance list
scaleway-client costs
scaleway-client cleanup --dry-run
```

Exit codes are stable: 0 success, 1 failure, 2 usage or configuration,
3 unsupported upstream or a gated step, 4 authentication or permission,
5 capacity exhausted on every candidate, 6 refused by policy or budget,
7 cleanup incomplete, 8 ambiguous ownership, 9 busy, 130 interrupted.

## Budgets and the supervisor

A budget is a TOML file with a scope, limits and actions:

```toml
schema = "scaleway-client/v1"
kind = "budget"
name = "claude-daily"
scope = "agent:claude"        # account | project | agent:<name> | service:<name> | deployment:<id>
max_instances = 2
max_gpus = 1

[[limits]]
window = "day"                # hour | day | week | month | deployment
amount = "5.00"
currency = "EUR"

[max_hourly_price]
amount = "1.50"
currency = "EUR"

[thresholds]
warn = 0.7
throttle = 0.9
hard_stop = 1.0

[actions]
throttle = ["notify", "reject_new", "suspend_idle"]
hard_stop = ["notify", "reject_new", "stop_running"]
```

- **Before an operation.** Every billable operation asks the budget
  engine, including delegated upstream calls. A candidate over the price
  ceiling is skipped for the next one; an unknown price under a hard limit
  is refused.
- **During execution.** Each supervisor tick recomputes usage and applies
  the actions of the level each policy has reached. It also suspends
  instances whose lease expired, that passed their maximum runtime, or
  that are idle.
- **Never.** It never deletes a snapshot, a retained volume or anything it
  does not own to save money.

`budget status` shows three figures side by side and says plainly whether
the supervisor is running.

What a budget cannot promise: provider billing is delayed; storage, IPs and
egress keep billing while compute is stopped; enforcement happens only
while the supervisor runs; Scaleway has no hard spending cap. A budget is a
control loop, not a guarantee. Details: [docs/finops.md](docs/finops.md).

## Safety rules

- **Cleanup cannot be skipped.** A failed deployment is compensated; no new
  provisioning starts while a previous cleanup is unresolved.
- **Foreign resources are left alone.** Changing or deleting something the
  client does not own needs `--yes-foreign` and is audited.
- **Protected artifacts are never deleted** through runtime or delegated
  paths. Runtime cleanup has no snapshot-delete capability at all.
- **Secrets by reference.** They are never stored in the catalog, state,
  logs or tool output. On a guest they travel on standard input or in a
  0600 file that is removed afterwards.
- **Guests are untrusted.** Workloads run only on the guest. Their output
  is bounded, sanitized and never executed locally. SSH host keys are
  pinned or recorded per deployment; a changed key is refused.
- **Least privilege upstream.** Reads use a read-only session. Runtime
  sessions cannot reach snapshot tools. Identity, credential and
  self-configuration tools are denied outright.
- **Everything is audited.** `budget audit` lists budget decisions, service
  operations and delegated mutations with the acting agent.

The threat model and known limitations are in
[docs/security.md](docs/security.md).

## Architecture

Hexagonal: the domain knows nothing about Scaleway, SSH or SQLite; the
application layer holds every rule and talks to the outside through ports;
adapters implement the ports; the CLI and the MCP server only parse, call
and render.

```
   person                         agent (Claude Code, Codex, OpenCode, Antigravity)
     |                              |
     v                              v
 +--------+                  +-------------+
 |  CLI   |                  | MCP server  |      delivery: no rules here
 +---+----+                  +------+------+
     |        same methods          |
     +--------------+---------------+
                    v
 +------------------------------------------------------------------+
 | App facade                                                       |
 |  Catalog . Services . AppEngine . GuestService . BudgetEngine    |   application:
 |  Supervisor . Delegation . Lifecycle (deploy, cleanup, reconcile)|   all rules
 +---+-----------+-------------+-------------+------------+---------+
     | ports     |             |             |            |
     v           v             v             v            v
 +--------+ +---------+ +-------------+ +----------+ +-----------+
 | SQLite | | OpenSSH | | scw MCP     | | secrets  | | inference |      adapters
 | state  | | guest   | | child procs | | keyring/ | | HTTP      |
 | journal| | exec    | | (discovered)| | file     | | client    |
 +--------+ +----+----+ +------+------+ +----------+ +-----------+
                 |             |
                 v             v
           your instances   Scaleway API
```

| Crate | Layer | Contents |
|---|---|---|
| `scwc-domain` | domain | Catalog entities, budget evaluation, service states, ownership, money. Pure, no I/O |
| `scwc-application` | application | Use cases and ports: lifecycle, catalog, services, application engine, guest execution, budgets, supervisor, delegation |
| `scwc-adapters-scaleway` | adapter | Upstream MCP sessions, contract checks against discovered schemas, result parsing |
| `scwc-adapters-local` | adapter | SQLite store and migrations, OpenSSH executor, credential store, manifest files |
| `scwc-installers` | adapter | Built-in recipes: `script`, `inference-snap`, `anbox-cloud-appliance` |
| `scwc-inference` | adapter | OpenAI-compatible HTTP client with streaming |
| `scwc-mcp-server` | delivery | The 50 local MCP tools |
| `scaleway-client` (`crates/cli`) | delivery, composition root | Commands, agent installers, wiring |
| `scwc-test-support` | tests | Fake cloud, fake upstream MCP server, fake guest, fake clock |

A test enforces the dependency rule with `cargo metadata`.

How a `service deploy` flows:

1. Resolve the service, its hardware and its application from the catalog.
2. Take the service lock. Reuse a running instance if policy allows.
3. For each candidate in order: ask the budget engine and reserve the
   spend. A refused candidate is skipped.
4. Compile the service into an environment revision and hand it to the
   lifecycle: journal the intent, create the server, attach an IP, verify.
   A capacity error moves to the next candidate after cleaning up.
5. Wait for SSH, run the application engine (packages, snaps, files,
   containers, steps, start), run the health checks.
6. Record the instance with its rate, lease and endpoints; release the
   reservation.
7. On any failure after step 4: destroy the runtime through the same
   cleanup, mark the instance failed, release the reservation.

State is one SQLite database (deployments, attempts, resources, journal,
operations, leases, audit, and JSON documents for catalog entries, service
instances, budgets, jobs and notifications). Concurrency is handled with
leases and file locks per environment, per service, for the budget gate and
for the supervisor.

More: [docs/architecture.md](docs/architecture.md),
[docs/lifecycle.md](docs/lifecycle.md),
[docs/design-v2.md](docs/design-v2.md).

## Build, test and install

```
cargo build --locked --release          # target/release/scaleway-client
```

The four gates that must pass before a change is done:

```
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
cargo build --locked --release
```

Tests use fakes only: a scriptable fake cloud, an in-process fake of the
upstream MCP server, a fake guest and a fake clock. They never call
Scaleway and need no credentials. `unsafe` is forbidden; `unwrap`,
`expect` and `panic` are denied outside tests.

Install, update and remove:

```
scripts/install.sh                         # build and copy to ~/.local/bin
scripts/install.sh --agent claude          # and register with an agent
scripts/uninstall.sh                       # remove the binary; state is kept
scaleway-client state backup ~/scwc-backup.sqlite
```

Upgrading an existing installation migrates the database automatically and
keeps its data. See [docs/migration.md](docs/migration.md).

Rules for contributors, human or agent, are in [AGENTS.md](AGENTS.md).

## Reference

| Document | Contents |
|---|---|
| [docs/commands.md](docs/commands.md) | Every command, flag and MCP tool |
| [docs/design-v2.md](docs/design-v2.md) | Catalog, service, budget and delegation design; manifest format |
| [docs/architecture.md](docs/architecture.md) | Layers, services, storage, concurrency, recovery |
| [docs/lifecycle.md](docs/lifecycle.md) | States, ownership proof, cleanup, suspend and resume |
| [docs/finops.md](docs/finops.md) | Cost figures, budgets, supervisor |
| [docs/security.md](docs/security.md) | Threat model, secrets, delegation policy, limitations |
| [docs/agents.md](docs/agents.md) | Agent configuration formats and how they were verified |
| [docs/installers.md](docs/installers.md) | Built-in recipes and live findings |
| [docs/anbox.md](docs/anbox.md) | `anbox run`: on-demand ARM64 Android for testing APKs, device profile, security, limits |
| [docs/estimates.md](docs/estimates.md) | Duration and cost estimates: the file, how it is used and updated |
| [docs/inference-appliance.md](docs/inference-appliance.md) | Inference snap appliance builder: snap registry, API key, workflow, checks, metadata |
| [docs/live-validation.md](docs/live-validation.md) | What ran against real Scaleway, defects found, costs |
| [docs/acceptance.md](docs/acceptance.md) | Status of each requirement |
| [docs/troubleshooting.md](docs/troubleshooting.md) | Common failures and what to do |
| [docs/migration.md](docs/migration.md) | Installing, upgrading, rolling back |
| [docs/upstream-contracts.md](docs/upstream-contracts.md) | What is expected of the upstream `scw` server |
| [docs/SPEC.md](docs/SPEC.md) | The original specification |
