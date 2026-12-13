# Command reference

Every command of the `scaleway-client` binary, and every tool of the local
MCP server. The CLI and the MCP server are two delivery layers over the same
application facade (`crates/application/src/app*.rs`): they parse, call the
facade and render. Budgets, ownership, policy and validation are decided in
the application layer, so both give the same answer and the same error.

Design: `docs/design-v2.md` (section 9). Agent registration:
`docs/agents.md`.

> Which commands and tools ran against real Scaleway, and which only
> against fakes, is recorded in `docs/live-validation.md`.

## Effect classes

| Class | Meaning |
|---|---|
| read | Changes nothing. May read Scaleway through the read-only session. |
| local write | Changes the local state database or a local file only. |
| guest write | Runs a command or writes a file on a guest this client owns. |
| changes runtime | Stops or snapshots a runtime this client owns. |
| billable | May create resources that bill. Passes the budget gate first; a budget can refuse the call (exit code 6, kind `policy_refused`). |
| destructive | May delete cloud resources. Needs an explicit scope or flag. |

## Global options

They may be given before or after the command.

| Option | Meaning |
|---|---|
| `--config <FILE>` | Configuration file. Default `~/.config/scaleway-client/config.toml`. |
| `--profile <NAME>` | Profile alias. Default: the configured default profile. |
| `--json` | Exactly one JSON document on stdout. Errors too: `{"error": {...}, "exit_code": n}`. This includes command lines the argument parser refuses. |
| `-v`, `-vv` | Debug, trace logs on stderr. |
| `--no-color` | No colors. |
| `--request-id <ID>` | Client request ID of a mutation, 1-128 of `[A-Za-z0-9._:-]`. Repeating it replays the first result instead of acting twice. Default: a new ID per invocation. |
| `--as-agent <NAME>` | Attribute usage to an agent, so that a budget with scope `agent:<NAME>` counts it. Also read from `SCALEWAY_CLIENT_AGENT`. 1-63 of `[A-Za-z0-9._-]`. Without it the actor is `cli`. |

`--as-agent` is not `agent install --agent`: the first says who is using the
cloud, the second names the agent program to configure. The design calls the
attribution flag `--agent`; it is spelled `--as-agent` because a global
`--agent` cannot coexist with the `--agent` option that `agent install`,
`agent status`, `agent uninstall` and `skills install` already have.

Two outputs are streams, not one document, even with `--json`:
`monitor --watch` (one document per refresh) and `service job logs --follow`
(refused with `--json`; poll with `--offset` instead).

Exit codes: 0 success, 1 failure, 2 usage or configuration, 3 capability
unsupported upstream, 4 authentication or permission, 5 capacity exhausted
on every candidate, 6 refused by policy or budget, 7 cleanup incomplete
(resources may still bill), 8 ambiguous ownership, 9 busy, 130 interrupted.

Billable commands print one `Billing: ...` reminder on stderr in human mode.

## catalog

Hardware profiles, applications, services, budgets and artifacts
(`docs/design-v2.md`, section 4). Examples are in `catalog/`.

| Command | Effect | Notes |
|---|---|---|
| `catalog list [--kind K]` | read | `K`: `hardware`, `application`, `service`, `artifact`, `budget`. |
| `catalog search <query> [--kind K] [--tag T]...` | read | Text in names, descriptions and tags. Every `--tag` must match. |
| `catalog show <ref> [--kind K]` | read | `<ref>` is `name` (highest version) or `name@version`; an artifact: its ID. `--kind` defaults to `service`. |
| `catalog validate <file>` | read | Checks a manifest and says what `register` would do. Stores nothing. |
| `catalog register <file>` | local write | TOML or JSON. A stored `name@version` is immutable: identical content is a no-op, different content is a conflict. Local files the manifest names are read from its directory. |
| `catalog import <path>` | local write | Every manifest of a file or a directory. |
| `catalog export <dir>` | local write (files) | One TOML file per stored entity. Never overwrites. |
| `catalog remove <ref> --kind K` | local write | Refused (exit 6) while something still refers to the entity. |

```
scaleway-client catalog import catalog/
scaleway-client catalog search web --kind service --tag demo
scaleway-client catalog show web-demo
```

## service

