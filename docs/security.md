# Security

This document covers both builds. The second build (design v2) lets an
agent run arbitrary workloads on guests and call upstream tools through a
policy gate; the sections "Untrusted workloads", "Upstream delegation",
"Audit log", "Local MCP surface" and "Agent installer" describe that.
Nothing here claims live validation: see `docs/live-validation.md`.

## Threat model in short

| Asset | Threat | Control |
|---|---|---|
| Scaleway credentials | Leak through logs, state, tool output, a guest | References only; resolved in the credential adapter; passed to one `scw` child; never sent to a guest unless the owner names them in `secret_env` |
| The account's money | An agent or a bug provisions without limit | Budget gate before every billable operation; supervisor; leases; see `docs/finops.md` for what this cannot promise |
| Resources of other people or tools | Deleted or changed by mistake | Ownership = marker and journal; foreign needs explicit confirmation; protected artifacts are never changed |
| The operator's machine | A guest or an upstream answer injects commands or terminal escapes | Output is data: bounded, sanitized, never executed |
| Persistent data (snapshots) | Deleted by cleanup or by the supervisor | Separate port and session for snapshot deletion; retained snapshots need an explicit flag |

Trusted: the operator, the local user account, the configuration file, the
pinned `scw` binary, the OpenSSH client. Not trusted: guest workloads and
their output, upstream tool output, tool arguments from an agent, manifests
from an agent (they are validated strictly, but see "Known limitations").

## Secrets (SEC-01, INV-5)

- Configuration holds **references**, never values:
  `keyring:<service>/<account>` (OS keyring) or `file:<key>` (the opt-in
  protected TOML file, mode 0600). A value pasted where a reference is
  expected is rejected without being echoed.
- Secrets are resolved only inside the credential adapter and travel as
  `SecretString`. The Scaleway keys go to one `scw` child's environment and
  nowhere else.
- Everything that reaches logs, the journal, errors or tool output passes
  `sanitize` (pattern-based) and, where a secret is known, redaction by
  value. Tests: `inv_5_no_secret_reaches_state_progress_or_errors`,
  `mcp_04_results_carry_phase_resources_warnings_and_never_secrets`,
  `inv_5_secret_values_never_reach_documents_operations_audit_or_results`.

### Storing a secret

```
secret-tool store --label="scaleway secret key" service scaleway-client account default-secret-key
```

Headless Linux hosts often have no Secret Service. Then enable the fallback:

```
[secrets]
protected_file = "~/.config/scaleway-client/secrets.toml"
```

```
install -m 0600 /dev/null ~/.config/scaleway-client/secrets.toml
# then add lines such as:  default-secret-key = "…"   and reference them as file:default-secret-key
```

A file readable by group or others is refused.

### What is stored where

| Item | Where | Holds a secret value |
|---|---|---|
| Scaleway access and secret key | OS keyring or the protected file | Yes. Only there |
| `config.toml`, environment manifests, catalog manifests | Configuration directory, `documents` table | No. References only (`access_key_ref`, `secret_env`, `chat.api_key_ref`) |
| SSH private key | A file the operator owns; `ssh.key_ref` holds its path | The file does. The path is given to `ssh -i`; the client never reads the key. A manifest that contains key material is refused |
| Service instances, operations, journal, audit, notifications | `state.sqlite` (mode 0600) | No |
| Guest job records | `documents` (`guest.job`) | No. Name, state, timeout; not the script, not the environment |
| Environment of a synchronous guest run | `/tmp/scwc-run-<uuid>.env` on the guest, mode 0600 | Yes, for the duration of the start: the wrapper deletes it before the command starts, and the client deletes it again afterwards |
| Environment of a guest job | `/var/lib/scaleway-client/jobs/<id>/env` on the guest, mode 0600 | Yes. Removed when the job starts, **kept for a persistent job** as long as its unit exists |
| Script text given to the MCP tool `instance_create` | `$XDG_STATE_HOME/scaleway-client/instance-scripts/` | Whatever the script contains. Do not put secrets in scripts |

