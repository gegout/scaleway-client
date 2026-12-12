# Upstream contracts

Verification date: 12 December 2026.

**Status in one line:** tool names and input schemas are verified against a
running `scw` 2.68.0 server (`SCHEMA-VERIFIED`), and the create, boot,
snapshot, restore and delete paths ran live on 12 December 2026. Error
wording and capacity fallback remain unverified. The adapter
still checks each contract against the installed server at runtime.

## What was and was not done

| Item | Result |
|---|---|
| `scw` on the build host | Official v2.68.0 release binary at `.tools/scw` (git-ignored). SHA-256 `ccae8d0b4701a8e32f0808b72372c5b8a27fd3a87e268b27bed1b3d02ab9cdf7`, equal to `scaleway-cli_2.68.0_linux_amd64` in the release `SHA256SUMS`. Run on the owner's instruction after an earlier denial |
| `scw version`, `scw mcp server list-tools`, `list-resources` | Run without credentials. 1186 tools, 252 resources. Recorded in `docs/recorded/` |
| `scw mcp server serve` | Refuses to start without credentials ("no credentials provided"). Started with **placeholder** keys (not real credentials) only to read `tools/list` and `resources/list`. No tool was called and no Scaleway API request was made |
| `scaleway-client discover` against the real server | Run with the same placeholder keys. Exit 0: all 26 logical operations `supported`, protocol revision 2026-07-28 negotiated, 93 tools in the read-only session. Recorded in `docs/recorded/discover-2.68.0.json` |
| Scaleway profile configured (`~/.config/scw`) | Not at orientation. Live read-only calls and owner-authorized live runs followed on 12 December 2026: see "Settled by live runs" below and `docs/progress.md` |
| Scaleway MCP CLI page [1] | HTTP 403 to the fetch tool; not re-read |
| scaleway-cli source at tag `v2.68.0` | Read: `internal/namespaces/mcp/**`, `docs/commands/{instance,block,billing,account}.md` |
| MCP specification, versioning page | Read |
| rmcp 3.13.0 source | Read |

Observed on the running server:

- `tools/list` is paginated: 1000 tools, then a `nextCursor`. The client
  follows it (`list_all_tools`).
- Input schemas are flat string properties with `additionalProperties:
  false`, as derived from source. List arguments appear literally as
  `tags.{index}`, so no tag can be set: all four `marker_support` flags are
  false and the ownership marker is carried by the resource name.
- `read-only=true` is accepted in `key=value` form (469 tools registered).
- A legacy `initialize` asking for 2025-06-18 is answered with 2025-06-18.
- Each response line may be followed by non-JSON status text on shutdown
  (`status  shutdown`) on stdout.

## MCP protocol revision (DISC-02)

- The current MCP revision is **2026-07-28**. Each request carries its
  protocol version in `_meta`; `server/discover` is a mandatory RPC that
  returns supported versions, capabilities and identity. There is no
  `initialize` handshake and no session in this revision.
- scaleway-cli v2.68.0 pins `github.com/modelcontextprotocol/go-sdk v1.8.0`,
  whose source lists 2026-07-28, 2025-11-25, 2025-06-18, 2025-03-26 and
  2024-11-05. It answers a legacy `initialize` with 2025-11-25.
- The client uses rmcp's `ClientLifecycleMode::Auto`: probe with
  `server/discover`, and fall back to `initialize` only when the server
  turns out to be legacy. Both paths are tested, including a raw
  handshake-only server
  (`disc_02_a_server_without_server_discover_gets_the_legacy_handshake`).

## MCP SDK

rmcp **3.13.0** (released 9 December 2026), `default-features = false`.
Features used: `client`, `transport-child-process`, `transport-async-rw`
(upstream adapter); `server`, `transport-io`, `transport-async-rw` (local
server and the fake upstream). The `chrono` default feature is off.

## How the upstream server builds its tools (from source)

- Tool name: `namespace_resource_verb`, for example `instance_server_list`,
  truncated to 64 characters. `_meta` carries `namespace`, `resource`, `verb`.
- Input schema: flat object, every property a string, property names are
  the CLI argument names in kebab-case, `additionalProperties: false`,
  `required` from the argument specs. Enumerations become `enum`.
- Indexed CLI arguments keep their literal name, for example
  `tags.{index}`. A closed schema with that literal property cannot carry
  `tags.0`. **Consequence:** tags are treated as unusable unless a plain
  `tags` array property is discovered (CAT-05, see `docs/lifecycle.md`).
- Result: the command result as indented JSON text; the Go wrapper also
  returns it as structured content under `result`. A command with no
  output returns `Command executed successfully (no output)`.
- Errors: `isError: true` with text `Error: <go error>`.
- Annotations: `readOnlyHint`, `destructiveHint`, `idempotentHint`.
- Filters: `read-only`, `namespaces`, `resources`, `verbs`. `config`,
  `alias`, `autocomplete`, `shell`, `login`, `init` and the `edit` verb are
  never exposed.
- `serve` default `address` is `localhost:8080` in the v2.68.0 source. The
  spec quotes `:8080` from the documentation page. Either way,
  scaleway-client never starts upstream in HTTP mode (SEC-03).

## Credentials and isolation (SEC-02, OD-2)