Deploy and use catalog services (`docs/design-v2.md`, sections 5 and 6).
`<instance>` is the service instance ID that `service deploy` returns.

| Command | Effect | Notes |
|---|---|---|
| `service list [--service S] [--state ST] [--all]` | read | `--all` includes destroyed instances. |
| `service estimate <ref> [--hours H]` | read | Per candidate: availability, rate and provenance, ESTIMATED cost, and the budget decision a deploy would get. Default 1 hour. |
| `service deploy <ref> [--lease-secs N] [--no-reuse]` | billable | Budget gate, reuse of a compatible ready instance (unless `--no-reuse`), hardware then zone fallback, install, health checks. A failed deployment is compensated. |
| `service status [<instance>] [--touch]` | read | Without an instance: the list. `--touch` records a use, which postpones idle suspension. |
| `service renew <instance> [--secs N]` | local write | Sets the lease to N seconds from now (default: the service's policy). |
| `service exec <instance> [--sudo] [--timeout N] [--cwd DIR] [--env K=V]... [--secret-env K=REF]... [--script FILE] [-- cmd...]` | guest write | Give `-- cmd...` or `--script`. Exit 1 when the guest command fails. Not replayable: running it twice runs the command twice. |
| `service job start <instance> --name N [--persistent] [--timeout N] [--sudo] [--cwd DIR] [--env K=V]... [--secret-env K=REF]... [--script FILE] [-- cmd...]` | guest write | A detached job that survives the SSH session. `--persistent`: a systemd unit that survives a reboot. |
| `service job status <instance> <job>` | read | State and exit code. |
| `service job logs <instance> <job> [--offset N] [--max-bytes N] [--follow]` | read | A bounded chunk; without `--offset`, the tail. `--follow` polls until the job ends. |
| `service job cancel <instance> <job>` | guest write | TERM, then KILL, to the job's process group. |
| `service job remove <instance> <job>` | guest write | Removes a finished job's directory (and unit). |
| `service job list <instance>` | read | |
| `service upload <instance> <local> <remote> [--mode 0644] [--sudo]` | guest write | `<remote>` is an absolute guest path. Bounded size. |
| `service download <instance> <remote> <local> [--sudo]` | local write (file) | Never replaces an existing local file. |
| `service tunnel <instance> --remote-port P [--local-port L] [--remote-host H]` | read (local port) | Foreground until Ctrl-C. Prints `127.0.0.1:<port>` on stdout. `--local-port 0` (default) picks a free port. |
| `service suspend <instance> [--reason R]` | changes runtime | `stop` mode stops the server; volume and IP still bill. `release` mode snapshots and deletes the runtime; the snapshot bills. The mode is the service's. |
| `service resume <instance>` | billable | Budget gate, then start (or deploy from the retained snapshot) and health checks. |
| `service destroy <instance> [--delete-retained]` | destructive | Destroys the runtime. `--delete-retained` is **DESTRUCTIVE for retained data**: it also deletes the snapshots the instance retained. Never implied. |

`--secret-env K=REF` takes a secret **reference** (`file:<key>` or
`keyring:<service>/<account>`). It is resolved locally and travels to the
guest outside the command line. A value that is not a reference is refused
with exit code 2 and is not echoed. Never put a secret in `--env`.

Guest output is untrusted data: bounded, sanitized, never interpreted.

```
scaleway-client service estimate web-demo --hours 4
scaleway-client --as-agent claude service deploy web-demo
scaleway-client service exec <instance> -- systemctl is-active nginx
scaleway-client service job start <instance> --name train --script ./train.sh
scaleway-client service job logs <instance> <job> --follow
scaleway-client service tunnel <instance> --remote-port 8080
scaleway-client service suspend <instance> --reason "done for today"
scaleway-client service resume <instance>
scaleway-client service destroy <instance>
```

## artifact

| Command | Effect | Notes |
|---|---|---|
| `artifact list`, `artifact show <id>` | read | |
| `artifact build <service-ref> [--keep-runtime] [--unprotected]` | billable | Deploys the service from its clean image, installs, validates, captures and registers the artifact with provenance. The build runtime is destroyed unless `--keep-runtime`. |
| `artifact capture-service <instance> [--unprotected]` | billable (snapshot storage) | Captures a ready service instance. The server is stopped for the snapshot. |
| `artifact restore <id>` | billable (volume storage) | New writable volume from a snapshot. |
| `artifact import <snapshot>` | local write | Registers an existing snapshot, protected and unmanaged. |
| `artifact delete <id> --yes` | destructive | Only an unprotected, unreferenced, managed artifact. |
| `artifact prune <environment>` | read | Retention pruning plan. |

```
scaleway-client artifact build inference-gemma
scaleway-client artifact capture-service <instance>
```

## inference-snap

Inference snap appliances: a Canonical inference snap behind an
authenticated proxy (HTTPS on port 443, or HTTP on port 80), captured as a
validated snapshot. The API key is generated by the client and printed
with the endpoint. See `docs/inference-appliance.md`.

| Command | Effect | Notes |
|---|---|---|
| `inference-snap snaps` | read | The inference snaps known by name, with their documented ports. |
| `inference-snap build <snap> --dry-run` | read | Validates and prints the plan. `--manifest <file>` instead of `<snap>` for a manifest. |
| `inference-snap build <snap> [--name N] [--zone Z] [--type T]... [--channel C] [--cpu] [--allow-plain-http] [--ssh-key F] [--no-capture] [--skip-restore-validation]` | billable | Provision with ordered fallback, install, validate (with a reboot), capture, restore and validate again, register, clean up. `--no-capture` stops after the build validation and keeps the runtime. |
| `inference-snap validate --env <name> [--reboot] [--deployment <id>]` | guest write | Guest checks and external checks on a running runtime. A failed check is in the result (`passed: false`). |
| `inference-snap capture --env <name> [--skip-restore-validation]` | billable | Captures a validated build runtime, proves the snapshot by a restore, registers it, cleans up. |
| `inference-snap deploy --artifact <name> [--allow-unvalidated]` | billable | Appliance name, snapshot name or snapshot ID. Refuses a snapshot never validated by a restore. Generates a new API key and prints it in `access` with the endpoint and the certificate. |
| `inference-snap deploy --artifact <name> --instance <label> [--type T]...` | billable | One more independent instance of the same snapshot (label: 1 to 16 lowercase letters and digits). Environment `<name>-<label>`, own address, key and certificate. |
| `inference-snap destroy --env <name>` | destructive | Every runtime of the appliance, all instances included, verified. The snapshot is kept. |
| `inference-snap destroy --env <name> --delete-snapshot` | destructive | The same, then deletes the snapshot permanently and removes the appliance and its environments from the catalog. Nothing of it bills afterwards. |
| `inference-snap list`, `inference-snap show <name>` | read | State and snapshot metadata. |
| `inference-snap estimate <operation> --env <name> [--type T]` | read | Expected duration and cost of `build`, `deploy`, `validate`, `capture` or `destroy`, from earlier runs. An estimate, not billing. |
| `inference-snap show <name> --show-key` | read | Endpoint, generated API key and certificate of each running runtime. |

MCP: `inference_snap_status`, `inference_snap_build`, `inference_snap_validate`,
`inference_snap_capture`, `inference_snap_deploy`, `inference_snap_destroy`.

## anbox

An on-demand ARM64 Android test environment. Full description:
`docs/anbox.md`.

| Command | Purpose |
|---|---|
| `anbox prepare [--dry-run] [--keep-runtime]` | Build the reusable appliance and prove its snapshot. Billable |
| `anbox run <apk>... [--keep-state] [--open]` | Restore or reuse the appliance, install the APK, print a browser link. Billable |
| `anbox status` | Artifact, runtime, Android instance, estimated cost, shutdown time |
| `anbox open [--browser]` | A new browser link |
| `anbox logs [--package P]` | Logcat of the app |
| `anbox adb -- <args>` | One adb command on the Android instance |
| `anbox screenshot [--output F]` | Download a screenshot |
| `anbox stop` | Destroy the runtime, keep the snapshot |
| `anbox destroy [--delete-artifact]` | Destroy the runtimes; with the flag, the snapshot too |
| `anbox profile [--from-adb]` | Show the device profile or read one from a phone |

`prepare` and `run` take `--zone`, `--type`, `--ssh-key` and `--config`.
Optional configuration: `~/.config/scaleway-client/anbox.toml`
(`config/anbox.example.toml`).

## estimates

| Command | Effect | Notes |
|---|---|---|
| `estimates` | read | Location and content of the estimates file (`docs/estimates.md`). |
| `estimates --init` | local write | Writes the shipped starting values if the file does not exist. Never overwrites. |

Every `inference-snap` command prints one `Estimate:` line before it runs.

## budget

Policies and what was spent against them (`docs/design-v2.md`, section 7).
Usage has three separate figures that are never merged: provider-reported,
ESTIMATED and projected.

| Command | Effect | Notes |
|---|---|---|
| `budget status` | read | Every policy against usage, the caveats, and whether the supervisor runs. |
| `budget list` | read | Stored policies. |
| `budget set <file>` | local write | A `kind = "budget"` manifest. One policy per scope: this replaces it. |
| `budget remove <scope>` | local write | Scope: `account`, `project`, `agent:<name>`, `service:<name>`, `deployment:<id>`. |
| `budget forecast [--scope S]` | read | FORECAST for the hour, day, week and month that contain now. Default scope: `project`. |
| `budget notifications [--since-hours N]` | read | What the supervisor reported. |
| `budget audit [--limit N] [--action PREFIX]` | read | Append-only audit log, newest first. Default 50. Prefixes such as `budget.`, `service.`, `supervisor.`, `upstream.`. |

A budget is a control loop, not a guarantee: provider billing is delayed;
storage, IPs and egress bill while compute is stopped; enforcement works
only while the supervisor runs; Scaleway has no hard spending cap.

```
scaleway-client budget set catalog/budget-project-default.toml
scaleway-client budget status
scaleway-client budget audit --action budget. --limit 20
```

## supervisor

The control loop that enforces budgets and leases. It is an explicit
process; nothing starts it implicitly.

| Command | Effect | Notes |
|---|---|---|
| `supervisor run [--interval SECS]` | changes runtime | Foreground until interrupted. Default 300 s, 10 to 86400. Each tick: reconcile, settle instances left by a crashed process, expire reservations, evaluate policies and apply their actions (notify, suspend idle, reduce concurrency, stop at hard stop, release runtimes only where the policy lists `release_runtime`), then suspend expired leases, instances past `max_runtime_secs` and idle instances. It never deletes snapshots or foreign resources. Prints a summary (ticks, failed ticks) when it stops. A second loop or tick gets exit 9. |
| `supervisor once [--dry-run]` | changes runtime; read with `--dry-run` | One tick. |
| `supervisor status` | read | Last tick, last error, and `stale` when nothing enforces budgets. |
| `supervisor install [--interval SECS] [--dry-run] [--force]` | local write (one file) | Writes the systemd user unit. Needs no configuration and makes no network call. |

`supervisor install` writes
`$XDG_CONFIG_HOME/systemd/user/scaleway-client-supervisor.service`
(`~/.config/systemd/user/...` by default). The unit runs
`<absolute path of this binary> supervisor run --interval N` with
`Restart=on-failure`; `XDG_STATE_HOME` is passed through when it is set at
install time, and so are `--config` and `--profile` when given. It prints
the commands to load and start the unit and **does not run them**:

```
systemctl --user daemon-reload
systemctl --user enable --now scaleway-client-supervisor.service
```

An identical unit is left as it is. A unit that differs is never replaced
without `--force`. `--dry-run` prints the unit and writes nothing.

## resource

Upstream resources by discovery, and delegated management behind the
policy gate (`docs/design-v2.md`, section 8). No tool name is guessed:
everything comes from what the installed `scw` MCP server publishes.

| Command | Effect | Notes |
|---|---|---|
| `resource discover [--namespace NS]` | read | Namespaces, resource kinds and verbs, with the policy decision for each. |
| `resource describe <tool>` | read | Class, confirmation need, ownership-checked arguments and the discovered input schema of one upstream tool. |
| `resource list <kind>` | read | For example `server`, `volume`, `snapshot`, `ip`, `security-group`, `private-network`, `ssh-key`, `image`. The result is sanitized upstream data. |
| `resource manage <tool> [key=value]... [--dry-run] [--yes-foreign]` | billable or destructive, by verb | Reads go through the read-only session. Create, update and actions are allowed only in the configured namespaces, behind the budget gate when they can create billable resources. An update, action or delete of a resource this client does not own, or whose ownership cannot be established, needs `--yes-foreign`. A resource this client created needs no confirmation. Every mutation is audited. `--dry-run` validates and shows what would be sent. |

```
scaleway-client resource discover --namespace instance
scaleway-client resource describe <tool>             # a tool name from `discover`
scaleway-client resource manage <tool> <key>=<value> --dry-run
```

## Commands of the first build

| Command | Effect | Notes |
|---|---|---|
| `discover` | read | What the installed upstream server supports. |
| `config validate` | read | No network call. |
| `env list`, `env show <name>` | read | |
| `env register <manifest>`, `env unregister <name>` | local write | |
| `env build <name> [--capture]` | billable | |
| `env capture <name> [--deployment ID] [--application A] [--application-version V] [--unprotected]` | billable (snapshot storage) | |
| `env deploy <name> [--plan]` | billable; read with `--plan` | |
| `env destroy <name> [--deployment ID]` | destructive | |
| `instance list`, `instance status [<deployment>]` | read | |
| `instance create <name> --type T... (--image I \| --snapshot S) [--zone Z] [--ssh-user U] [--ssh-key FILE] [--script FILE] [--validate FILE]` | billable | Registers an environment called `<name>` and deploys it. |
| `instance exec [--env E \| --deployment ID] [--script FILE] [--sudo] [--timeout N] [-- cmd...]` | guest write | |
| `instance snapshot [--env E] [--deployment ID] [--unprotected]` | billable (snapshot storage) | |
| `cleanup [--dry-run]` | destructive; read with `--dry-run` | |
| `costs [--period YYYY-MM]` | read | |
| `optimize --dry-run` | local write (stores a plan) | |
| `optimize --apply <plan> --yes` | destructive | |
| `monitor [--watch] [--interval N]` | read | |
| `chat <environment>` | billable (provisions or reuses) | |
| `mcp serve`, `mcp list-tools` | see below | |
| `agent install \| status \| uninstall` | local write; `status` is read | `docs/agents.md`. |
| `skills list`, `skills install [names...] [--all] [--agent A] [--dir D]` | read; local write | |
| `operation status <id>`, `operation cancel <id>` | read; local write | |
| `state backup <file>`, `state export <file>`, `state import <file>` | local write (files) | Never overwrite. |

## Local MCP server

```
scaleway-client mcp serve          # stdio, no network listener
scaleway-client mcp list-tools     # the contracts below, as JSON
```

55 tools, all named `scaleway_client_<name>`, with strict input schemas
(`additionalProperties: false`, required fields, closed enums). A result is
`structuredContent` plus the same JSON as text:

```
{"ok": true,  "result": ...}
{"ok": false, "error": {"kind", "class", "message", "recovery", ...}, "exit_code": n}
```

`kind` and `exit_code` are the CLI's (`policy_refused` and 6 for a budget
refusal). Every description states the effect class, and every billable
tool says that budgets are enforced and can refuse.