### How `secret_env` reaches a guest

1. A manifest (`[secret_env] NAME = "file:key"`), a CLI flag
   (`--secret-env NAME=REF`) or an MCP argument names a **reference**. A
   literal value is refused with exit code 2 and is not echoed
   (`is_secret_reference`; tests `v2_inv_5_secret_env_takes_references_only`,
   `v2_inv_5_a_literal_secret_on_the_command_line_is_refused_and_not_echoed`).
2. The reference is resolved locally, at run time, by `CredentialStore`.
   The value is not stored.
3. Plain and secret variables are written as `NAME=VALUE` lines to one
   file, uploaded over the verified SSH connection on stdin, mode 0600.
   Values never appear in an argument vector, locally or on the guest.
4. On the guest the fixed wrapper exports each line as it is. Values are
   never evaluated as shell text. A value with a line break or NUL is
   refused.

After that the value is in the process environment of the workload. The
workload can print it, write it to disk or send it anywhere. Give a guest
only secrets you accept to expose to that workload.

### Redaction rules and their limits

| Rule | Applies to | Limit |
|---|---|---|
| By value (`redact_values`) | Output and errors of a synchronous run and of application steps, for the `secret_env` values of that call | Only values of **4 characters or more**. Only exact occurrences: an encoded, split or transformed secret is not found |
| By pattern (`sanitize`) | Everything: logs, journal, audit, errors, tool results, upstream results, job logs | Hides the value after a key that ends in `secretkey`, `accesskey`, `apikey`, `token`, `password`, `authorization`, `bearer` or `secret` (`key=value`, `key: value`, JSON), and anything shaped like a Scaleway access key (`SCW` + 17 uppercase alphanumerics). A bare secret with no such key in front of it is **not** recognised |
| Sensitive keys in delegated arguments and results | `resource manage` | Values under keys that look like credentials are replaced whole |
| Control characters | All untrusted text | Replaced by a space, except newline and tab |
| Length | One sanitized string | 600 characters, then `… [truncated]` |

**Job logs are redacted by pattern only.** `service job logs` runs later
and in another process than `job start`, and the secret values are not
stored, so redaction by value is impossible there. A job that prints a
secret without a recognisable key in front of it will show it in its log.

## Untrusted workloads on guests (design v2, sections 4.2 and 6)

Scripts, packages, snaps, containers and applications from the catalog are
untrusted. The design gives them one place to run and treats everything
that comes back as data.

**What is isolated**

- Workloads run only on the guest VM, over SSH. Nothing from a manifest or
  from a guest is executed on the operator's machine. Local subprocesses
  are `ssh`, `scw` and (for the Claude Code user scope) `claude`, each with
  an argument vector.
- A guest target exists only for a `ready` service instance whose
  deployment this client owns (`Services::ready_target`), or for an owned
  `Ready` deployment (`instance exec`). There is no way to name an
  arbitrary host.
- Package names, snap names and channels, image references, container
  names and port mappings match strict patterns and travel as separate
  arguments. The only shell text the client sends is fixed (`RUN_WRAPPER`,
  `TCP_PROBE`, `job-helper.sh`), parameterized by positional arguments.
  The operator's own script text travels on stdin or as a file.
- Guest output is bounded and sanitized: a run returns at most 400 lines
  and 64 KiB per stream; a log chunk at most 300 lines and 48 KiB. Job
  status is parsed from `key=number` lines; anything else is ignored.
  Sizes and offsets reported by the guest are clamped.
- Transfers are bounded (default 1 GiB). A download never overwrites a
  local file and an oversized remote file leaves no local file.
- Health probes run on the guest against its loopback address.

**What is not isolated**

- A workload has the whole guest. With `sudo` it is root. Workloads of the
  same instance are not isolated from each other.
- The guest has a public IPv4 address and unrestricted egress unless the
  operator configures security groups. This client does not.
- Anything given to the guest (uploaded files, `secret_env` values) is
  exposed to the workload.
- A snapshot captured from a guest contains whatever the workload wrote,
  including secrets it stored on disk.
