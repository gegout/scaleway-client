# Installing and upgrading to version 2

Version 2 adds the catalog, services, budgets and the supervisor, guest
execution, upstream delegation and agent integration
(`docs/design-v2.md`). This page covers a fresh install, an upgrade of an
existing first-build installation, and the way back.

Nothing here claims that the second build was validated against live
Scaleway: see `docs/live-validation.md`.

## What changes for an existing installation

| Item | Change | Action needed |
|---|---|---|
| Binary | One new `scaleway-client`. Existing commands stay | Install it (below) |
| State database | Migration `0002` adds one table, `audit`. Version 1 tables and data are not touched. New entities are rows of the existing `documents` table | None. It runs by itself the first time the new binary opens the database |
| `config.toml` | Two optional sections: `[policy.upstream]`, `[policy.cost.storage]` | None. Without them the defaults apply |
| Environment manifests (`env register`) | No change | None |
| Registered environments, artifacts, deployments, journal | Kept as they are | None |
| Local MCP server | 50 tools instead of 22. The 22 old tools are unchanged | Reload the server in your agent |
| Skills | 15 instead of 8 | `agent install`, on request |
| Global flags | New: `--as-agent <name>` (and `SCALEWAY_CLIENT_AGENT`) | None |

## 1. Back up first

Do this **with the old binary, before installing the new one**. The new
binary migrates the database as soon as it opens it, so a backup taken
afterwards is already at schema version 2.

```
scaleway-client cleanup --dry-run        # nothing should be half-finished
scaleway-client instance status
scaleway-client state backup ~/scaleway-client-state-v1.sqlite
```

`state backup` writes a consistent copy with mode 0600 and never
overwrites a file. Stop any `monitor --watch` or `mcp serve` process of
the old version before you continue, so that only one version writes.

## 2. Install or update the binary

From a checkout of the repository:

```
scripts/install.sh                          # build and install only
scripts/install.sh --agent claude           # the same, then `agent install --agent claude`
scripts/install.sh --agent codex --skills none
```

What the script does (`scripts/install.sh`):

- runs `cargo build --locked --release`;
- copies the binary to `${PREFIX:-$HOME/.local}/bin/scaleway-client`
  (mode 0755), replacing an older one;
- creates `${XDG_CONFIG_HOME:-$HOME/.config}/scaleway-client` (mode 700);
- keeps an existing `config.toml`. Only when there is none, it places
  `config.toml.example` (mode 0600) next to where the configuration goes;
- with `--agent NAME`, and only then, runs
  `scaleway-client agent install --agent NAME --skills <all|none|list>`.

It can be run again. It never uses sudo, never touches `~/.config/scw`,
never starts the supervisor and never contacts Scaleway. It needs stable
Rust (`cargo` on `PATH`; on this project's machines Rust lives in
`~/.cargo/bin`).

`scripts/uninstall.sh --yes` removes only the binary. Configuration, state
and cloud resources are kept.

## 3. Database migration 0001 → 0002

- It is automatic. The first command of the new binary that opens the
  state database applies `migrations/0002_catalog_budget.sql` in one
  transaction and records version 2 in `schema_migrations`.
- Existing data is kept: the migration only creates the `audit` table.
  Test: `cat_04_a_version_1_database_migrates_to_version_2_with_its_data`.
- Each migration is applied once. Running the new binary again changes
  nothing.