From `mcp_tools.go`: the server reads `scw.GetConfigPath()` (which honours
`SCW_CONFIG_PATH`), tolerates a missing file, and applies `scw.WithEnv()`,
so `SCW_ACCESS_KEY`, `SCW_SECRET_KEY` and the default project, organization,
region and zone variables are used. The child therefore gets a cleared
environment plus: `PATH`, `HOME`, `XDG_CONFIG_HOME`, `XDG_CACHE_HOME` (all
inside a private directory), `SCW_CONFIG_PATH` (an empty file there), and
the `SCW_*` credential and scope variables. The real binary started and
served `tools/list` in this environment with placeholder keys
(`scaleway-client discover`, 12 December 2026). That real credentials reach
the Scaleway API this way is **UNVERIFIED**; the absence of leaks is proven
only against the fake (`crates/test-support/tests/isolation.rs`).

## Logical operations (DISC-03)

Expected tool and the properties the adapter sends. Optional properties are
sent only when discovered.

| Operation | Expected tool | Sends | Status |
|---|---|---|---|
| scope: project get | `account_project_get` | `project-id` | SCHEMA-VERIFIED |
| products: list | `instance_server-type_list` | `zone` | SCHEMA-VERIFIED |
| products: availability | `instance_server-type_get` | `zone` | SCHEMA-VERIFIED |
| server list / get | `instance_server_list`, `instance_server_get` | `zone`, `project-id` / `server-id`, `zone` | SCHEMA-VERIFIED |
| server create | `instance_server_create` | `image`, `type`, `name`, `ip=none`, `dynamic-ip-required=false`, `stopped=true`, `zone`, `project-id`; `root-volume=<prefix>:<snapshot>` with `image=none` for snapshot boots | SCHEMA-VERIFIED |
| server start / stop | `instance_server_start`, `instance_server_stop` | `server-id`, `zone` | SCHEMA-VERIFIED |
| server delete | `instance_server_delete` | `server-id`, `with-volumes=none`, `with-ip=false`, `zone` | SCHEMA-VERIFIED |
| volume attach / detach | `instance_server_attach-volume`, `instance_server_detach-volume` | `server-id`, `volume-id`, `zone` | SCHEMA-VERIFIED |
| IP list / get | `instance_ip_list`, `instance_ip_get` | `zone`, `project-id` / `ip`, `zone` | SCHEMA-VERIFIED |
| IP allocate | `instance_ip_create` | `zone`, `project-id`; `type=routed_ipv4`, `server` when discovered | SCHEMA-VERIFIED |
| IP attach / delete | `instance_ip_attach`, `instance_ip_delete` | `ip`, `server-id`, `zone` / `ip`, `zone` | SCHEMA-VERIFIED |
| snapshot list / get / create / delete | `block_snapshot_*` | `zone`, `project-id` / `snapshot-id` / `volume-id`, `name` | SCHEMA-VERIFIED |
| volume list / get / delete | `block_volume_*` | `zone`, `project-id` / `volume-id` | SCHEMA-VERIFIED |
| volume restore | `block_volume_create` | `name`, `perf-iops`, `project-id`, `from-snapshot.snapshot-id`, `zone` | SCHEMA-VERIFIED |
| volume label | `block_volume_update` | `volume-id`, `name`, `zone` | SCHEMA-VERIFIED |
| billing consumption | `billing_consumption_list` | `billing-period` and `project-id` (or `organization-id` when the schema has no `project-id`; both together are rejected) | SCHEMA-VERIFIED |
| (auxiliary) local volumes | `instance_volume_get/list/delete` | `volume-id`, `zone` | SCHEMA-VERIFIED |

Settled by live runs on 12 December 2026 (see `docs/progress.md`):

1. `root-volume=block:<snapshot>` with no image boots a server from a block
   snapshot (PLAY2-PICO, fr-par-2).
2. Result shapes of server, IP, volume and snapshot create, get, list,
   update and delete, server start and stop, and billing consumption are
   accepted by the parsers as they are.
3. `hourly_price` is a Money object `{currency_code, units, nanos}`, not a
   number. Availability values are `available`, `low_stock` and
   `out_of_stock`. Both were parsed wrongly before and are fixed.
4. Billing takes the project or the organization, never both.
5. `read-only=true` is accepted in `key=value` form by `serve`.

Still open:

1. Error wording. No capacity, quota or permission error was met live.
   Classification still looks for identifiers taken from source. Unknown
   text is `Ambiguous`, which never falls back.
2. Fallback to a second candidate was not exercised live: the first
   candidate succeeded every time.

## Fixtures

Test fixtures are **synthetic**: `crates/test-support/src/upstream.rs`
(`SYNTHETIC_TOOLS`) and the JSON literals in
`crates/adapters-scaleway/tests/upstream.rs`. None is a recorded upstream
response.

Recorded from the real v2.68.0 binary on 12 December 2026, in
`docs/recorded/` (no credentials or identifiers inside): `scw version`,
`list-tools`, `list-resources`, the input schemas of the 29 tools the adapter
uses, and the `scaleway-client discover --json` report.

## To verify with a real profile

```
scw version
scw mcp server list-tools -o json
scw mcp server list-resources -o json
scaleway-client discover --json
```

`discover` then reports each operation as supported or missing, with the
reason. Update this file with the result and the date.