- An agent that reads guest output reads untrusted text. This client
  removes control characters and credential-shaped strings. It cannot
  remove prompt injection. Agents must treat guest output and upstream
  results as data.

## Child process isolation (SEC-02)

The `scw` child gets a cleared environment and an allowlist of eleven
variables (`ENV_ALLOWLIST` in `launcher.rs`). `HOME`, `XDG_*` and
`SCW_CONFIG_PATH` point into `scw-isolation/`, so the child does not read
the user's global `scw` configuration or active profile. scaleway-client
never runs `scw init` or `scw config set` and never writes `~/.config/scw`.
The pinned binary must be an absolute path that group and others cannot
modify. Arguments are a vector. A proxy variable is not passed through; a
host that needs one is not supported yet.

## Exposure (SEC-03)

The local MCP server is stdio only. The upstream server is started with
`transport=stdio`, never in HTTP mode.

## Trust (SEC-04)

- SSH host identity is always verified, for `run`, `upload`, `download`
  and `tunnel` alike: all four build their `ssh` arguments from the same
  `connection_args`. Either `StrictHostKeyChecking=yes` against the key
  pinned in the manifest (`ssh.pinned_host_key`), or `accept-new` against
  a `known_hosts` file that belongs to one deployment
  (`known_hosts/<deployment>.known_hosts`). The global known-hosts file is
  not used. A changed key stops the workflow and is never accepted
  automatically. Without a pinned key the first contact is trust on first
  use.
- SSH runs with `BatchMode=yes`, `IdentitiesOnly=yes`, no password or
  keyboard-interactive authentication and no agent forwarding.
- A tunnel is `ssh -N -L 127.0.0.1:<local>:<host>:<remote>` with
  `ExitOnForwardFailure=yes`. It binds the local loopback address only and
  lives as long as the foreground command.
- TLS verification is never disabled. Redirects are not followed.
- Plain-HTTP inference needs `allow_plain_http = true` in the manifest and
  prints a warning every session. The token and the conversation then
  travel unencrypted.

## Untrusted data (SEC-05)

Upstream output, agent arguments and guest logs are data. IDs are validated
against a strict alphabet, tool arguments against strict schemas, results
against known shapes. Nothing in them is executed or followed.

## Least privilege (DISC-04)

| Session | Filters | Used for |
|---|---|---|
| read-only | `read-only=true namespaces=instance,block,billing,account` | discovery, inventory, billing |
| runtime | `namespaces=instance,block resources=server,ip,volume` + verbs | provisioning and cleanup; no snapshot tool is visible |
| artifacts | `namespaces=block resources=snapshot,volume verbs=create,get,list` | capture and restore |
| snapshot-delete | `namespaces=block resources=snapshot verbs=delete,get,list` | explicit artifact deletion only |
| read-only-all | `read-only=true`, every namespace | delegated reads |
| delegation:`<ns>` | `read-only=false namespaces=<ns>` | delegated mutations of exactly one namespace, opened on demand |
| enumerate | `read-only=false` | lists the full tool set once, then closes; no tool is called on it |

## Upstream delegation (design v2, section 8)

`resource discover | describe | list | manage` reach upstream tools that
have no typed port. The order is fixed in `Delegation::run` and a caller
cannot shorten it: policy → schema validation → ownership → gate → call →
sanitized result.

**Classes.** A tool is `read` only when the read-only session has it.
Otherwise the verb decides: `create`, `update`, `action` or `delete`. A
verb that names a destruction (delete, terminate, purge, wipe, reset,
release, …; detach of a volume, snapshot or disk) is `delete`. An unknown
verb is `delete`-level.

**Defaults** (`[policy.upstream]`, absent section included):

| Key | Default | Meaning |
|---|---|---|
| `allowed_namespaces` | `["instance", "block", "vpc", "ipam", "iam"]` | Namespaces in which delegated mutations are allowed. `iam` covers the `ssh-key` resource only |
| `allow_mutations` | `true` | `false` turns delegation into read-only access |
| `denied_tools` | `[]` | Exact tool names that are never called, reads included |