- This binary refuses a database whose schema is newer than it supports
  ("state database is at schema version N, newer than this binary
  supports"). Do not rely on an older binary doing the same with a
  migrated database: roll back by restoring the backup (section 9).

Check:

```
scaleway-client config validate
scaleway-client env list                 # your environments are still there
scaleway-client instance status
scaleway-client budget audit --limit 5   # the new table answers (empty at first)
```

## 4. New configuration sections

Both are optional. Unknown keys are rejected, so copy the names exactly.

### `[policy.upstream]` — what delegation may do

```
[policy.upstream]
allowed_namespaces = ["instance", "block", "vpc", "ipam", "iam"]   # default
allow_mutations = true                                              # default
denied_tools = []                                                   # default
```

| Key | Default | Meaning |
|---|---|---|
| `allowed_namespaces` | `instance`, `block`, `vpc`, `ipam`, `iam` | Namespaces in which `resource manage` may create, update or run actions. `iam` covers `ssh-key` only |
| `allow_mutations` | `true` | Set `false` to make delegation read-only |
| `denied_tools` | empty | Exact upstream tool names that are never called |

Credentials, identity, billing, account and the upstream client's own
configuration cannot be opened here; naming one of those namespaces is a
configuration error. Details: `docs/security.md`, "Upstream delegation".

The section is not in `config.example.toml`. Add it by hand if you want
other values than the defaults.

### `[policy.cost.storage]` — storage and IP prices for estimates

```
[policy.cost.storage]
volume_gb_month   = { amount = "<price per GB and month>", currency = "EUR" }
snapshot_gb_month = { amount = "<price per GB and month>", currency = "EUR" }
ip_hour           = { amount = "<price per hour>", currency = "EUR" }
```

There are no defaults and no built-in prices: without the section storage
is not estimated, and a capture or restore under a monetary budget is
allowed with a warning. Each key is optional; all must use one currency.
A monthly price is prorated per hour as price / 730. Details:
`docs/finops.md`, "Storage rates".

`[policy.cost.rates."<TYPE>"]` already existed. With budgets it matters
more: a hardware type with no known hourly rate is refused under any
monetary limit.

## 5. Register the example catalog

The repository ships examples in `catalog/`: three hardware profiles, four
applications, three services and one budget.

1. **Adapt the SSH key first.** Each service manifest has

   ```
   [ssh]
   user = "root"
   key_ref = "~/.ssh/id_ed25519"
   ```

   Set `key_ref` to the path of your private key. The value is handed to
   `ssh -i` as it is. The matching **public** key must already be
   registered in Scaleway IAM for the project: an image takes its
   authorized keys at boot (`docs/troubleshooting.md`). A stored
   `name@version` is immutable, so edit the files **before** registering.
   To change a registered service later, register a new `version`.

2. **Decide about the example budget.** `catalog import catalog/` also
   stores `catalog/budget-project-default.toml`: 5 EUR per day and 60 EUR
   per month for the `project` scope, at most 2 instances and 1 GPU, at
   most 1.50 EUR per hour. If you do not want it, register the other files
   one by one, or run `scaleway-client budget remove project` afterwards.

3. Validate, then import:

   ```
   scaleway-client catalog validate catalog/service-web-demo.toml
   scaleway-client catalog import catalog/
   scaleway-client catalog list
   scaleway-client catalog show web-demo
   ```

   The import parses every file before it stores anything, and registers
   hardware and applications before the services that refer to them.
   Importing the same content again is a no-op.

4. Secrets that examples refer to are references. The Anbox example needs
   `keyring:scaleway-client/ubuntu-pro-token`; store it before deploying
   (`docs/security.md`, "Storing a secret").

`service estimate <service> --hours N` is read only and shows what a
deploy would do. `service deploy` is billable.

## 6. Set a budget and run the supervisor

```
scaleway-client budget set catalog/budget-project-default.toml   # or your own manifest
scaleway-client budget status
```

There is one policy per scope; `budget set` replaces it. Scopes:
`account`, `project`, `agent:<name>`, `service:<name>`,
`deployment:<id>`.

The gate refuses new spend by itself. **Everything else — suspending idle
instances, expired leases and instances over budget — happens only while
the supervisor runs.**

```
scaleway-client supervisor once --dry-run     # what one tick would do; changes nothing
scaleway-client supervisor run --interval 300 # foreground loop
```

To keep it running, install the systemd user unit. This is done only on
your request and starts nothing by itself:

```
scaleway-client supervisor install --dry-run  # prints the unit
scaleway-client supervisor install            # writes ~/.config/systemd/user/scaleway-client-supervisor.service
systemctl --user daemon-reload
systemctl --user enable --now scaleway-client-supervisor.service
scaleway-client supervisor status
```

The unit runs `<absolute path of the binary> supervisor run --interval N`
with `Restart=on-failure`. `--config`, `--profile` and `XDG_STATE_HOME`
are written into it when they are set at install time. An identical unit
is left as it is; a different one is replaced only with `--force`. Run
`supervisor install` again after moving the binary. After starting it,
confirm with `supervisor status` that ticks succeed: the unit's process
must be able to read the same configuration and secrets as your shell.

A real supervisor tick can stop servers and take snapshots. It is a cloud
mutation; start it only when you mean to.

## 7. Register the MCP server and the skills with an agent

Only on request:

```
scaleway-client agent install --agent claude --dry-run
scaleway-client agent install --agent claude          # or codex, opencode, antigravity, generic
scaleway-client agent status
```

`agent install` registers `scaleway-client mcp serve` in that agent's
configuration and copies the 16 skills. It keeps every unrelated setting,
backs up any file it changes, and changes nothing on a second run. Paths,
formats, what was verified for each agent, and the `--scope`,
`--config-path`, `--skills-dir` and `--skills` options are in
`docs/agents.md`.

If the old MCP server was registered by hand
(`claude mcp add scaleway-client -- scaleway-client mcp serve`), the
registration stays valid: restart the agent so that it starts the new
binary and sees the 50 tools. Skills installed earlier with
`skills install` are never overwritten; `agent status` shows their state.

To bound what one agent may spend, give it a budget of scope
`agent:<name>`. MCP calls are attributed to the MCP client's name unless
`mcp serve --as-agent <name>` is used; CLI calls with `--as-agent <name>`
or `SCALEWAY_CLIENT_AGENT`.

## 8. After the upgrade

```
scaleway-client discover                 # what the installed scw supports
scaleway-client resource discover        # what delegation allows, per tool
scaleway-client cleanup --dry-run
```

## 9. Rolling back

Roll back by restoring the backup of section 1 with the old binary.

1. Stop everything of version 2 that runs:

   ```
   systemctl --user disable --now scaleway-client-supervisor.service   # if installed
   ```

   and stop `supervisor run`, `mcp serve` and `monitor --watch` processes.

2. **Destroy what version 2 created** while the new binary is still
   installed: `service list`, then `service destroy <instance>` for each
   (add `--delete-retained` only if the retained snapshots must go), then
   `cleanup --dry-run`. The old state knows nothing about resources
   created after the backup. After a rollback they would be marked
   resources without a record: they block provisioning and are never
   adopted or deleted automatically.

3. Keep a copy of the version 2 state, in case you return:

   ```
   scaleway-client state backup ~/scaleway-client-state-v2.sqlite
   ```

4. Install the old binary (for example `scripts/install.sh` from the old
   checkout).

5. Put the backup in place. The state directory is
   `$XDG_STATE_HOME/scaleway-client` (default
   `~/.local/state/scaleway-client`):

   ```
   cd ~/.local/state/scaleway-client
   mkdir -p ../scaleway-client-v2-aside
   mv state.sqlite state.sqlite-wal state.sqlite-shm ../scaleway-client-v2-aside/ 2>/dev/null
   install -m 0600 ~/scaleway-client-state-v1.sqlite state.sqlite
   ```

6. Remove `[policy.upstream]` and `[policy.cost.storage]` from
   `config.toml` if you added them. The old binary rejects unknown keys.

7. Remove the agent integration if you installed it, with the **new**
   binary before step 4, or by hand afterwards:
   `scaleway-client agent uninstall --agent <name>`. It removes only what
   `agent install` created.

8. Check with the old binary:

   ```
   scaleway-client config validate
   scaleway-client cleanup --dry-run
   scaleway-client instance status
   ```

The audit log, the catalog, budgets and service instances exist only in
the version 2 state. They are not carried back.