**Attribution.** Calls are attributed to `--as-agent` (or
`SCALEWAY_CLIENT_AGENT`) given to `mcp serve`; else to the MCP client's own
name from initialization (`clientInfo.name`, lowercased, other characters
replaced by `-`); else to `mcp`.

**Long-running tools** take `wait` (default `true`). With `wait: false` the
server starts the work in a task of its own process and returns at once:

```
{"status": "accepted", "client_request_id": "...", "poll": "get_operation_status"}
```

Poll `get_operation_status` with the same `client_request_id` (or with the
operation ID). `cancel_operation` takes either too. A call the application
refuses before any operation is recorded returns that error instead of
`accepted`. When the server stops, it requests cancellation of the work that
still runs and waits for it, so a deployment cancelled before `ready` is
compensated; an operation whose process died is reported as interrupted.

**Paths.** `service_transfer.local_path` and `instance_create.ssh_key_path`
are paths on the machine that runs the MCP server, not in the agent's
sandbox. `catalog_register` takes manifest text: relative file references
are not available over MCP (inline the content, or use the CLI).
`instance_create.script` is script text; the server stores it under
`$XDG_STATE_HOME/scaleway-client/instance-scripts/`.

**No tunnel tool.** A tunnel is a foreground process: use
`scaleway-client service tunnel`.