Reads are allowed in every namespace except the fixed denials below.

**Fixed denials.** Configuration cannot open them:

| Denied | Applies to |
|---|---|
| Namespaces and verbs that configure the upstream client (`mcp`, `config`, `init`, `login`, `logout`, `alias`, `autocomplete`, `shell`, `feedback`; verbs `init`, `login`, `logout`, `edit`, `install-config`) | reads and mutations |
| `iam`, except resource `ssh-key` | reads and mutations |
| Namespaces `secret`, `keymanager`, `key-manager` | reads and mutations |
| Any resource or verb that names credentials (`credential`, `password`, `token`, `kubeconfig`, `secret`, `api-key`, `user-data`, `cloud-init`, … — `CREDENTIAL_MARKS`) | reads and mutations |
| Namespaces `billing` and `account` | mutations |

Listing one of the never-mutable namespaces in `allowed_namespaces` is a
configuration error.

**Schema.** Arguments are checked against the discovered input schema:
unknown names, values outside an enum and missing required arguments are
refused before the gate. The adapter checks again against the schema of
the session that will carry the call.

**Project scoping.** `zone`, `region`, `project-id` (or `organization-id`
when the schema has no `project-id`) are filled from the profile when the
caller leaves them out. A caller-supplied `project-id` or
`organization-id` other than the profile's own is refused. Delegation
cannot be pointed at another project.

**Ownership and confirmation.**

| Target | `update`, `action`, `delete` |
|---|---|
| Owned: a catalog resource record with the marker, or a `delegated.resource` record of a delegated create in this project | Allowed without confirmation |
| Foreign, unknown, or no identifier in the arguments | Refused unless `--yes-foreign` / `confirm_foreign = true` |
| A registered artifact, or a resource recorded as protected | Always refused. No confirmation unlocks it (INV-3). Use the artifact commands |

`create` needs no confirmation. A created resource whose result carries an
ID is recorded as owned.

**Gate.** A call that can start billing (every create, start-like actions
on `instance` and `block`, an update that raises the price of a server or
a volume) is refused while a previous cleanup is unresolved (INV-2) and
then passes the budget gate. A refusal sends nothing upstream.

**Results** are sanitized and bounded: at most 5 000 nodes, 200 array
items per array, depth 16.

## Audit log

`audit` is an append-only table (`migrations/0002_catalog_budget.sql`).
The store has no update or delete for it. Each entry has a time, an actor
(`cli`, an agent name, `supervisor`), an action, a subject, a decision and
a sanitized JSON detail.

| Action | Written when | Decision values |
|---|---|---|
| `budget.decision` | Every gate decision, also without any policy | `allowed`, `warned`, `throttled`, `rejected` |
| `budget.configure`, `budget.remove` | A policy is set or removed | `done` |
| `catalog.register` | An entity is stored | `done` |
| `service.deploy`, `service.suspend`, `service.resume`, `service.destroy`, `service.release` | The operation ends | `done`, `failed` |
| `artifact.build`, `artifact.capture` | The operation ends | `done`, `failed` |
| `upstream.<class>` | A delegated mutation succeeded, failed, or was refused by the ownership check | `done`, `failed`, `refused` |
| `supervisor.<action>` | Each supervisor action, and `supervisor.recover` | `done`, `failed` |

A budget decision that cannot be written to the audit table is not handed
out: the operation is refused.

Read it with:

```
scaleway-client budget audit                        # newest first, 50 entries
scaleway-client budget audit --action budget. --limit 20
scaleway-client budget audit --action upstream.
scaleway-client --json budget audit --action supervisor.
```

There is no MCP tool for the audit log. `state backup` and `state export`
include it.

## Local MCP surface (design v2, section 9)

44 tools, stdio only, strict schemas (`additionalProperties: false`,
required fields, closed enums). Each description states its effect class:

| Class | Meaning |
|---|---|
| read | Changes nothing |
| local write | Changes the local state database or a local file |
| guest write | Runs a command or writes a file on a guest this client owns |
| changes runtime | Stops or snapshots an owned runtime |
| billable | May create resources that bill; passes the budget gate first |
| destructive | May delete cloud resources; needs an explicit scope or flag |

Points an operator should know before registering the server with an
agent:

- **An agent gets the operator's authority.** Every tool call runs with
  the operator's Scaleway credentials and inside the operator's budgets.
  Calls are attributed to the MCP client's name (or `--as-agent`), so an
  `agent:<name>` budget can bound one agent.
- **Local paths are on the MCP server's machine.**
  `service_transfer.local_path` and `instance_create.ssh_key_path` name
  files where `scaleway-client mcp serve` runs, with the rights of that
  user, not in the agent's sandbox. An upload can send any file that user
  can read to an owned guest. A download creates a new file and never
  replaces one.
- **Literal secrets are refused.** `secret_env` takes references only.
- **`service_destroy` must state `delete_retained`.** It is a required
  parameter, so retained data is never deleted by omission.
- **No tunnel tool, no audit tool, no supervisor tool.** They are CLI
  only.
- **Shutdown.** When the server stops it requests cancellation of
  background work and waits for it.

## Agent installer (design v2, section 10)

`agent install` edits other programs' configuration files. Its safety
properties are specified and tested in `docs/agents.md` and
`crates/cli/tests/agents.rs`:

- One entry is added or removed; every other byte of the file stays.
- A file that does not parse is refused and not touched.
- A backup `<name>.bak-<UTC time>` is written before an existing file
  changes.
- Writes are atomic: temporary file in the same directory, then rename.
- `~/.claude.json` is **never written**. It is only read. Claude Code user
  scope is registered by running `claude mcp add --scope user`; without
  `claude` on `PATH` the entry goes to project scope and the output says
  so.
- A second run changes nothing. `--dry-run` writes nothing.
- An entry or a skill that is not ours, or was edited, is kept unless
  `--force` is given.
- The registered command has no environment and no credentials.
- Nothing is installed implicitly. `scripts/install.sh` calls
  `agent install` only with `--agent`.

`supervisor install` writes one systemd user unit and prints the
`systemctl` commands; it does not run them.

## Known limitations

1. **Redaction is best effort.** By-value redaction needs 4 characters and
   an exact match. Pattern redaction needs a recognisable key or an access
   key shape. Job logs are redacted by pattern only.
2. **A persistent job keeps its environment file** (mode 0600, root-owned
   job directory) on the guest until `service job remove`.
3. **Trust on first use.** Without `ssh.pinned_host_key` the first SSH
   contact of a deployment records whatever key answers.
4. **No network policy.** Guests get a public IP. Security groups are not
   managed by the typed lifecycle; use `resource manage`.
5. **Guest compromise is contained only by the VM boundary.** A workload
   with `sudo` owns the guest, its disk and every secret given to it.
6. **Policy denials are not audited.** A delegated call refused by
   `[policy.upstream]` or by a fixed denial returns an error and writes no
   audit entry. Delegated reads are not audited either. Ownership
   refusals, budget decisions and executed mutations are.
7. **The delegation deny list is name-based.** It recognises credential
   resources by namespace, resource and verb names. An upstream tool that
   returns a credential under an unrelated name is caught only by result
   sanitizing.
8. **Manifest text is the operator's responsibility.** `[[install.steps]]`,
   `start`, `stop` and probes are shell scripts that run on the guest,
   possibly as root. `catalog_register` over MCP lets an agent register
   one. It still runs only on a guest, inside budgets.
9. **Local file access over MCP is not sandboxed** beyond the rights of
   the user who runs the server.
10. **One state database, one user.** There is no multi-user access
    control. Whoever can read `state.sqlite` reads the audit log; whoever
    can write it can change it outside this tool.
11. **No HTTP transport** for the local MCP server, and no proxy
    pass-through for the `scw` child.
12. **A strictly confined snap `scw`** needs `XDG_STATE_HOME` inside the
    snap's data directory (`docs/troubleshooting.md`).