Required parameters are in bold.

| Tool | Effect | `wait` | Parameters |
|---|---|---|---|
| `discover_capabilities` | read | | profile |
| `validate_connection` | read | | profile |
| `list_environments` | read | | — |
| `get_environment` | read | | **environment** |
| `list_resources` | read | | profile |
| `get_deployment` | read | | **deployment** |
| `get_operation_status` | read | | operation or client_request_id (exactly one) |
| `get_consumption` | read | | profile, period |
| `estimate_deployment_cost` | read | | **environment**, **hours** |
| `find_idle_resources` | read | | profile |
| `find_orphaned_resources` | read | | profile |
| `register_environment` | local write | | **manifest_toml**, **client_request_id** |
| `build_environment` | billable | yes | **environment**, capture, **client_request_id** |
| `capture_environment` | billable | | **deployment**, application, application_version, **client_request_id** |
| `restore_volume` | billable | | **profile**, **artifact**, **client_request_id** |
| `deploy_environment` | billable | yes | **environment**, plan_only, **client_request_id** |
| `install_application` | billable | | **deployment**, **client_request_id** |
| `destroy_environment_runtime` | destructive | | **deployment**, **client_request_id** |
| `cleanup_failed_deployments` | destructive | | **profile**, dry_run, **client_request_id** |
| `plan_optimization` | local write | | **profile** |
| `apply_optimization` | destructive | | **profile**, **plan**, **authorize**, **client_request_id** |
| `cancel_operation` | local write | | operation or client_request_id (exactly one) |
| `resource_discover` | read | | profile, namespace, tool (describe one tool), kind (list resources of a kind) |
| `resource_manage` | billable / destructive, by verb | yes | **profile**, **tool**, arguments (object of strings), dry_run, confirm_foreign, **client_request_id** |
| `catalog_search` | read | | query, kind, tags |
| `catalog_get` | read | | **kind**, **reference** |
| `catalog_register` | local write | | **manifest**, format (`toml`, `json`), **client_request_id** |
| `catalog_remove` | local write | | **kind**, **reference**, **client_request_id** |
| `artifact_build` | billable | yes | **service**, keep_runtime, unprotected, **client_request_id** |
| `artifact_capture` | billable | yes | **instance**, unprotected, **client_request_id** |
| `service_estimate` | read | | **service**, hours (default `"1"`) |
| `service_deploy` | billable | yes | **service**, lease_secs, reuse, **client_request_id** |
| `service_execute` | guest write | | **instance**, mode (`run`, `job_start`, `job_status`, `job_cancel`, `job_list`, `job_remove`), argv or script, sudo, timeout_secs, cwd, env, secret_env (references only), job, job_name, persistent, client_request_id (required by `job_start`, `job_cancel`, `job_remove`) |
| `service_status` | read | | instance (omit to list), touch, service, state, all |
| `service_logs` | read | | **instance**, **job**, offset, max_bytes |
| `service_transfer` | guest write | | **instance**, **direction** (`upload`, `download`), **local_path**, **remote_path**, mode, sudo, **client_request_id** |
| `service_suspend` | changes runtime | yes | **instance**, reason, **client_request_id** |
| `service_resume` | billable | yes | **instance**, **client_request_id** |
| `service_destroy` | destructive | yes | **instance**, **delete_retained** (must be stated), **client_request_id** |
| `budget_status` | read | | since_hours (for the notifications) |
| `budget_configure` | local write | | **action** (`set`, `remove`), manifest, format, scope, **client_request_id** |
| `cost_forecast` | read | | scope |
| `usage_optimize` | read (plan) / destructive (apply) | | **profile**, **action** (`plan`, `apply`), plan, confirm, **client_request_id** |
| `instance_create` | billable | yes | **name**, **types**, image or snapshot, zone, ssh_user, ssh_key_path, script, profile, **client_request_id** |

`budget_status` returns the budget status of the CLI (policies, caveats,
supervisor state) with the supervisor's `notifications` added.

CLI commands without an MCP tool: `service tunnel` (foreground process),
`service renew`, `catalog validate`, `catalog import`, `catalog export`
(they read or write local paths), `budget audit`, `supervisor run`, `once`
and `install` (the supervisor is the owner's process, not an agent's),
`chat`, `agent`, `skills`, `state`, `config validate`.
